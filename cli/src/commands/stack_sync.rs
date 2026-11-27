use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::Arc;

use futures::TryStreamExt as _;
use jj_cli::git_util::{GitSubprocessUi, load_git_import_options, print_push_stats};
use jj_cli::revset_util::parse_remote_fetch_bookmarks;
use jj_cli::ui::Ui;
use jj_lib::backend::CommitId;
use jj_lib::config::{ConfigFile, ConfigSource};
use jj_lib::git::{
    self, GitFetch, GitFetchRefExpression, GitPushOptions, GitPushRefTargets,
    REMOTE_NAME_FOR_LOCAL_GIT_REPO,
};
use jj_lib::ref_name::{RefName, RemoteName, RemoteRefSymbol};
use jj_lib::refs::{LocalAndRemoteRef, RefPushAction, classify_ref_push_action};
use jj_lib::repo::{ReadonlyRepo, Repo};
use jj_lib::revset::ResolvedRevsetExpression;
use jj_lib::rewrite::{
    MoveCommitsLocation, MoveCommitsStats, MoveCommitsTarget, RebaseOptions, move_commits,
};
use jj_lib::settings::RemoteSettingsMap;
use jj_lib::str_util::{StringExpression, StringPattern};
use jj_spice_lib::bookmark::Bookmark;
use jj_spice_lib::bookmark::graph::{BookmarkGraph, BookmarkNode};
use jj_spice_lib::forge::Forge;
use jj_spice_lib::forge::detect::{
    DetectionResult, FORGE_TYPES, UnmatchedRemote, build_forge_for_type, detect_forges,
};
use jj_spice_lib::protos::change_request::ForgeMeta;
use jj_spice_lib::store::SpiceStore;
use jj_spice_lib::store::change_request::ChangeRequestStore;

use crate::commands::cli::SyncArgs;
use crate::commands::env::{SpiceEnv, cmd_err};

/// Per-bookmark error (non-fatal, printed as a warning).
#[derive(Debug, thiserror::Error)]
enum BookmarkSyncError {
    #[error("no tracked remotes")]
    NoTrackedRemotes,
    #[error("no forge detected for any tracked remote")]
    NoForgeDetected,
    #[error("forge error: {0}")]
    Forge(#[from] Box<dyn std::error::Error>),
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
}

/// Discover and track change requests for each bookmark in the stack.
///
/// For each bookmark between trunk and the working copy, queries the detected
/// forges for existing change requests and persists their identity metadata
/// locally.
///
/// When remotes are found with parseable URLs but no recognised forge hostname,
/// the user is prompted (once per unique hostname) to select a forge type.
/// The choice is persisted to the jj repo config so future runs skip the prompt.
pub async fn run(
    args: &SyncArgs,
    env: &SpiceEnv,
    trunk: &CommitId,
    head: &CommitId,
    trunk_name: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let forges = detect_sync_forges(env)?;
    let repo_after_fetch =
        sync_trunk(env, &forges, trunk_name, sync_fork_enabled(args, env)).await?;
    let head = repo_after_fetch
        .view()
        .get_wc_commit_id(env.workspace.workspace_name())
        .unwrap_or(head)
        .clone();

    // Re-resolve trunk from the updated view — the bookmark may have advanced
    // after the fetch (e.g. new merge commits on main).
    let trunk = repo_after_fetch
        .view()
        .get_local_bookmark(RefName::new(trunk_name))
        .as_normal()
        .cloned()
        .unwrap_or_else(|| trunk.clone());

    // Build the bookmark graph. If the `--restack` flag is specified, rebase the
    // stack onto trunk first, then build the graph from the updated repo state.
    let active_repo = if args.restack {
        // Build a temporary graph to discover root bookmarks, then rebase.
        let initial_graph =
            BookmarkGraph::build_active_graph(repo_after_fetch.as_ref(), &trunk, &head)?;
        let root_bookmarks = initial_graph.root_bookmarks.clone();
        restack_graph(env, &repo_after_fetch, &root_bookmarks, &trunk).await?
    } else {
        repo_after_fetch
    };
    let graph = BookmarkGraph::build_active_graph(active_repo.as_ref(), &trunk, &head)?;

    let spice_store = SpiceStore::init_at(env.workspace.repo_path())?;
    let cr_store = ChangeRequestStore::new(&spice_store);
    let mut state = cr_store.load()?;

    let nodes: Vec<&BookmarkNode> = graph.iter_graph()?.collect();
    for node in &nodes {
        let bookmark = node.bookmark();
        let name = node.name();

        // Skip bookmarks that already have a tracked CR (unless --force).
        if !args.force && state.get(name).is_some() {
            writeln!(
                env.ui.warning_default(),
                "{name}: already tracked, skipping (use --force to re-sync)"
            )?;
            continue;
        }

        match sync_bookmark(&env.ui, bookmark, &forges, args.allow_inactive).await {
            Ok(Some(meta)) => {
                state.set(name.to_string(), meta);
                writeln!(env.ui.status(), "{name}: tracked")?;
            }
            Ok(None) => {
                writeln!(env.ui.status(), "{name}: no change request found")?;
            }
            Err(e) => {
                writeln!(env.ui.warning_default(), "{name}: {e}")?;
            }
        }
    }

    // Auto-clean: remove stale and inactive entries when enabled.
    let auto_clean = env
        .config()
        .get::<bool>(["spice", "auto-clean"])
        .unwrap_or(true);

    if auto_clean {
        auto_clean_entries(&env.ui, &mut state, &forges, &active_repo).await?;
    }

    cr_store.save(&state)?;
    Ok(())
}

/// Remove stale and inactive entries from the CR store during sync.
///
/// Closed CRs are always removed. Merged CRs are only removed when the
/// bookmark no longer exists locally. Uses the first available forge for
/// status queries.
async fn auto_clean_entries(
    ui: &Ui,
    state: &mut jj_spice_lib::protos::change_request::ChangeRequests,
    forges: &HashMap<String, Box<dyn Forge>>,
    repo: &ReadonlyRepo,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(forge) = forges.values().next() else {
        return Ok(());
    };

    let local_bookmarks = repo
        .view()
        .bookmarks()
        .map(|(name, _)| name.as_str().to_owned())
        .collect();
    let inactive =
        jj_spice_lib::clean::find_inactive_entries(state, forge.as_ref(), &local_bookmarks).await;

    if inactive.is_empty() {
        return Ok(());
    }

    for entry in &inactive {
        writeln!(
            ui.status(),
            "Auto-clean: removing {}: {} ({})",
            entry.bookmark,
            entry.meta,
            entry.reason,
        )?;
    }

    let result = jj_spice_lib::clean::CleanResult { entries: inactive };
    jj_spice_lib::clean::apply_clean(state, &result);

    writeln!(
        ui.status(),
        "Auto-clean: removed {} inactive entry(ies)",
        result.total(),
    )?;

    Ok(())
}

fn detect_sync_forges(
    env: &SpiceEnv,
) -> Result<HashMap<String, Box<dyn Forge>>, Box<dyn std::error::Error>> {
    let DetectionResult {
        mut forges,
        unmatched,
    } = detect_forges(env.repo.store(), env.config())?;
    resolve_unmatched_remotes(env, &unmatched, &mut forges)?;
    Ok(forges)
}

/// Prompt the user once per unique hostname and construct forge clients for
/// unmatched remotes.
///
/// Persists the selected forge type to the jj repo config at
/// `spice.forges.<hostname>.type` so subsequent runs auto-detect.
fn resolve_unmatched_remotes(
    env: &SpiceEnv,
    unmatched: &[UnmatchedRemote],
    forges: &mut HashMap<String, Box<dyn Forge>>,
) -> Result<(), Box<dyn std::error::Error>> {
    if unmatched.is_empty() {
        return Ok(());
    }

    // Group by hostname so we only prompt once per unique host.
    let mut by_host: HashMap<&str, Vec<&UnmatchedRemote>> = HashMap::new();
    for remote in unmatched {
        by_host.entry(&remote.hostname).or_default().push(remote);
    }

    // Build choice labels: forge types + a skip sentinel.
    let mut choices: Vec<&str> = FORGE_TYPES.to_vec();
    choices.push("(skip)");
    let skip_index = choices.len() - 1;

    for (hostname, remotes) in &by_host {
        let remote_names: Vec<&str> = remotes.iter().map(|r| r.remote_name.as_str()).collect();
        let prompt_msg = format!(
            "Remote{} {} ({hostname}): select forge type",
            if remote_names.len() > 1 { "s" } else { "" },
            remote_names.join(", "),
        );

        let selected = match env
            .ui
            .prompt_choice(&prompt_msg, &choices, Some(skip_index))
        {
            Ok(idx) => idx,
            Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
                // Non-interactive terminal — skip gracefully.
                writeln!(
                    env.ui.warning_default(),
                    "{hostname}: skipping forge selection (non-interactive terminal)"
                )?;
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                // EOF on stdin — skip gracefully.
                writeln!(
                    env.ui.warning_default(),
                    "{hostname}: skipping forge selection (EOF)"
                )?;
                continue;
            }
            Err(e) => return Err(e.into()),
        };

        if selected == skip_index {
            continue;
        }

        let forge_type = choices[selected];

        // Persist the choice to jj repo config.
        persist_forge_config(env, hostname, forge_type)?;

        // Construct a forge client for each remote with this hostname.
        for remote in remotes {
            let forge = build_forge_for_type(
                &remote.remote_name,
                forge_type,
                &remote.owner,
                &remote.repo,
                hostname,
            )?;
            forges.insert(remote.remote_name.clone(), forge);
        }
    }

    Ok(())
}

/// Fetch the latest remote changes for trunk.
///
/// Returns the committed repo snapshot so callers see the updated trunk
/// position instead of the stale `env.repo`.
async fn fetch_trunk(
    env: &SpiceEnv,
    trunk_name: &str,
) -> Result<Arc<ReadonlyRepo>, Box<dyn std::error::Error>> {
    let remote_settings = env.settings.remote_settings()?;
    let fetch_remotes = trunk_fetch_remotes(env, trunk_name, &remote_settings)?;
    if fetch_remotes.is_empty() {
        return Ok(env.repo.clone());
    }

    let expression = GitFetchRefExpression {
        bookmark: StringExpression::Pattern(Box::new(StringPattern::Exact(trunk_name.to_owned()))),
        tag: StringExpression::none(),
    };
    let mut tx = env.repo.start_transaction();
    let import_options =
        load_git_import_options(&env.ui, &env.git_settings, &remote_settings).map_err(cmd_err)?;
    let mut git_fetch = GitFetch::new(
        tx.repo_mut(),
        env.git_settings.to_subprocess_options(),
        &import_options,
    )?;

    // Fetch changes from each remote
    for remote in fetch_remotes {
        let mut callback = GitSubprocessUi::new(&env.ui);
        git_fetch.fetch(remote, &expression, &mut callback, None)?;
    }
    git_fetch.import_refs().await?;
    tx.repo_mut().rebase_descendants().await?;

    if tx.repo().has_changes() {
        Ok(tx.commit("fetch trunk").await?)
    } else {
        Ok(env.repo.clone())
    }
}

fn trunk_fetch_remotes<'a>(
    env: &'a SpiceEnv,
    trunk_name: &str,
    settings: &RemoteSettingsMap,
) -> Result<Vec<&'a RemoteName>, Box<dyn std::error::Error>> {
    let mut remotes = Vec::new();
    for (symbol, target) in env.repo.view().all_remote_bookmarks() {
        if symbol.name.as_str() != trunk_name
            || symbol.remote == REMOTE_NAME_FOR_LOCAL_GIT_REPO
            || !target.is_tracked()
        {
            continue;
        }
        let configured =
            parse_remote_fetch_bookmarks(&env.ui, settings, symbol.remote).map_err(cmd_err)?;
        if configured.is_none_or(|expr| expr.to_matcher().is_match(trunk_name)) {
            remotes.push(symbol.remote);
        }
    }
    Ok(remotes)
}

fn sync_fork_enabled(args: &SyncArgs, env: &SpiceEnv) -> bool {
    args.sync_fork
        .or_else(|| env.config().get::<bool>(["spice", "sync-fork"]).ok())
        .unwrap_or_default()
}

async fn sync_trunk(
    env: &SpiceEnv,
    forges: &HashMap<String, Box<dyn Forge>>,
    trunk_name: &str,
    sync_fork_enabled: bool,
) -> Result<Arc<ReadonlyRepo>, Box<dyn std::error::Error>> {
    let fork_synced = sync_fork_enabled && sync_fork_server_side(env, forges, trunk_name).await?;
    let repo = fetch_trunk(env, trunk_name).await?;
    if sync_fork_enabled && !fork_synced && env.is_fork_mode() {
        push_trunk_to_fork(env, repo, trunk_name).await
    } else {
        Ok(repo)
    }
}

/// Try to sync the fork's trunk branch via the forge API (server-side).
///
/// In fork mode, the forge attached to the push remote (the fork) is asked
/// to fast-forward its branch to match upstream. Returns `true` when the
/// server-side sync succeeded (or the branch was already up-to-date),
/// `false` when no forge was found for the push remote or the forge does
/// not support server-side syncing.
async fn sync_fork_server_side(
    env: &SpiceEnv,
    forges: &HashMap<String, Box<dyn Forge>>,
    trunk_name: &str,
) -> Result<bool, Box<dyn std::error::Error>> {
    if !env.is_fork_mode() {
        return Ok(false);
    }

    let push_remote = env.get_default_remote();
    let fork_forge = match forges.get(push_remote.as_str()) {
        Some(f) => f,
        None => return Ok(false),
    };

    match fork_forge.sync_fork(trunk_name).await {
        Ok(true) => {
            writeln!(
                env.ui.status(),
                "Fork synced with upstream (server-side, {})",
                push_remote.as_str(),
            )?;
            Ok(true)
        }
        Ok(false) => {
            // Forge does not support server-side sync — caller will fall back.
            Ok(false)
        }
        Err(e) => {
            writeln!(
                env.ui.warning_default(),
                "Could not sync fork via API: {e} (will try a fast-forward push)"
            )?;
            Ok(false)
        }
    }
}

/// Build a fast-forward update using upstream trunk instead of local trunk.
async fn fork_trunk_push_targets(
    env: &SpiceEnv,
    repo: &ReadonlyRepo,
    upstream: RemoteRefSymbol<'_>,
    push_remote: &RemoteName,
) -> Result<Option<GitPushRefTargets>, Box<dyn std::error::Error>> {
    let settings = env.settings.remote_settings()?;
    let ref_name = upstream.name;
    let trunk_name = ref_name.as_str();
    let upstream_target = &repo.view().get_remote_bookmark(upstream).target;
    let fetched_upstream =
        trunk_fetch_remotes(env, trunk_name, &settings)?.contains(&upstream.remote);
    let Some(after) = upstream_target.as_normal().filter(|_| fetched_upstream) else {
        writeln!(
            env.ui.warning_default(),
            "No fresh upstream target for {trunk_name}; fork unchanged"
        )?;
        return Ok(None);
    };

    let remote_ref = repo
        .view()
        .get_remote_bookmark(ref_name.to_remote_symbol(push_remote));
    let RefPushAction::Update(update) = classify_ref_push_action(LocalAndRemoteRef {
        local_target: upstream_target,
        remote_ref,
    }) else {
        return Ok(None);
    };
    // Push classification checks ref state, not commit ancestry.
    if let Some(before) = &update.before
        && !repo.index().is_ancestor(before, after).await?
    {
        writeln!(
            env.ui.warning_default(),
            "Cannot fast-forward fork bookmark {trunk_name}; fork unchanged"
        )?;
        return Ok(None);
    }

    Ok(Some(GitPushRefTargets {
        bookmarks: vec![(ref_name.to_owned(), update)],
        tags: Vec::new(),
    }))
}

async fn push_trunk_to_fork(
    env: &SpiceEnv,
    repo: Arc<ReadonlyRepo>,
    trunk_name: &str,
) -> Result<Arc<ReadonlyRepo>, Box<dyn std::error::Error>> {
    let Some(upstream) = env.get_upstream_remote() else {
        return Ok(repo);
    };
    let push_remote = env.get_default_remote();
    let source = RefName::new(trunk_name).to_remote_symbol(&upstream);
    let Some(targets) = fork_trunk_push_targets(env, &repo, source, &push_remote).await? else {
        return Ok(repo);
    };
    let mut tx = repo.start_transaction();
    let stats = git::push_refs(
        tx.repo_mut(),
        env.git_settings.to_subprocess_options(),
        &push_remote,
        &targets,
        &mut GitSubprocessUi::new(&env.ui),
        &GitPushOptions::default(),
    )?;
    print_push_stats(&env.ui, &stats)?;
    let remote = push_remote.as_str();
    if !stats.all_ok() {
        writeln!(
            env.ui.warning_default(),
            "Failed to push {trunk_name} to {remote}; fork may be out of date"
        )?;
        return Ok(repo);
    }
    let repo = tx.commit(format!("push {trunk_name} to {remote}")).await?;
    writeln!(
        env.ui.status(),
        "Fork synced with upstream (pushed {trunk_name} to {remote})"
    )?;
    Ok(repo)
}

/// Restack the bookmark graph on top of the trunk branch.
///
/// Uses the provided `repo` snapshot (instead of the potentially stale
/// `env.repo`) so that the rebase sees the freshly-fetched trunk position.
/// Returns the committed repo for downstream graph construction.
async fn restack_graph(
    env: &SpiceEnv,
    repo: &Arc<ReadonlyRepo>,
    root_bookmarks: &[String],
    trunk: &CommitId,
) -> Result<Arc<ReadonlyRepo>, Box<dyn std::error::Error>> {
    // Collect the tip commit IDs of all root bookmarks.
    let view = repo.view();
    let mut root_tip_ids = Vec::with_capacity(root_bookmarks.len());
    for bookmark in root_bookmarks {
        let commit_id = view
            .get_local_bookmark(RefName::new(bookmark.as_str()))
            .as_normal()
            .ok_or_else(|| format!("could not find root bookmark: {bookmark}"))?
            .clone();
        root_tip_ids.push(commit_id);
    }

    // Compute roots relative to the destination, matching jj's rebase --source logic.
    // This excludes commits that are already ancestors of trunk.
    let roots_expression: Arc<ResolvedRevsetExpression> =
        ResolvedRevsetExpression::commits(vec![trunk.clone()])
            .range(&ResolvedRevsetExpression::commits(root_tip_ids))
            .roots();
    let root_commit_ids: Vec<CommitId> = roots_expression
        .evaluate(repo.as_ref())?
        .stream()
        .try_collect()
        .await?;

    // Perform the rebase.
    let loc = MoveCommitsLocation {
        new_parent_ids: vec![trunk.clone()],
        new_child_ids: Vec::new(),
        target: MoveCommitsTarget::Roots(root_commit_ids),
    };
    let mut tx = repo.start_transaction();
    let stats = move_commits(tx.repo_mut(), &loc, &RebaseOptions::default()).await?;
    tx.repo_mut().rebase_descendants().await?;

    print_move_commits_stats(&env.ui, &stats)?;
    Ok(tx.commit("restack bookmarks on trunk").await?)
}

/// Print details about the provided [`MoveCommitsStats`].
fn print_move_commits_stats(ui: &Ui, stats: &MoveCommitsStats) -> std::io::Result<()> {
    let Some(mut formatter) = ui.status_formatter() else {
        return Ok(());
    };
    let &MoveCommitsStats {
        num_rebased_targets,
        num_rebased_descendants,
        num_skipped_rebases,
        num_abandoned_empty,
        rebased_commits: _,
    } = stats;
    if num_skipped_rebases > 0 {
        writeln!(
            formatter,
            "Skipped rebase of {num_skipped_rebases} commits that were already in place"
        )?;
    }
    if num_rebased_targets > 0 {
        writeln!(
            formatter,
            "Rebased {num_rebased_targets} commits to destination"
        )?;
    }
    if num_rebased_descendants > 0 {
        writeln!(
            formatter,
            "Rebased {num_rebased_descendants} descendant commits"
        )?;
    }
    if num_abandoned_empty > 0 {
        writeln!(
            formatter,
            "Abandoned {num_abandoned_empty} newly emptied commits"
        )?;
    }
    Ok(())
}

/// Write `spice.forges.<hostname>.type = <forge_type>` to the jj repo config.
fn persist_forge_config(
    env: &SpiceEnv,
    hostname: &str,
    forge_type: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let config_path = match env.config_env.repo_config_path(&env.ui).map_err(cmd_err)? {
        Some(p) => p,
        None => {
            writeln!(
                env.ui.warning_default(),
                "{hostname}: could not determine repo config path, forge choice not persisted"
            )?;
            return Ok(());
        }
    };

    let mut config_file = ConfigFile::load_or_empty(ConfigSource::Repo, config_path)?;
    config_file.set_value(&["spice", "forges", hostname, "type"][..], forge_type)?;
    config_file.save()?;

    writeln!(
        env.ui.status(),
        "{hostname}: saved as {forge_type} in repo config"
    )?;

    Ok(())
}

/// Try to find and select a change request for a single bookmark.
///
/// Returns `Some(ForgeMeta)` if a CR was found and selected, `None` if no CR
/// exists on any forge.
async fn sync_bookmark(
    ui: &Ui,
    bookmark: &Bookmark<'_>,
    forge_map: &HashMap<String, Box<dyn Forge>>,
    allow_inactive: bool,
) -> Result<Option<ForgeMeta>, BookmarkSyncError> {
    let tracked_remotes: Vec<&str> = bookmark.tracked_remotes().collect();
    if tracked_remotes.is_empty() {
        return Err(BookmarkSyncError::NoTrackedRemotes);
    }

    // Collect CRs across all forges reachable from tracked remotes, plus
    // any other forge in the map that may host cross-repo (fork) PRs.
    // This ensures PRs opened against an upstream repo are discovered even
    // when the bookmark is only tracked on the fork remote.
    let mut all_crs: Vec<ForgeMeta> = Vec::new();
    let mut queried_repos: HashSet<String> = HashSet::new();

    // 1. Query forges matching tracked remotes (primary lookup).
    //    Also collect their repo_ids — these are the potential fork
    //    identities used to search for cross-repo PRs in step 2.
    let mut found_forge = false;
    let mut tracked_repo_ids: Vec<String> = Vec::new();
    for remote_name in &tracked_remotes {
        let forge_instance = match forge_map.get(*remote_name) {
            Some(f) => f,
            None => continue,
        };
        found_forge = true;
        let repo_id = forge_instance.repo_id();
        queried_repos.insert(repo_id.clone());
        tracked_repo_ids.push(repo_id);

        let crs: Vec<_> = forge_instance
            .find_change_requests(bookmark.name(), None)
            .await
            .map_err(|e| e as Box<dyn std::error::Error>)?
            .iter()
            .filter_map(|cr| {
                // If --allow-inactive is not set, we remote change request being
                // closed or merged.
                if !allow_inactive && cr.as_ref().status().is_inactive() {
                    return None;
                }
                Some(cr.to_forge_meta())
            })
            .collect();

        all_crs.extend(crs);
    }

    // 2. Query remaining forges that weren't reached via tracked remotes.
    //    For each, try with every tracked forge as a potential source (fork)
    //    so cross-repo PRs are found via the correct head filter
    //    (e.g. "fork-owner:branch" instead of "upstream-owner:branch").
    for forge_instance in forge_map.values() {
        if queried_repos.contains(&forge_instance.repo_id()) {
            continue;
        }
        for source_id in &tracked_repo_ids {
            let crs: Vec<_> = forge_instance
                .find_change_requests(bookmark.name(), Some(source_id))
                .await
                .map_err(|e| e as Box<dyn std::error::Error>)?
                .iter()
                .map(|cr| cr.to_forge_meta())
                .collect();
            if !crs.is_empty() {
                found_forge = true;
                all_crs.extend(crs);
            }
        }
    }

    if !found_forge {
        return Err(BookmarkSyncError::NoForgeDetected);
    }

    // Dedup by PR identity (multiple remotes may point to the same forge).
    let mut seen = HashSet::new();
    all_crs.retain(|cr| seen.insert(cr.clone()));

    match all_crs.len() {
        0 => Ok(None),
        1 => Ok(Some(all_crs.into_iter().next().unwrap())),
        _ => {
            // Multiple CRs found — prompt user to select one.
            writeln!(
                ui.status(),
                "{}: found {} change requests, which should be tracked?",
                bookmark.name(),
                all_crs.len()
            )?;
            for (i, cr) in all_crs.iter().enumerate() {
                writeln!(ui.status(), "  {i}: {cr}")?;
            }

            let choices: Vec<String> = (0..all_crs.len()).map(|i| i.to_string()).collect();
            let index = ui.prompt_choice("Select", &choices, Some(0))?;

            Ok(Some(all_crs.into_iter().nth(index).unwrap()))
        }
    }
}

#[cfg(test)]
mod tests {
    use jj_lib::git;
    use jj_lib::object_id::ObjectId as _;
    use jj_lib::op_store::RefTarget;
    use jj_spice_lib::protos::change_request::forge_meta::Forge as ForgeOneof;
    use jj_spice_lib::protos::change_request::{ForgeMeta, GitHubMeta};

    use super::*;
    use crate::commands::env::test_repo;

    #[tokio::test]
    async fn fetch_trunk_honors_patterns_and_rebases_descendants_of_rewritten_trunk() {
        let origin_path = tempfile::tempdir().unwrap();
        let local_path = tempfile::tempdir().unwrap();
        let origin = test_repo::init(origin_path.path(), true).await;
        let local = test_repo::init(local_path.path(), false).await;
        let trunk = RefName::new("main");
        let origin_name = RemoteName::new("origin");
        let root = origin.repo.store().root_commit_id();

        let mut tx = origin.repo.start_transaction();
        let first = test_repo::commit(tx.repo_mut(), root, "Initial trunk").await;
        tx.repo_mut()
            .set_local_bookmark_target(trunk, RefTarget::normal(first.id().clone()));
        git::export_refs(tx.repo_mut()).unwrap();
        let origin_repo = tx.commit("Set trunk").await.unwrap();

        let mut tx = local.repo.start_transaction();
        test_repo::add_origin(tx.repo_mut(), &origin);
        tx.commit("Add origin").await.unwrap();
        let local = test_repo::open(local_path.path(), &[]);
        let mut tx = local.repo.start_transaction();
        let import_options = load_git_import_options(
            &local.ui,
            &local.git_settings,
            &local.settings.remote_settings().unwrap(),
        )
        .unwrap();
        let mut fetch = GitFetch::new(
            tx.repo_mut(),
            local.git_settings.to_subprocess_options(),
            &import_options,
        )
        .unwrap();
        fetch
            .fetch(
                origin_name,
                &GitFetchRefExpression {
                    bookmark: StringExpression::Pattern(Box::new(StringPattern::Exact(
                        trunk.as_str().to_owned(),
                    ))),
                    tag: StringExpression::none(),
                },
                &mut GitSubprocessUi::new(&local.ui),
                None,
            )
            .unwrap();
        fetch.import_refs().await.unwrap();
        tx.repo_mut()
            .track_remote_bookmark(trunk.to_remote_symbol(origin_name))
            .await
            .unwrap();
        let repo = tx.commit("Track trunk").await.unwrap();
        assert_eq!(
            repo.view().get_local_bookmark(trunk).as_normal(),
            Some(first.id())
        );

        let mut tx = repo.start_transaction();
        let child = test_repo::commit(tx.repo_mut(), first.id(), "Local stack").await;
        let topic = RefName::new("topic");
        tx.repo_mut()
            .set_local_bookmark_target(topic, RefTarget::normal(child.id().clone()));
        tx.commit("Build local stack").await.unwrap();

        let mut tx = origin_repo.start_transaction();
        let rewritten = tx
            .repo_mut()
            .rewrite_commit(&first)
            .set_description("Rewritten trunk")
            .write()
            .await
            .unwrap();
        tx.repo_mut()
            .set_local_bookmark_target(trunk, RefTarget::normal(rewritten.id().clone()));
        let side = RefName::new("side");
        tx.repo_mut()
            .set_local_bookmark_target(side, RefTarget::normal(rewritten.id().clone()));
        tx.repo_mut().rebase_descendants().await.unwrap();
        git::export_refs(tx.repo_mut()).unwrap();
        tx.commit("Rewrite trunk").await.unwrap();

        let excluded = test_repo::open(
            local_path.path(),
            &["remotes.origin.fetch-bookmarks='~main'"],
        );
        let repo = fetch_trunk(&excluded, trunk.as_str()).await.unwrap();
        assert_eq!(
            repo.view().get_local_bookmark(trunk).as_normal(),
            Some(first.id())
        );

        let included = test_repo::open(
            local_path.path(),
            &["remotes.origin.fetch-bookmarks='main | side'"],
        );
        let repo = fetch_trunk(&included, trunk.as_str()).await.unwrap();
        assert_eq!(
            repo.view().get_local_bookmark(trunk).as_normal(),
            Some(rewritten.id())
        );
        assert!(
            repo.view()
                .get_remote_bookmark(side.to_remote_symbol(origin_name))
                .target
                .is_absent()
        );
        let tip = repo.view().get_local_bookmark(topic).as_normal().unwrap();
        let rebased = repo.store().get_commit(tip).unwrap();
        assert_eq!(rebased.change_id(), child.change_id());
        assert_eq!(rebased.parent_ids(), [rewritten.id().clone()]);
    }

    async fn export_trunk(repo: &Arc<ReadonlyRepo>, parent: &CommitId, message: &str) -> CommitId {
        let mut tx = repo.start_transaction();
        let commit = test_repo::commit(tx.repo_mut(), parent, message).await;
        tx.repo_mut().set_local_bookmark_target(
            RefName::new("main"),
            RefTarget::normal(commit.id().clone()),
        );
        git::export_refs(tx.repo_mut()).unwrap();
        tx.commit(message).await.unwrap();
        commit.id().clone()
    }

    #[tokio::test]
    async fn fork_sync_pushes_only_fresh_upstream_trunk_and_returns_updated_view() {
        let fork_dir = tempfile::tempdir().unwrap();
        let upstream_dir = tempfile::tempdir().unwrap();
        let local_dir = tempfile::tempdir().unwrap();
        let fork = test_repo::init(fork_dir.path(), false).await;
        let upstream = test_repo::init(upstream_dir.path(), false).await;
        let local = test_repo::init(local_dir.path(), false).await;
        let trunk = RefName::new("main");
        let origin = trunk.to_remote_symbol(RemoteName::new("origin"));
        let upstream_symbol = trunk.to_remote_symbol(RemoteName::new("upstream"));
        let fork_initial =
            export_trunk(&fork.repo, fork.repo.store().root_commit_id(), "First").await;

        let mut tx = local.repo.start_transaction();
        test_repo::add_origin(tx.repo_mut(), &fork);
        tx.commit("Add fork remote").await.unwrap();
        let local = test_repo::open(local_dir.path(), &[]);
        let mut tx = local.repo.start_transaction();
        let upstream_git = git::get_git_repo(upstream.repo.store()).unwrap();
        git::add_remote(
            tx.repo_mut(),
            upstream_symbol.remote,
            upstream_git.git_dir().to_str().unwrap(),
            None,
        )
        .unwrap();
        tx.commit("Add upstream remote").await.unwrap();
        let local = test_repo::open(local_dir.path(), &[]);
        assert!(local.is_fork_mode());
        let mut tx = local.repo.start_transaction();
        let options = load_git_import_options(
            &local.ui,
            &local.git_settings,
            &local.settings.remote_settings().unwrap(),
        )
        .unwrap();
        let mut fetch = GitFetch::new(
            tx.repo_mut(),
            local.git_settings.to_subprocess_options(),
            &options,
        )
        .unwrap();
        fetch
            .fetch(
                origin.remote,
                &GitFetchRefExpression {
                    bookmark: StringExpression::Pattern(Box::new(StringPattern::Exact(
                        "main".into(),
                    ))),
                    tag: StringExpression::none(),
                },
                &mut GitSubprocessUi::new(&local.ui),
                None,
            )
            .unwrap();
        fetch.import_refs().await.unwrap();
        tx.repo_mut().track_remote_bookmark(origin).await.unwrap();
        let repo = tx.commit("Track fork trunk").await.unwrap();

        let mut tx = repo.start_transaction();
        let next = test_repo::commit(tx.repo_mut(), &fork_initial, "Upstream advance").await;
        let local_only = test_repo::commit(tx.repo_mut(), next.id(), "Local-only trunk").await;
        tx.repo_mut()
            .set_local_bookmark_target(trunk, RefTarget::normal(local_only.id().clone()));
        let stats = git::push_refs(
            tx.repo_mut(),
            local.git_settings.to_subprocess_options(),
            upstream_symbol.remote,
            &GitPushRefTargets {
                bookmarks: vec![(
                    trunk.to_owned(),
                    jj_lib::merge::Diff::new(None, Some(next.id().clone())),
                )],
                tags: Vec::new(),
            },
            &mut GitSubprocessUi::new(&local.ui),
            &GitPushOptions::default(),
        )
        .unwrap();
        assert!(stats.all_ok(), "failed to seed upstream: {stats:?}");
        tx.commit("Advance upstream and local trunk").await.unwrap();

        let forges = HashMap::new();
        let fork_target = |repo: &ReadonlyRepo| {
            repo.view()
                .get_remote_bookmark(origin)
                .target
                .as_normal()
                .cloned()
        };
        let local = test_repo::open(local_dir.path(), &[]);
        let repo = sync_trunk(&local, &forges, "main", false).await.unwrap();
        assert_eq!(fork_target(&repo), Some(fork_initial.clone()));
        let excluded = test_repo::open(
            local_dir.path(),
            &["remotes.upstream.fetch-bookmarks='~main'"],
        );
        let repo = sync_trunk(&excluded, &forges, "main", true).await.unwrap();
        assert_eq!(fork_target(&repo), Some(fork_initial.clone()));
        let non_fork = test_repo::open(local_dir.path(), &["spice.upstream-remote='origin'"]);
        let repo = sync_trunk(&non_fork, &forges, "main", true).await.unwrap();
        assert_eq!(fork_target(&repo), Some(fork_initial));

        let local = test_repo::open(local_dir.path(), &[]);
        let repo = sync_trunk(&local, &forges, "main", true).await.unwrap();
        assert_eq!(fork_target(&repo), Some(next.id().clone()));
        assert_eq!(
            repo.view().get_local_bookmark(trunk).as_normal(),
            Some(local_only.id())
        );

        let fork_git = git::get_git_repo(fork.repo.store()).unwrap();
        assert_eq!(
            fork_git
                .find_reference("refs/heads/main")
                .unwrap()
                .id()
                .to_string(),
            next.id().hex()
        );
        let fork = test_repo::open(fork_dir.path(), &[]);
        let mut tx = fork.repo.start_transaction();
        let options = load_git_import_options(
            &fork.ui,
            &fork.git_settings,
            &fork.settings.remote_settings().unwrap(),
        )
        .unwrap();
        git::import_refs(tx.repo_mut(), &options).await.unwrap();
        let fork_repo = tx.commit("Import fork trunk").await.unwrap();
        let ahead = export_trunk(&fork_repo, next.id(), "Fork-only advance").await;
        let local = test_repo::open(local_dir.path(), &[]);
        let repo = sync_trunk(&local, &forges, "main", true).await.unwrap();
        assert_eq!(fork_target(&repo), Some(ahead.clone()));
        assert_eq!(
            fork_git
                .find_reference("refs/heads/main")
                .unwrap()
                .id()
                .to_string(),
            ahead.hex()
        );
    }

    #[test]
    fn forge_meta_display_github_variant() {
        let meta = ForgeMeta {
            forge: Some(ForgeOneof::Github(GitHubMeta {
                number: 42,
                source_branch: "feat".into(),
                target_branch: "main".into(),
                source_repo: String::new(),
                target_repo: String::new(),
                graphql_id: String::new(),
                comment_id: None,
            })),
        };
        assert_eq!(meta.to_string(), "GitHub PR #42 (feat → main)");
    }

    async fn restack_working_copy(colocated: bool) -> bool {
        let path = tempfile::tempdir().unwrap();
        let mut env = test_repo::init(path.path(), colocated).await;
        let root = env.repo.store().root_commit_id().clone();
        let mut tx = env.repo.start_transaction();
        use jj_lib::backend::{CopyId, TreeValue};
        use jj_lib::merged_tree_builder::MergedTreeBuilder;
        use jj_lib::repo_path::RepoPath;

        let store = tx.repo().store();
        let mut tree = MergedTreeBuilder::new(store.empty_merged_tree());
        let file = RepoPath::from_internal_string("trunk-file").unwrap();
        let id = store
            .write_file(file, &mut &b"new trunk content"[..])
            .await
            .unwrap();
        tree.set_or_remove(
            file.to_owned(),
            Some(TreeValue::File {
                id,
                executable: false,
                copy_id: CopyId::placeholder(),
            }),
        );
        let tree = tree.write_tree().await.unwrap();
        let trunk = tx
            .repo_mut()
            .new_commit(vec![root.clone()], tree)
            .set_description("New trunk")
            .write()
            .await
            .unwrap();
        let topic = test_repo::commit(tx.repo_mut(), &root, "Topic").await;
        tx.repo_mut().set_local_bookmark_target(
            RefName::new("topic"),
            RefTarget::normal(topic.id().clone()),
        );
        tx.repo_mut()
            .set_wc_commit(
                env.workspace.workspace_name().to_owned(),
                topic.id().clone(),
            )
            .unwrap();
        let repo = tx.commit("Build stack").await.unwrap();
        env.workspace
            .check_out(repo.op_id().clone(), None, &topic)
            .await
            .unwrap();

        let repo = restack_graph(&env, &repo, &["topic".to_owned()], trunk.id())
            .await
            .unwrap();
        let wc_id = repo
            .view()
            .get_wc_commit_id(env.workspace.workspace_name())
            .unwrap();
        let rebased = repo.store().get_commit(wc_id).unwrap();
        assert_eq!(rebased.change_id(), topic.change_id());
        assert_eq!(rebased.parent_ids(), [trunk.id().clone()]);
        test_repo::is_fresh(&env, &repo, &rebased).await
    }

    #[tokio::test]
    #[ignore = "Blocked by PR #87: restack does not update the on-disk working copy"]
    async fn restack_working_copy_freshness() {
        let colocated = restack_working_copy(true).await;
        let internal_git = restack_working_copy(false).await;
        assert_eq!(
            (colocated, internal_git),
            (true, true),
            "fresh working copy (colocated, non-colocated)"
        );
    }

    #[test]
    fn forge_meta_display_none_variant() {
        let meta = ForgeMeta { forge: None };
        assert_eq!(meta.to_string(), "unknown forge");
    }
}
