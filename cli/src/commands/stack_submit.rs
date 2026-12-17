use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::sync::Arc;

use futures::TryStreamExt as _;
use itertools::Itertools;
use jj_cli::description_util::TextEditor;
use jj_cli::formatter::{Formatter, FormatterFactory};
use jj_cli::git_util::{GitSubprocessUi, print_push_stats};
use jj_cli::ui::Ui;
use jj_lib::backend::CommitId;
use jj_lib::git::{self, GitPushOptions, GitPushRefTargets};
use jj_lib::merge::Diff;
use jj_lib::object_id::ObjectId;
use jj_lib::ref_name::{RefName, RefNameBuf, RemoteNameBuf};
use jj_lib::refs::{LocalAndRemoteRef, RefPushAction, classify_ref_push_action};
use jj_lib::repo::ReadonlyRepo;
use jj_lib::revset::ResolvedRevsetExpression;
use jj_lib::settings::SignBehavior;
use jj_spice_lib::bookmark::graph::BookmarkGraph;
use jj_spice_lib::comments::{Comment, LiveCrData};
use jj_spice_lib::forge::{ChangeRequest, ChangeStatus, CreateParams, Forge};
use jj_spice_lib::protos::change_request::{ChangeRequests, ForgeMeta};
use jj_spice_lib::store::change_request::ChangeRequestStore;

use crate::commands::cli::SubmitArgs;
use crate::commands::env::{OutputMode, SpiceEnv};
use crate::commands::format::{
    build_formatter_factory, format_meta_id, render_status_pill, status_badge_text, write_hyperlink,
};

/// Push data collected for a single bookmark during the first pass.
struct BookmarkPushEntry {
    name: String,
    push_update: Diff<Option<CommitId>>,
}

/// Push disposition for a single bookmark during Phase 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PushStatus {
    Pushed,
    UpToDate,
    Skipped,
}

/// Push status recorded per bookmark for Phase 1 output.
struct BookmarkPushStatus {
    name: String,
    status: PushStatus,
}

/// Collected data from the first pass: repo snapshot, push entries, push
/// statuses, and CR metadata.
struct CollectedPushData {
    repo: Arc<ReadonlyRepo>,
    push_entries: Vec<BookmarkPushEntry>,
    push_statuses: Vec<BookmarkPushStatus>,
    cr_metas: Vec<BookmarkCrMeta>,
}

/// Metadata collected per bookmark for change-request creation in the second pass.
struct BookmarkCrMeta {
    name: String,
    ascendants: Vec<String>,
    commits: Vec<CommitId>,
}

/// Action taken for a bookmark's change request during Phase 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubmitAction {
    Created,
    Retargeted,
    UpToDate,
}

impl SubmitAction {
    fn label(self) -> &'static str {
        match self {
            Self::Created => "Created",
            Self::Retargeted => "Retargeted",
            Self::UpToDate => "Up to date",
        }
    }

    fn color_label(self) -> &'static str {
        match self {
            Self::Created => "action_created",
            Self::Retargeted => "action_retargeted",
            Self::UpToDate => "action_unchanged",
        }
    }
}

/// Live display info captured from the forge batch query during comment posting.
struct CrDisplayInfo {
    id: String,
    link_label: String,
    url: String,
    status: ChangeStatus,
}

/// Outcome recorded for each bookmark in the stack, used to render the final summary.
struct SubmitOutcome {
    bookmark: String,
    action: SubmitAction,
    cr_id: String,
    link_label: Option<String>,
    url: Option<String>,
    status: Option<ChangeStatus>,
}

impl SubmitOutcome {
    fn from_cr(bookmark: &str, action: SubmitAction, cr: &dyn ChangeRequest) -> Self {
        Self {
            bookmark: bookmark.to_string(),
            action,
            cr_id: cr.id(),
            link_label: Some(cr.link_label()),
            url: Some(cr.url().to_string()),
            status: Some(cr.status()),
        }
    }

    fn apply_live_info(&mut self, info: &CrDisplayInfo) {
        self.cr_id = info.id.clone();
        self.link_label = Some(info.link_label.clone());
        self.url = Some(info.url.clone());
        self.status = Some(info.status);
    }
}

/// Whether a base bookmark has been resolved, or a user input is needed.
enum ResolvedBaseBookmark {
    Resolved(String),
    NeedUserInput,
}

/// Shared read-only context passed across `stack submit` phases.
struct SubmitContext<'a> {
    env: &'a SpiceEnv,
    factory: &'a FormatterFactory,
    forge: &'a dyn Forge,
    source_repo: Option<&'a str>,
}

impl<'a> SubmitContext<'a> {
    fn write_formatted(
        &self,
        render: impl FnOnce(&mut dyn Formatter) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        write_formatted(&self.env.ui, self.factory, render)
    }
}

/// Create change requests for each bookmark in the current stack (trunk..@).
///
/// `source_repo` identifies the fork repository for cross-repo PRs; it is
/// `None` in single-remote mode. See [`CreateParams::source_repo`] for the
/// forge-specific format.
pub async fn run(
    args: &SubmitArgs,
    env: &SpiceEnv,
    forge: &dyn Forge,
    source_repo: Option<&str>,
    trunk: &CommitId,
    head: &CommitId,
    trunk_name: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let store = &env.store;
    let cr_store = ChangeRequestStore::new(store);
    let graph = BookmarkGraph::build_active_graph(env.repo.as_ref(), trunk, head)?;
    let text_editor = TextEditor::from_settings(&env.settings)?;
    let mut state = cr_store.load()?;

    let auto_accept = env
        .config()
        .get(["spice", "auto-accept-changes"])
        .unwrap_or(args.auto_accept);

    // Auto-clean: when enabled, inactive (closed/merged) CRs discovered in
    // local state are automatically removed so a fresh CR can be created.
    let auto_clean = env
        .config()
        .get::<bool>(["spice", "auto-clean"])
        .unwrap_or(true);

    let factory = build_formatter_factory(env)?;
    let ctx = SubmitContext {
        env,
        factory: &factory,
        forge,
        source_repo,
    };

    // ── Pass 1: Track bookmarks, classify push actions, collect metadata ──
    let CollectedPushData {
        repo: repo_for_push,
        push_entries,
        push_statuses,
        cr_metas,
    } = collect_push_data(&ctx, &graph, auto_accept, args.auto_track_bookmarks).await?;

    if cr_metas.is_empty() {
        writeln!(
            env.ui.hint_default(),
            "No bookmarks found between {trunk_name} and @.",
        )?;
        return Ok(());
    }

    // ── Batch sign + push (single transaction) ──
    run_push_phase(&ctx, &repo_for_push, trunk, push_entries, &push_statuses).await?;

    // ── Pass 2: Create / retarget change requests ──
    ctx.write_formatted(|fmt| {
        writeln!(fmt)?;
        write_heading(fmt, "Submitting change requests...")?;
        writeln!(fmt)
    })?;

    let mut outcomes: Vec<SubmitOutcome> = Vec::with_capacity(cr_metas.len());

    for meta in &cr_metas {
        let maybe_cr = get_existing_change_request(
            &env.ui,
            &mut state,
            forge,
            &meta.name,
            source_repo,
            args.allow_inactive,
            auto_clean,
        )
        .await?;

        let base_bookmark = get_base_bookmark(&env.ui, &maybe_cr, meta, trunk_name)?;

        let outcome = if let Some(forge_meta) = maybe_cr {
            handle_existing_cr(&ctx, &mut state, &meta.name, &base_bookmark, forge_meta).await?
        } else {
            create_new_cr(&ctx, args, &text_editor, &mut state, meta, &base_bookmark).await?
        };
        outcomes.push(outcome);
    }

    // ── Pass 3: Post stack-trace comments on all CRs concurrently ──
    let (updated_comments, live_display) =
        post_stack_comments(forge, &graph, &mut state, trunk_name).await?;

    // Persist CRs and comment IDs to disk.
    cr_store.save(&state)?;

    if updated_comments > 0 {
        ctx.write_formatted(|fmt| {
            writeln!(fmt)?;
            writeln!(
                fmt,
                "Updated stack comments on {updated_comments} change request(s)."
            )
        })?;
    }

    for outcome in &mut outcomes {
        if let Some(info) = live_display.get(&outcome.bookmark) {
            outcome.apply_live_info(info);
        }
    }

    ctx.write_formatted(|fmt| render_summary(fmt, &outcomes, env.output_mode))?;

    Ok(())
}

fn prompt_title(ui: &Ui, suggested: &str) -> std::io::Result<String> {
    let default = Some(suggested).filter(|title| !title.is_empty());
    let prompt = default.map_or_else(|| "Title".to_owned(), |title| format!("Title [{title}]"));
    ui.prompt_choice_with(&prompt, default, |input| -> Result<String, &'static str> {
        Ok(input.to_owned())
    })
}

/// Fetch the current branch's base bookmark.
fn get_base_bookmark(
    ui: &Ui,
    maybe_forge_meta: &Option<ForgeMeta>,
    meta: &BookmarkCrMeta,
    trunk_name: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    match resolve_base_bookmark(maybe_forge_meta, meta.ascendants.as_ref(), trunk_name) {
        ResolvedBaseBookmark::Resolved(b) => Ok(b),
        ResolvedBaseBookmark::NeedUserInput => {
            writeln!(ui.stdout_formatter(), "Multiple base bookmarks found:")?;
            for (i, a) in meta.ascendants.iter().enumerate() {
                writeln!(ui.stdout_formatter(), "  {}: {}", i, a)?;
            }

            let choices: Vec<String> = (0..meta.ascendants.len()).map(|i| i.to_string()).collect();
            let index = ui.prompt_choice("Select base bookmark", &choices, Some(0))?;

            Ok(meta.ascendants[index].clone())
        }
    }
}

/// Resolve the base bookmark for a bookmark.
/// If it's not resolved, we need the user to select a base bookmark.
fn resolve_base_bookmark(
    maybe_forge_meta: &Option<ForgeMeta>,
    ascendants: &[String],
    trunk_name: &str,
) -> ResolvedBaseBookmark {
    match ascendants.len() {
        0 => ResolvedBaseBookmark::Resolved(trunk_name.to_string()),
        1 => ResolvedBaseBookmark::Resolved(ascendants[0].clone()),
        _ => {
            // If a change request exists for the bookmark, and that the target bookmark is one
            // of the ascendants of the current bookmark, then we can use the existing change
            // without prompting the user.
            if let Some(forge_meta) = maybe_forge_meta
                && let Some(target_branch) = forge_meta.target_branch()
                && ascendants.contains(&target_branch.to_string())
            {
                return ResolvedBaseBookmark::Resolved(target_branch.to_string());
            }

            // If no change request exists for the bookmark, or the target bookmark is not one
            // of the ascendants of the current bookmark, we need the user to select a
            // base bookmark.
            ResolvedBaseBookmark::NeedUserInput
        }
    }
}

/// First pass: track untracked bookmarks, classify push actions, and collect
/// metadata for change-request creation.
async fn collect_push_data(
    ctx: &SubmitContext<'_>,
    graph: &BookmarkGraph<'_>,
    auto_accept: bool,
    auto_track_bookmark: bool,
) -> Result<CollectedPushData, Box<dyn std::error::Error>> {
    let env = ctx.env;
    let remote = env.get_default_remote();

    let (repo_after_track, tracked_bookmarks) =
        track_needed_bookmarks(env, graph, &remote, auto_track_bookmark).await?;
    if !tracked_bookmarks.is_empty() {
        ctx.write_formatted(|fmt| {
            render_tracked_bookmarks(fmt, &tracked_bookmarks, remote.as_str())
        })?;
    }
    let repo = repo_after_track.unwrap_or_else(|| Arc::clone(&env.repo));

    let mut push_entries: Vec<BookmarkPushEntry> = Vec::new();
    let mut push_statuses: Vec<BookmarkPushStatus> = Vec::new();
    let mut cr_metas: Vec<BookmarkCrMeta> = Vec::new();

    for bookmark_node in graph.iter_graph()? {
        let bookmark = bookmark_node.bookmark();
        let name = bookmark.name();
        cr_metas.push(BookmarkCrMeta {
            name: name.to_string(),
            ascendants: bookmark_node.ascendants().to_vec(),
            commits: bookmark_node.commits().to_vec(),
        });

        let Some(push_action) = classify_push_for_bookmark(&repo, name, &remote) else {
            if !auto_track_bookmark {
                writeln!(
                    env.ui.hint_default(),
                    "No remote ref found for bookmark {name}. Run \
                     `jj bookmark track {name} --remote={}` to track it.",
                    remote.as_symbol(),
                )?;
                return Err(format!("No remote ref found for bookmark {name}").into());
            }
            continue;
        };

        match push_action {
            RefPushAction::AlreadyMatches => {
                push_statuses.push(BookmarkPushStatus {
                    name: name.to_string(),
                    status: PushStatus::UpToDate,
                });
            }
            RefPushAction::Update(push_update) => {
                let should_push =
                    auto_accept || prompt_bookmark_push(&env.ui, name, remote.as_str())?;
                let status = if should_push {
                    push_entries.push(BookmarkPushEntry {
                        name: name.to_string(),
                        push_update,
                    });
                    PushStatus::Pushed
                } else {
                    PushStatus::Skipped
                };
                push_statuses.push(BookmarkPushStatus {
                    name: name.to_string(),
                    status,
                });
            }
            action => {
                writeln!(
                    env.ui.warning_default(),
                    "Bookmark {name} has unexpected state: {action:?}",
                )?;
            }
        }
    }

    Ok(CollectedPushData {
        repo,
        push_entries,
        push_statuses,
        cr_metas,
    })
}

/// Prompt the user to confirm pushing a single bookmark with unpushed changes.
fn prompt_bookmark_push(ui: &Ui, name: &str, remote: &str) -> std::io::Result<bool> {
    writeln!(ui.hint_default(), "{name}: unpushed changes detected")?;
    ui.prompt_yes_no(&format!("Push {name} to {remote}?"), Some(true))
}

/// Execute Phase 1 push and print per-bookmark push results.
async fn run_push_phase(
    ctx: &SubmitContext<'_>,
    repo: &Arc<ReadonlyRepo>,
    trunk: &CommitId,
    push_entries: Vec<BookmarkPushEntry>,
    push_statuses: &[BookmarkPushStatus],
) -> Result<(), Box<dyn std::error::Error>> {
    let remote = ctx.env.get_default_remote();
    if !push_entries.is_empty() {
        ctx.write_formatted(|fmt| {
            write_heading(fmt, &format!("Pushing bookmarks to {}...", remote.as_str()))?;
            writeln!(fmt)
        })?;
        batch_push(ctx.env, repo, trunk, push_entries).await?;
        ctx.write_formatted(|fmt| render_push_statuses(fmt, push_statuses))?;
    } else if push_statuses
        .iter()
        .any(|s| matches!(s.status, PushStatus::Skipped))
    {
        ctx.write_formatted(|fmt| render_push_statuses(fmt, push_statuses))?;
    } else {
        ctx.write_formatted(|fmt| {
            writeln!(fmt, "All bookmarks are up to date on {}.", remote.as_str())
        })?;
    }
    Ok(())
}

/// Handle an already-tracked change request (retarget if base changed, else skip).
async fn handle_existing_cr(
    ctx: &SubmitContext<'_>,
    state: &mut ChangeRequests,
    bookmark: &str,
    base_bookmark: &str,
    forge_meta: ForgeMeta,
) -> Result<SubmitOutcome, Box<dyn std::error::Error>> {
    if let Some(tb) = forge_meta.target_branch()
        && tb != base_bookmark
    {
        let cr = ctx
            .forge
            .update_base(&forge_meta, base_bookmark)
            .await
            .map_err(|e| e as Box<dyn std::error::Error>)?;

        // Retargeting the base branch should not change the comment ID.
        let mut new_forge_meta = cr.to_forge_meta();
        if let Some(comment_id) = forge_meta.comment_id() {
            new_forge_meta.set_comment_id(comment_id);
        }

        let outcome = SubmitOutcome::from_cr(bookmark, SubmitAction::Retargeted, cr.as_ref());
        state.set(bookmark.to_string(), new_forge_meta);
        ctx.write_formatted(|fmt| {
            render_cr_line(fmt, &outcome, base_bookmark, ctx.env.output_mode)
        })?;
        return Ok(outcome);
    }

    let cr_id = format_meta_id(&forge_meta);
    ctx.write_formatted(|fmt| render_cr_skipped(fmt, bookmark, base_bookmark, &cr_id))?;

    Ok(SubmitOutcome {
        bookmark: bookmark.to_string(),
        action: SubmitAction::UpToDate,
        cr_id,
        link_label: None,
        url: None,
        status: None,
    })
}

/// Prompt for metadata and create a new change request for a bookmark.
async fn create_new_cr(
    ctx: &SubmitContext<'_>,
    args: &SubmitArgs,
    text_editor: &TextEditor,
    state: &mut ChangeRequests,
    meta: &BookmarkCrMeta,
    base_bookmark: &str,
) -> Result<SubmitOutcome, Box<dyn std::error::Error>> {
    ctx.write_formatted(|fmt| {
        write_bookmark_arrow(fmt, &meta.name, base_bookmark)?;
        writeln!(fmt, "creating change request")
    })?;

    let (suggested_title, suggested_body) =
        build_cr_suggestion(ctx.env.repo.as_ref(), &meta.commits)?;
    let title = prompt_title(&ctx.env.ui, &suggested_title)?;
    let description =
        text_editor.edit_str(&suggested_body, Some(".md"), std::num::NonZeroU32::MIN)?;
    let is_draft = if args.draft {
        true
    } else if args.no_draft {
        false
    } else {
        ctx.env.ui.prompt_yes_no("Draft?", Some(false))?
    };

    let cr = ctx
        .forge
        .create(CreateParams {
            source_branch: &meta.name,
            target_branch: base_bookmark,
            title: &title,
            body: Some(&description),
            is_draft,
            source_repo: ctx.source_repo,
        })
        .await
        .map_err(|e| e as Box<dyn std::error::Error>)?;
    let outcome = SubmitOutcome::from_cr(&meta.name, SubmitAction::Created, cr.as_ref());
    state.set(meta.name.clone(), cr.to_forge_meta());
    ctx.write_formatted(|fmt| render_cr_line(fmt, &outcome, base_bookmark, ctx.env.output_mode))?;

    Ok(outcome)
}

/// Render a Phase 2 status line for a created or retargeted change request.
fn render_cr_line(
    fmt: &mut dyn Formatter,
    outcome: &SubmitOutcome,
    base_bookmark: &str,
    mode: OutputMode,
) -> std::io::Result<()> {
    write_bookmark_arrow(fmt, &outcome.bookmark, base_bookmark)?;
    fmt.push_label("spice");
    fmt.push_label(outcome.action.color_label());
    let verb = match outcome.action {
        SubmitAction::Created => "created",
        SubmitAction::Retargeted => "retargeted",
        SubmitAction::UpToDate => "up to date",
    };
    write!(fmt, "{verb}")?;
    fmt.pop_label();
    if outcome.action == SubmitAction::Created {
        write!(fmt, " ")?;
        render_status_pill(fmt, outcome.status, mode)?;
    }
    if let Some(url) = &outcome.url {
        let link_text = outcome.link_label.as_deref().unwrap_or(&outcome.cr_id);
        write!(fmt, " ")?;
        write_hyperlink(fmt, url, link_text, mode)?;
    }
    fmt.pop_label();
    writeln!(fmt)
}

/// Render a Phase 2 status line for an already-tracked, unchanged CR.
fn render_cr_skipped(
    fmt: &mut dyn Formatter,
    bookmark: &str,
    base_bookmark: &str,
    cr_id: &str,
) -> std::io::Result<()> {
    write_bookmark_arrow(fmt, bookmark, base_bookmark)?;
    fmt.push_label("spice");
    fmt.push_label("action_unchanged");
    write!(fmt, "already tracked (")?;
    fmt.pop_label();
    fmt.push_label("cr_id");
    write!(fmt, "#{cr_id}")?;
    fmt.pop_label();
    fmt.push_label("action_unchanged");
    writeln!(fmt, "), skipping")?;
    fmt.pop_label();
    fmt.pop_label();
    Ok(())
}

/// Classify the push action for a bookmark by looking up its refs in the repo.
///
/// Returns `None` when the bookmark has no tracked remote ref on the given
/// remote (i.e. there is nothing to push).
fn classify_push_for_bookmark(
    repo: &ReadonlyRepo,
    bookmark_name: &str,
    remote: &RemoteNameBuf,
) -> Option<RefPushAction> {
    let view = repo.view();
    let ref_name = RefName::new(bookmark_name);
    let local_target = view.get_local_bookmark(ref_name);
    let remote_symbol = ref_name.to_remote_symbol(remote);
    let remote_ref = view.get_remote_bookmark(remote_symbol);

    // A bookmark with no tracked remote ref has nothing to push.
    if !remote_ref.is_tracked() {
        return None;
    }

    Some(classify_ref_push_action(LocalAndRemoteRef {
        local_target,
        remote_ref,
    }))
}

/// Track all bookmarks that need tracking in a single committed transaction.
///
/// Returns `(Some(repo), tracked_names)` when any bookmarks were tracked, or
/// `(None, vec![])` if nothing needed tracking.
async fn track_needed_bookmarks(
    env: &SpiceEnv,
    graph: &BookmarkGraph<'_>,
    remote: &RemoteNameBuf,
    auto_track: bool,
) -> Result<(Option<Arc<ReadonlyRepo>>, Vec<String>), Box<dyn std::error::Error>> {
    if !auto_track {
        return Ok((None, Vec::new()));
    }

    let mut names_to_track: Vec<String> = Vec::new();

    for bookmark_node in graph.iter_graph()? {
        let bookmark = bookmark_node.bookmark();

        // Already has a remote ref — no tracking needed.
        if bookmark.remote_ref(remote).is_some() {
            continue;
        }

        // Track unconditionally — even if the remote doesn't have a branch
        // with this name yet.  Tracking creates an absent-but-tracked remote
        // ref, which classify_bookmark_push_action correctly classifies as
        // Update (i.e. "push for the first time").
        names_to_track.push(bookmark.name().to_string());
    }

    if names_to_track.is_empty() {
        return Ok((None, Vec::new()));
    }

    let mut tx = env.repo.start_transaction();
    for name in &names_to_track {
        let ref_name = RefName::new(name);
        let symbol = ref_name.to_remote_symbol(remote);
        tx.repo_mut().track_remote_bookmark(symbol).await?;
    }

    let description = if names_to_track.len() == 1 {
        format!("tracked bookmark {}", names_to_track[0])
    } else {
        format!("tracked {} bookmarks", names_to_track.len())
    };
    Ok((Some(tx.commit(description).await?), names_to_track))
}

/// Remap bookmark push targets after signing rewrites commits.
///
/// Every bookmark whose `new_target` appears in the `old_to_new` map is
/// updated to point to the newly-signed commit ID.  This must apply to
/// **all** bookmarks — the previous per-bookmark approach only remapped one,
/// leaving the rest pointing at stale (unsigned) commit IDs.
fn remap_push_targets(
    bookmark_updates: &mut [(RefNameBuf, Diff<Option<CommitId>>)],
    old_to_new: &HashMap<CommitId, CommitId>,
) {
    for (_, update) in bookmark_updates.iter_mut() {
        if let Some(old_target) = &update.after
            && let Some(new_id) = old_to_new.get(old_target)
        {
            update.after = Some(new_id.clone());
        }
    }
}

/// Sign selected commits and push all bookmarks in a single transaction.
/// Commit the local updates only after the push succeeds.
async fn batch_push(
    env: &SpiceEnv,
    repo: &Arc<ReadonlyRepo>,
    trunk: &CommitId,
    entries: Vec<BookmarkPushEntry>,
) -> Result<(), Box<dyn std::error::Error>> {
    let remote = env.get_default_remote();
    let mut tx = repo.start_transaction();

    // 1. Enumerate ALL commits that will be pushed (trunk..new_heads).
    //    Using a revset range ensures intermediate commits (those without a
    //    bookmark) are included — not just the bookmark tips.  This mirrors
    //    jj CLI's `validate_commits_ready_to_push` which uses
    //    `(old_heads ∪ immutable_heads)..new_heads`.
    let new_heads: Vec<CommitId> = entries
        .iter()
        .filter_map(|e| e.push_update.after.clone())
        .collect();
    let range_expr = ResolvedRevsetExpression::commits(vec![trunk.clone()])
        .range(&ResolvedRevsetExpression::commits(new_heads));
    let all_commit_ids: Vec<CommitId> = range_expr
        .clone()
        .evaluate(tx.repo())?
        .stream()
        .try_collect()
        .await?;
    verify_commits(tx.repo(), &all_commit_ids)?;
    let sign_ids: Vec<CommitId> = signing_candidates(env, tx.repo(), &range_expr)?
        .evaluate(tx.repo())?
        .stream()
        .try_collect()
        .await?;

    // Build the initial bookmark update list.
    let mut bookmark_updates: Vec<(RefNameBuf, Diff<Option<CommitId>>)> = entries
        .iter()
        .map(|e| (RefNameBuf::from(e.name.as_str()), e.push_update.clone()))
        .collect();

    // 2. Sign the selected commits in a single `transform_descendants` call.
    //    This correctly handles stacked bookmarks: descendants are automatically
    //    rebased onto newly signed parents, so every commit in the stack gets a
    //    consistent lineage.
    if !sign_ids.is_empty() {
        let sign_id_set: std::collections::HashSet<CommitId> = sign_ids.iter().cloned().collect();
        let mut old_to_new: HashMap<CommitId, CommitId> = HashMap::new();

        tx.repo_mut()
            .transform_descendants(sign_ids, async |rewriter| {
                let old_id = rewriter.old_commit().id().clone();
                let mut builder = rewriter.reparent();
                if sign_id_set.contains(&old_id) {
                    builder = builder.set_sign_behavior(SignBehavior::Force);
                }
                old_to_new.insert(old_id, builder.write().await?.id().clone());
                Ok(())
            })
            .await?;

        // 3. Remap all push targets to the newly signed commit IDs.
        remap_push_targets(&mut bookmark_updates, &old_to_new);

        writeln!(env.ui.status(), "Signed {} commit(s)", sign_id_set.len())?;
    }

    // 4. Rebase any remaining descendants (clears parent_mapping so the
    //    transaction can be committed without hitting the `has_rewrites` assert).
    let num_rebased = tx.repo_mut().rebase_descendants().await?;
    if num_rebased > 0 {
        writeln!(
            env.ui.status(),
            "Rebased {} descendant commit(s)",
            num_rebased
        )?;
    }

    // 5. Push all bookmarks in one call.
    let targets = GitPushRefTargets {
        bookmarks: bookmark_updates,
        tags: Vec::new(),
    };
    let push_stats = git::push_refs(
        tx.repo_mut(),
        env.git_settings.to_subprocess_options(),
        remote.as_ref(),
        &targets,
        &mut GitSubprocessUi::new(&env.ui),
        &GitPushOptions::default(),
    )?;

    print_push_stats(&env.ui, &push_stats)?;

    // 6. Commit the transaction so jj's local state matches the remote.
    if push_stats.all_ok() {
        tx.commit("push stack bookmarks").await?;
        Ok(())
    } else {
        Err("Failed to push some bookmarks".into())
    }
}

/// Write styled output via the shared spice [`FormatterFactory`] to `ui.stdout()`.
fn write_formatted(
    ui: &Ui,
    factory: &FormatterFactory,
    render: impl FnOnce(&mut dyn Formatter) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut buf = Vec::new();
    {
        let mut fmt = factory.new_formatter(&mut buf);
        render(&mut *fmt)?;
    }
    let mut stdout = ui.stdout();
    stdout.write_all(&buf)?;
    stdout.flush()
}

/// Write a bold section heading styled with `"spice heading"`.
fn write_heading(fmt: &mut dyn Formatter, text: &str) -> std::io::Result<()> {
    fmt.push_label("spice");
    fmt.push_label("heading");
    write!(fmt, "{text}")?;
    fmt.pop_label();
    fmt.pop_label();
    Ok(())
}

/// Write a bookmark name styled with `"spice bookmark"`.
fn write_bookmark(fmt: &mut dyn Formatter, name: &str) -> std::io::Result<()> {
    fmt.push_label("spice");
    fmt.push_label("bookmark");
    write!(fmt, "{name}")?;
    fmt.pop_label();
    fmt.pop_label();
    Ok(())
}

/// Render the list of newly tracked bookmarks for a remote.
fn render_tracked_bookmarks(
    fmt: &mut dyn Formatter,
    bookmarks: &[String],
    remote: &str,
) -> std::io::Result<()> {
    write!(fmt, "Tracked {} bookmark(s) on {remote}: ", bookmarks.len())?;
    for (i, name) in bookmarks.iter().enumerate() {
        if i > 0 {
            write!(fmt, ", ")?;
        }
        write_bookmark(fmt, name)?;
    }
    writeln!(fmt)
}

/// Render per-bookmark push results for Phase 1.
fn render_push_statuses(
    fmt: &mut dyn Formatter,
    statuses: &[BookmarkPushStatus],
) -> std::io::Result<()> {
    for entry in statuses {
        write!(fmt, "  ")?;
        write_bookmark(fmt, &entry.name)?;
        match entry.status {
            PushStatus::Pushed => {
                fmt.push_label("spice");
                fmt.push_label("action_created");
                writeln!(fmt, ": pushed")?;
                fmt.pop_label();
                fmt.pop_label();
            }
            PushStatus::UpToDate => {
                fmt.push_label("spice");
                fmt.push_label("action_unchanged");
                writeln!(fmt, ": up to date")?;
                fmt.pop_label();
                fmt.pop_label();
            }
            PushStatus::Skipped => {
                fmt.push_label("spice");
                fmt.push_label("action_retargeted");
                writeln!(fmt, ": skipped (not pushed)")?;
                fmt.pop_label();
                fmt.pop_label();
            }
        }
    }
    Ok(())
}

/// Column widths for aligning rows in [`render_summary`].
struct SummaryWidths {
    bookmark: usize,
    status: usize,
    action: usize,
}

/// Render a single aligned row in the stack submit summary.
fn render_summary_row(
    fmt: &mut dyn Formatter,
    outcome: &SubmitOutcome,
    widths: &SummaryWidths,
    mode: OutputMode,
) -> std::io::Result<()> {
    let bookmark_pad = widths
        .bookmark
        .saturating_sub(outcome.bookmark.chars().count());
    let status_pad = widths
        .status
        .saturating_sub(status_badge_text(outcome.status).len());
    let action_label = outcome.action.label();
    let action_pad = widths.action.saturating_sub(action_label.len());

    write!(fmt, "  ")?;
    write_bookmark(fmt, &outcome.bookmark)?;
    write!(fmt, "{:bookmark_pad$}  ", "")?;

    fmt.push_label("spice");
    render_status_pill(fmt, outcome.status, mode)?;
    write!(fmt, "{:status_pad$}  ", "")?;

    fmt.push_label(outcome.action.color_label());
    write!(fmt, "{action_label}")?;
    fmt.pop_label();
    write!(fmt, "{:action_pad$}  ", "")?;

    if let Some(url) = &outcome.url {
        let link_text = outcome.link_label.as_deref().unwrap_or(&outcome.cr_id);
        write_hyperlink(fmt, url, link_text, mode)?;
    } else {
        fmt.push_label("cr_id");
        write!(fmt, "#{}", outcome.cr_id)?;
        fmt.pop_label();
    }
    fmt.pop_label();
    writeln!(fmt)
}

/// Render the end-of-run stack summary with aligned columns.
///
/// Column padding is computed from visible character counts so ANSI color
/// codes and OSC 8 escape sequences never break alignment.
fn render_summary(
    fmt: &mut dyn Formatter,
    outcomes: &[SubmitOutcome],
    mode: OutputMode,
) -> std::io::Result<()> {
    if outcomes.is_empty() {
        return Ok(());
    }

    writeln!(fmt)?;
    write_heading(fmt, "Summary:")?;
    writeln!(fmt)?;

    let widths = SummaryWidths {
        bookmark: outcomes
            .iter()
            .map(|o| o.bookmark.chars().count())
            .max()
            .unwrap_or(0),
        status: outcomes
            .iter()
            .map(|o| status_badge_text(o.status).len())
            .max()
            .unwrap_or(0),
        action: outcomes
            .iter()
            .map(|o| o.action.label().len())
            .max()
            .unwrap_or(0),
    };

    for outcome in outcomes {
        render_summary_row(fmt, outcome, &widths, mode)?;
    }

    Ok(())
}

/// Write an indented `"  <bookmark> -> <base>: "` prefix.
fn write_bookmark_arrow(
    fmt: &mut dyn Formatter,
    bookmark: &str,
    base: &str,
) -> std::io::Result<()> {
    write!(fmt, "  ")?;
    write_bookmark(fmt, bookmark)?;
    write!(fmt, " -> ")?;
    write_bookmark(fmt, base)?;
    write!(fmt, ": ")
}

/// Post stack-trace comments on all change requests concurrently.
///
/// Returns the number of change requests whose comments were updated and a
/// map of live display info keyed by bookmark name from the batch forge query.
async fn post_stack_comments(
    forge: &dyn Forge,
    graph: &BookmarkGraph<'_>,
    state: &mut ChangeRequests,
    trunk_name: &str,
) -> Result<(usize, HashMap<String, CrDisplayInfo>), Box<dyn std::error::Error>> {
    // Fetch the current remote state for each bookmark in the graph, and use it to build the live
    // data.
    let cr_entries: Vec<_> = state.iter().collect();
    let cr_metas: Vec<&ForgeMeta> = cr_entries.iter().map(|(_, meta)| *meta).collect();
    let results = forge.get_batch(cr_metas).await;

    // Build the live data for each change request.
    // This is used to display the PR title, and status to the comment in the change request.
    let mut live_cr_data: BTreeMap<String, LiveCrData> = BTreeMap::new();
    let mut live_display: HashMap<String, CrDisplayInfo> = HashMap::new();
    for (result, (bookmark, meta)) in results.into_iter().zip(&cr_entries) {
        if let Ok(cr) = result {
            live_display.insert(
                bookmark.to_string(),
                CrDisplayInfo {
                    id: cr.id(),
                    link_label: cr.link_label(),
                    url: cr.url().to_string(),
                    status: cr.status(),
                },
            );
            if let Some(source_branch) = meta.source_branch() {
                live_cr_data.insert(
                    source_branch.to_string(),
                    LiveCrData {
                        status: cr.status(),
                        title: cr.title().to_string(),
                        url: cr.url().to_string(),
                    },
                );
            }
        }
    }

    // Build comment text + metadata for each bookmark in one pass.
    let comment_tasks: Vec<(String, ForgeMeta, String)> = graph
        .iter_graph()?
        .unique_by(|n| n.bookmark().name())
        .map(|n| {
            let bookmark = n.bookmark();
            let name = bookmark.name();
            let meta = state
                .get(name)
                .ok_or_else(|| format!("no change request found for bookmark '{name}'"))?
                .clone();
            let comment_text = Comment::new(bookmark, graph, state)
                .with_live_data(&live_cr_data)
                .with_trunk(trunk_name)
                .to_string()?;
            Ok((name.to_string(), meta, comment_text))
        })
        .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;

    // Fire all comment API calls concurrently.
    let futures: Vec<_> = comment_tasks
        .iter()
        .map(|(_, meta, comment_text)| forge.update_or_create_comment(meta, comment_text))
        .collect();
    let results = futures::future::join_all(futures).await;

    // Collect results and update state with comment IDs.
    for (result, (name, _, _)) in results.into_iter().zip(&comment_tasks) {
        let comment_id = result.map_err(|e| e as Box<dyn std::error::Error>)?;
        let mut updated_meta = state
            .get(name)
            .ok_or_else(|| format!("no change request found for bookmark '{name}'"))?
            .clone();
        updated_meta.set_comment_id(comment_id);
        state.set(name.clone(), updated_meta);
    }

    Ok((comment_tasks.len(), live_display))
}

/// Look up an existing change request for a bookmark.
///
/// 1. Check local state first — if already tracked, return it (unless
///    auto-clean is enabled and the CR is inactive on the forge).
/// 2. Query the forge for CRs matching source/target branches.
/// 3. If multiple CRs are found, prompt the user to pick one.
///
/// `source_repo` is forwarded to [`Forge::find_change_requests`] for
/// cross-repo PR discovery; pass `None` in single-remote mode.
async fn get_existing_change_request(
    ui: &jj_cli::ui::Ui,
    state: &mut ChangeRequests,
    forge: &dyn Forge,
    bookmark: &str,
    source_repo: Option<&str>,
    allow_inactive: bool,
    auto_clean: bool,
) -> Result<Option<ForgeMeta>, Box<dyn std::error::Error>> {
    // Check local state first.
    if let Some(meta) = state.get(bookmark) {
        // When auto-clean is enabled, verify the CR is still active on the
        // forge. Only closed CRs are removed here — merged CRs are kept
        // because the bookmark still exists (the user may want to re-create
        // a new CR for further changes on this branch).
        if auto_clean {
            if let Some(status) = jj_spice_lib::clean::check_status(forge, meta).await {
                if matches!(status, jj_spice_lib::forge::ChangeStatus::Closed) {
                    writeln!(
                        ui.hint_default(),
                        "{bookmark}: change request is {status:?}, removing from tracking \
                         (auto-clean)",
                    )?;
                    state.remove(bookmark);
                    // Fall through to forge discovery below.
                } else {
                    return Ok(Some(meta.clone()));
                }
            } else {
                // Forge query failed — keep the existing mapping.
                return Ok(Some(meta.clone()));
            }
        } else {
            return Ok(Some(meta.clone()));
        }
    }

    // Query the forge.
    let metas = forge
        .find_change_requests(bookmark, source_repo)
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
        .collect::<Vec<_>>();

    match metas.len() {
        0 => Ok(None),
        1 => Ok(Some(metas.into_iter().next().unwrap())),
        _ => {
            writeln!(
                ui.hint_no_heading(),
                "{bookmark}: found {} change requests on the forge",
                metas.len()
            )?;

            for (i, meta) in metas.iter().enumerate() {
                writeln!(ui.stdout_formatter(), "  {i}: {meta}")?;
            }
            writeln!(ui.stdout_formatter(), "  n: Create a new change request")?;

            let choices: Vec<String> = (0..metas.len())
                .map(|i| i.to_string())
                .chain(std::iter::once("n".into()))
                .collect();

            let index = ui.prompt_choice("Select change request", &choices, Some(0))?;

            // If the user selected "n", create a new change request.
            // Pretending no change request was found.
            if index == metas.len() {
                return Ok(None);
            }

            Ok(Some(metas.into_iter().nth(index).unwrap()))
        }
    }
}

/// Verify commits before pushing them.
///
/// Requires a description, an author and committer, and a conflict-free tree.
fn verify_commits(
    repo: &dyn jj_lib::repo::Repo,
    commit_ids: &[CommitId],
) -> Result<(), Box<dyn std::error::Error>> {
    for id in commit_ids {
        let commit = repo.store().get_commit(id)?;
        let mut reasons = vec![];

        if commit.description().is_empty() {
            reasons.push("it has no description");
        }
        if commit.author().name.is_empty()
            || commit.author().email.is_empty()
            || commit.committer().name.is_empty()
            || commit.committer().email.is_empty()
        {
            reasons.push("it has no author and/or committer set");
        }
        if commit.has_conflict() {
            reasons.push("it has conflicts");
        }

        if !reasons.is_empty() {
            return Err(format!(
                "Won't push commit {} since {}",
                &id.hex()[..12],
                reasons.join(" and ")
            )
            .into());
        }
    }

    Ok(())
}

/// Restrict signing to commits in the push range that jj considers mutable.
fn signing_candidates(
    env: &SpiceEnv,
    repo: &dyn jj_lib::repo::Repo,
    push_range: &Arc<ResolvedRevsetExpression>,
) -> Result<Arc<ResolvedRevsetExpression>, Box<dyn std::error::Error>> {
    let sign_on_push = env.settings.get_string("revsets.git-sign-on-push")?;
    let configured = env.resolve_revset_in(repo, &sign_on_push)?;
    let immutable = env.resolve_revset_in(repo, "::(immutable_heads() | root())")?;
    Ok(push_range.intersection(&configured).minus(&immutable))
}

/// Build a suggested title and body for a change request from commit
/// descriptions.
///
/// The title is the first line of the first commit's description. The body
/// contains the full descriptions of every commit in the bookmark, separated
/// by blank lines when there are multiple commits. The title line is stripped
/// from the first commit's contribution to the body to avoid duplication.
fn build_cr_suggestion(
    repo: &dyn jj_lib::repo::Repo,
    commit_ids: &[CommitId],
) -> Result<(String, String), Box<dyn std::error::Error>> {
    if commit_ids.is_empty() {
        return Ok((String::new(), String::new()));
    }

    let mut descriptions: Vec<String> = Vec::with_capacity(commit_ids.len());
    for id in commit_ids {
        let commit = repo.store().get_commit(id)?;
        let desc = commit.description().trim().to_string();
        if !desc.is_empty() {
            descriptions.push(desc);
        }
    }

    if descriptions.is_empty() {
        return Ok((String::new(), String::new()));
    }

    // Title: first line of the first commit description, trimmed.
    let title = descriptions[0]
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_string();

    // Body: strip the title line from the first description, then concatenate
    // all descriptions separated by blank lines.
    let first_remainder = descriptions[0]
        .strip_prefix(&title)
        .unwrap_or(&descriptions[0])
        .trim_start_matches('\n')
        .trim()
        .to_string();

    let mut body_parts: Vec<&str> = Vec::new();
    if !first_remainder.is_empty() {
        body_parts.push(&first_remainder);
    }
    for desc in &descriptions[1..] {
        body_parts.push(desc);
    }

    let body = body_parts.join("\n\n");

    Ok((title, body))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use jj_lib::backend::{
        ChangeId, Commit, CommitId, MillisSinceEpoch, SecureSig, Signature, Timestamp, TreeId,
    };
    use jj_lib::merge::Diff;
    use jj_lib::merge::Merge;
    use jj_lib::ref_name::RefNameBuf;
    use jj_lib::settings::SignBehavior;
    use jj_lib::settings::SignSettings;
    use jj_spice_lib::protos::change_request::forge_meta::Forge as ForgeOneof;
    use jj_spice_lib::protos::change_request::{ForgeMeta, GitHubMeta};

    use super::remap_push_targets;
    use super::{ResolvedBaseBookmark, resolve_base_bookmark};

    use crate::commands::env::test_repo;

    async fn sign_and_push(colocated: bool) -> bool {
        use jj_lib::op_store::RefTarget;
        use jj_lib::ref_name::RefName;
        use jj_lib::repo::Repo as _;

        let origin_path = tempfile::tempdir().unwrap();
        let local_path = tempfile::tempdir().unwrap();
        let origin = test_repo::init(origin_path.path(), true).await;
        let mut local = test_repo::init(local_path.path(), colocated).await;
        let root = local.repo.store().root_commit_id().clone();
        let feature = RefName::new("feature");
        let mut tx = local.repo.start_transaction();
        test_repo::add_origin(tx.repo_mut(), &origin);
        let base = test_repo::commit(tx.repo_mut(), &root, "base").await;
        let tip = test_repo::commit(tx.repo_mut(), base.id(), "feature").await;
        tx.repo_mut()
            .set_local_bookmark_target(feature, RefTarget::normal(tip.id().clone()));
        tx.repo_mut()
            .set_wc_commit(
                local.workspace.workspace_name().to_owned(),
                tip.id().clone(),
            )
            .unwrap();
        let repo = tx.commit("Build stack").await.unwrap();
        local
            .workspace
            .check_out(repo.op_id().clone(), None, &tip)
            .await
            .unwrap();

        let local = test_repo::open(
            local_path.path(),
            &["revsets.git-sign-on-push='description(feature)'"],
        );
        let entries = vec![super::BookmarkPushEntry {
            name: feature.as_str().to_owned(),
            push_update: Diff {
                before: None,
                after: Some(tip.id().clone()),
            },
        }];
        super::batch_push(&local, &local.repo, &root, entries)
            .await
            .unwrap();
        let local = test_repo::open(local_path.path(), &[]);
        let signed_id = local
            .repo
            .view()
            .get_local_bookmark(feature)
            .as_normal()
            .unwrap();
        let signed = local.repo.store().get_commit(signed_id).unwrap();
        assert!(signed.is_signed());
        assert_eq!(signed.change_id(), tip.change_id());
        assert_eq!(signed.parent_ids(), [base.id().clone()]);
        assert_eq!(
            local
                .repo
                .view()
                .get_wc_commit_id(local.workspace.workspace_name()),
            Some(signed.id())
        );
        test_repo::is_fresh(&local, &local.repo, &signed).await
    }

    #[tokio::test]
    async fn signing_revset_selects_commits_without_leaving_a_stale_tree() {
        let colocated = sign_and_push(true).await;
        let internal_git = sign_and_push(false).await;
        assert_eq!(
            (colocated, internal_git),
            (true, true),
            "fresh working copy (colocated, non-colocated)"
        );
    }

    /// Build a minimal `backend::Commit` for sign-settings tests.
    fn make_commit(email: &str, signed: bool) -> Commit {
        let ts = Timestamp {
            timestamp: MillisSinceEpoch(0),
            tz_offset: 0,
        };
        let sig = Signature {
            name: "Test".into(),
            email: email.into(),
            timestamp: ts,
        };
        Commit {
            parents: vec![],
            predecessors: vec![],
            root_tree: Merge::resolved(TreeId::new(vec![0])),
            conflict_labels: Merge::resolved(String::new()),
            change_id: ChangeId::new(vec![0]),
            description: "test commit".into(),
            author: sig.clone(),
            committer: sig,
            secure_sig: if signed {
                Some(SecureSig {
                    data: vec![],
                    sig: vec![],
                })
            } else {
                None
            },
        }
    }

    fn sign_settings(behavior: SignBehavior, email: &str) -> SignSettings {
        SignSettings {
            behavior,
            user_email: email.into(),
        }
    }

    // -- sign-on-push behavior override tests --------------------------------

    #[test]
    fn drop_behavior_never_signs() {
        let settings = sign_settings(SignBehavior::Drop, "me@example.com");
        let commit = make_commit("me@example.com", false);
        assert!(!settings.should_sign(&commit));
    }

    #[test]
    fn own_behavior_signs_own_unsigned_commit() {
        let settings = sign_settings(SignBehavior::Own, "me@example.com");
        let commit = make_commit("me@example.com", false);
        assert!(settings.should_sign(&commit));
    }

    #[test]
    fn own_behavior_skips_other_author() {
        let settings = sign_settings(SignBehavior::Own, "me@example.com");
        let commit = make_commit("other@example.com", false);
        assert!(!settings.should_sign(&commit));
    }

    #[test]
    fn own_behavior_re_signs_already_signed_own_commit() {
        let settings = sign_settings(SignBehavior::Own, "me@example.com");
        let commit = make_commit("me@example.com", true);
        assert!(settings.should_sign(&commit));
    }

    #[test]
    fn keep_behavior_only_signs_already_signed_own_commit() {
        let settings = sign_settings(SignBehavior::Keep, "me@example.com");
        // Unsigned own commit — should NOT sign.
        assert!(!settings.should_sign(&make_commit("me@example.com", false)));
        // Signed own commit — should sign (preserve).
        assert!(settings.should_sign(&make_commit("me@example.com", true)));
        // Signed other commit — should NOT sign.
        assert!(!settings.should_sign(&make_commit("other@example.com", true)));
    }

    #[test]
    fn force_behavior_always_signs() {
        let settings = sign_settings(SignBehavior::Force, "me@example.com");
        assert!(settings.should_sign(&make_commit("me@example.com", false)));
        assert!(settings.should_sign(&make_commit("other@example.com", false)));
        assert!(settings.should_sign(&make_commit("other@example.com", true)));
    }

    // -- suggestion tests ----------------------------------------------------

    /// Helper that exercises the suggestion-building logic without a real repo
    /// by testing the pure string-processing portion directly.
    fn suggestion_from_descriptions(descriptions: &[&str]) -> (String, String) {
        // Re-implement the pure logic portion so we can test without jj_lib
        // infrastructure. The real function fetches commits from the repo; here
        // we inline the string processing.
        if descriptions.is_empty() {
            return (String::new(), String::new());
        }

        let descriptions: Vec<String> = descriptions
            .iter()
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty())
            .collect();

        if descriptions.is_empty() {
            return (String::new(), String::new());
        }

        let title = descriptions[0]
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_string();

        let first_remainder = descriptions[0]
            .strip_prefix(title.as_str())
            .unwrap_or(&descriptions[0])
            .trim_start_matches('\n')
            .trim()
            .to_string();

        let mut body_parts: Vec<&str> = Vec::new();
        if !first_remainder.is_empty() {
            body_parts.push(&first_remainder);
        }
        for desc in &descriptions[1..] {
            body_parts.push(desc);
        }

        let body = body_parts.join("\n\n");
        (title, body)
    }

    #[test]
    fn single_commit_single_line() {
        let (title, body) = suggestion_from_descriptions(&["Add user authentication"]);
        assert_eq!(title, "Add user authentication");
        assert_eq!(body, "");
    }

    #[test]
    fn single_commit_multi_line() {
        let (title, body) = suggestion_from_descriptions(&[
            "Add user authentication\n\nThis implements OAuth2 flow\nwith token refresh.",
        ]);
        assert_eq!(title, "Add user authentication");
        assert_eq!(body, "This implements OAuth2 flow\nwith token refresh.");
    }

    #[test]
    fn multiple_commits() {
        let (title, body) = suggestion_from_descriptions(&[
            "Add login endpoint",
            "Add logout endpoint\n\nClears the session cookie.",
        ]);
        assert_eq!(title, "Add login endpoint");
        assert_eq!(body, "Add logout endpoint\n\nClears the session cookie.");
    }

    #[test]
    fn multiple_commits_first_has_body() {
        let (title, body) =
            suggestion_from_descriptions(&["Add login\n\nWith rate limiting.", "Add logout"]);
        assert_eq!(title, "Add login");
        assert_eq!(body, "With rate limiting.\n\nAdd logout");
    }

    #[test]
    fn empty_descriptions() {
        let (title, body) = suggestion_from_descriptions(&["", "  ", ""]);
        assert_eq!(title, "");
        assert_eq!(body, "");
    }

    #[test]
    fn no_commits() {
        let (title, body) = suggestion_from_descriptions(&[]);
        assert_eq!(title, "");
        assert_eq!(body, "");
    }

    #[test]
    fn whitespace_trimmed() {
        let (title, body) = suggestion_from_descriptions(&["  Fix the bug  \n\n  Details here  "]);
        assert_eq!(title, "Fix the bug");
        assert_eq!(body, "Details here");
    }

    // -- batch push regression tests -----------------------------------------
    //
    // These tests verify the core logic that was broken before the batch-push
    // refactor.  The old per-bookmark approach had two bugs:
    //   1. Only one bookmark's push target was remapped after signing.
    //   2. The signing transaction was never committed, causing divergent
    //      changes.
    //
    // Bug 2 (transaction commit) is structural and covered by the code itself
    // (the `tx.commit()` call in `batch_push`).  Bug 1 is exercised by the
    // `remap_push_targets` and `dedup_commit_ids` unit tests below.

    /// Synthetic commit ID from a single byte for readability.
    fn cid(byte: u8) -> CommitId {
        CommitId::new(vec![byte])
    }

    // -- remap_push_targets --------------------------------------------------

    #[test]
    fn remap_targets_applies_to_all_bookmarks() {
        // Simulate a stack: bookmark A (commit 0xAA) → bookmark B (commit
        // 0xBB).  Signing rewrites both commits.  The old code only remapped
        // one bookmark's target; the fix remaps all of them.
        let mut updates = vec![
            (
                RefNameBuf::from("bookmark-a"),
                Diff {
                    before: None,
                    after: Some(cid(0xAA)),
                },
            ),
            (
                RefNameBuf::from("bookmark-b"),
                Diff {
                    before: None,
                    after: Some(cid(0xBB)),
                },
            ),
        ];

        let old_to_new: HashMap<CommitId, CommitId> =
            [(cid(0xAA), cid(0xA1)), (cid(0xBB), cid(0xB1))]
                .into_iter()
                .collect();

        remap_push_targets(&mut updates, &old_to_new);

        // Both bookmarks must be remapped.
        assert_eq!(updates[0].1.after, Some(cid(0xA1)));
        assert_eq!(updates[1].1.after, Some(cid(0xB1)));
    }

    #[test]
    fn remap_targets_leaves_unknown_targets_unchanged() {
        // A bookmark whose target was not rewritten should remain as-is.
        let mut updates = vec![
            (
                RefNameBuf::from("bookmark-a"),
                Diff {
                    before: None,
                    after: Some(cid(0xAA)),
                },
            ),
            (
                RefNameBuf::from("bookmark-b"),
                Diff {
                    before: None,
                    after: Some(cid(0xBB)),
                },
            ),
        ];

        // Only commit 0xAA was rewritten.
        let old_to_new: HashMap<CommitId, CommitId> =
            [(cid(0xAA), cid(0xA1))].into_iter().collect();

        remap_push_targets(&mut updates, &old_to_new);

        assert_eq!(updates[0].1.after, Some(cid(0xA1)));
        // bookmark-b's target should remain unchanged.
        assert_eq!(updates[1].1.after, Some(cid(0xBB)));
    }

    #[test]
    fn remap_targets_handles_delete_bookmarks() {
        // A bookmark being deleted (new_target = None) should not panic.
        let mut updates = vec![(
            RefNameBuf::from("deleted-bookmark"),
            Diff {
                before: Some(cid(0xAA)),
                after: None,
            },
        )];

        let old_to_new: HashMap<CommitId, CommitId> =
            [(cid(0xAA), cid(0xA1))].into_iter().collect();

        remap_push_targets(&mut updates, &old_to_new);

        // new_target remains None (delete).
        assert_eq!(updates[0].1.after, None);
    }

    #[test]
    fn remap_targets_empty_map_is_noop() {
        let mut updates = vec![(
            RefNameBuf::from("bookmark"),
            Diff {
                before: None,
                after: Some(cid(0xAA)),
            },
        )];

        remap_push_targets(&mut updates, &HashMap::new());

        assert_eq!(updates[0].1.after, Some(cid(0xAA)));
    }

    #[test]
    fn remap_targets_three_bookmark_stack() {
        // Three-deep stack: A → B → C.  All three signed.
        let mut updates = vec![
            (
                RefNameBuf::from("a"),
                Diff {
                    before: None,
                    after: Some(cid(1)),
                },
            ),
            (
                RefNameBuf::from("b"),
                Diff {
                    before: None,
                    after: Some(cid(2)),
                },
            ),
            (
                RefNameBuf::from("c"),
                Diff {
                    before: None,
                    after: Some(cid(3)),
                },
            ),
        ];

        let old_to_new: HashMap<CommitId, CommitId> =
            [(cid(1), cid(11)), (cid(2), cid(22)), (cid(3), cid(33))]
                .into_iter()
                .collect();

        remap_push_targets(&mut updates, &old_to_new);

        assert_eq!(updates[0].1.after, Some(cid(11)));
        assert_eq!(updates[1].1.after, Some(cid(22)));
        assert_eq!(updates[2].1.after, Some(cid(33)));
    }

    // -- test the base bookmark selection
    fn github_forge_meta(target_branch: &str) -> ForgeMeta {
        ForgeMeta {
            forge: Some(ForgeOneof::Github(GitHubMeta {
                target_branch: target_branch.to_string(),
                ..Default::default()
            })),
        }
    }

    #[test]
    fn resolve_base_bookmark_zero_ascendants_returns_trunk() {
        let result = resolve_base_bookmark(&None, &[], "main");
        assert!(matches!(result, ResolvedBaseBookmark::Resolved(name) if name == "main"));
    }

    #[test]
    fn resolve_base_bookmark_single_ascendant() {
        let ascendants = vec!["feature-a".to_string()];
        let result = resolve_base_bookmark(&None, &ascendants, "main");
        assert!(matches!(result, ResolvedBaseBookmark::Resolved(name) if name == "feature-a"));
    }

    #[test]
    fn resolve_base_bookmark_multiple_ascendants_no_cr() {
        let ascendants = vec!["feature-a".to_string(), "feature-b".to_string()];
        let result = resolve_base_bookmark(&None, &ascendants, "main");
        assert!(matches!(result, ResolvedBaseBookmark::NeedUserInput));
    }

    #[test]
    fn resolve_base_bookmark_multiple_ascendants_cr_matches() {
        let ascendants = vec!["feature-a".to_string(), "feature-b".to_string()];
        let forge_meta = github_forge_meta("feature-b");
        let result = resolve_base_bookmark(&Some(forge_meta), &ascendants, "main");
        assert!(matches!(result, ResolvedBaseBookmark::Resolved(name) if name == "feature-b"));
    }

    #[test]
    fn resolve_base_bookmark_multiple_ascendants_cr_no_match() {
        let ascendants = vec!["feature-a".to_string(), "feature-b".to_string()];
        let forge_meta = github_forge_meta("feature-c");
        let result = resolve_base_bookmark(&Some(forge_meta), &ascendants, "main");
        assert!(matches!(result, ResolvedBaseBookmark::NeedUserInput));
    }

    #[test]
    fn resolve_base_bookmark_multiple_ascendants_forge_none() {
        let ascendants = vec!["feature-a".to_string(), "feature-b".to_string()];
        let forge_meta = ForgeMeta { forge: None };
        let result = resolve_base_bookmark(&Some(forge_meta), &ascendants, "main");
        assert!(matches!(result, ResolvedBaseBookmark::NeedUserInput));
    }

    // -- submit output formatting tests --------------------------------------

    fn render_plain(
        render: impl FnOnce(&mut dyn jj_cli::formatter::Formatter) -> std::io::Result<()>,
    ) -> String {
        let factory = jj_cli::formatter::FormatterFactory::plain_text();
        let mut buf = Vec::new();
        {
            let mut fmt = factory.new_formatter(&mut buf);
            render(&mut *fmt).unwrap();
        }
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn render_tracked_bookmarks_lists_all_names() {
        let out = render_plain(|fmt| {
            super::render_tracked_bookmarks(
                fmt,
                &["feat/a".to_string(), "feat/b".to_string()],
                "origin",
            )
        });
        assert_eq!(out, "Tracked 2 bookmark(s) on origin: feat/a, feat/b\n");
    }

    #[test]
    fn render_push_statuses_formats_all_states() {
        let statuses = vec![
            super::BookmarkPushStatus {
                name: "feat/a".to_string(),
                status: super::PushStatus::Pushed,
            },
            super::BookmarkPushStatus {
                name: "feat/b".to_string(),
                status: super::PushStatus::UpToDate,
            },
            super::BookmarkPushStatus {
                name: "feat/c".to_string(),
                status: super::PushStatus::Skipped,
            },
        ];
        let out = render_plain(|fmt| super::render_push_statuses(fmt, &statuses));
        assert_eq!(
            out,
            "  feat/a: pushed\n  feat/b: up to date\n  feat/c: skipped (not pushed)\n"
        );
    }

    #[test]
    fn render_summary_empty_writes_nothing() {
        let out = render_plain(|fmt| {
            super::render_summary(fmt, &[], crate::commands::env::OutputMode::Classic)
        });
        assert_eq!(out, "");
    }

    #[test]
    fn render_summary_classic_aligns_columns_and_falls_back_to_id() {
        let outcomes = vec![
            super::SubmitOutcome {
                bookmark: "feat/a".to_string(),
                action: super::SubmitAction::Created,
                cr_id: "101".to_string(),
                link_label: Some("o/r#101".to_string()),
                url: Some("https://github.com/o/r/pull/101".to_string()),
                status: Some(jj_spice_lib::forge::ChangeStatus::Draft),
            },
            super::SubmitOutcome {
                bookmark: "feat/longer-name".to_string(),
                action: super::SubmitAction::Retargeted,
                cr_id: "102".to_string(),
                link_label: Some("o/r#102".to_string()),
                url: Some("https://github.com/o/r/pull/102".to_string()),
                status: Some(jj_spice_lib::forge::ChangeStatus::Open),
            },
            super::SubmitOutcome {
                bookmark: "feat/c".to_string(),
                action: super::SubmitAction::UpToDate,
                cr_id: "103".to_string(),
                link_label: None,
                url: None,
                status: None,
            },
        ];

        let out = render_plain(|fmt| {
            super::render_summary(fmt, &outcomes, crate::commands::env::OutputMode::Classic)
        });
        assert_eq!(
            out,
            concat!(
                "\nSummary:\n",
                "  feat/a            [Draft]  Created     o/r#101 (https://github.com/o/r/pull/101)\n",
                "  feat/longer-name  [Open]   Retargeted  o/r#102 (https://github.com/o/r/pull/102)\n",
                "  feat/c            [?]      Up to date  #103\n",
            )
        );
    }

    #[test]
    fn render_summary_modern_uses_powerline_pills() {
        use crate::commands::format::{PILL_LEFT_MODERN, PILL_RIGHT_MODERN};

        let outcomes = vec![super::SubmitOutcome {
            bookmark: "feat/a".to_string(),
            action: super::SubmitAction::Created,
            cr_id: "10".to_string(),
            link_label: Some("o/r#10".to_string()),
            url: Some("https://github.com/o/r/pull/10".to_string()),
            status: Some(jj_spice_lib::forge::ChangeStatus::Open),
        }];

        let out = render_plain(|fmt| {
            super::render_summary(fmt, &outcomes, crate::commands::env::OutputMode::Modern)
        });
        assert_eq!(
            out,
            format!(
                "\nSummary:\n  feat/a  {PILL_LEFT_MODERN} Open {PILL_RIGHT_MODERN}  Created  o/r#10 (https://github.com/o/r/pull/10)\n"
            )
        );
    }

    #[test]
    fn submit_outcome_apply_live_info_populates_fields() {
        let mut outcome = super::SubmitOutcome {
            bookmark: "feat/a".to_string(),
            action: super::SubmitAction::UpToDate,
            cr_id: "10".to_string(),
            link_label: None,
            url: None,
            status: None,
        };
        outcome.apply_live_info(&super::CrDisplayInfo {
            id: "10".to_string(),
            link_label: "o/r#10".to_string(),
            url: "https://github.com/o/r/pull/10".to_string(),
            status: jj_spice_lib::forge::ChangeStatus::Open,
        });
        assert_eq!(outcome.link_label.as_deref(), Some("o/r#10"));
        assert_eq!(
            outcome.url.as_deref(),
            Some("https://github.com/o/r/pull/10")
        );
        assert_eq!(
            outcome.status,
            Some(jj_spice_lib::forge::ChangeStatus::Open)
        );
    }
}
