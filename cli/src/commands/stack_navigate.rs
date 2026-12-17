use std::collections::BTreeSet;
use std::io::Write as _;

use futures::executor::block_on;
use jj_cli::cli_args::GlobalArgs;
use jj_cli::cli_util::update_working_copy;
use jj_cli::ui::Ui;
use jj_lib::backend::CommitId;
use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::matchers::{EverythingMatcher, NothingMatcher};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::revset::RevsetExpression;
use jj_lib::working_copy::SnapshotOptions;
use jj_spice_lib::bookmark::graph::BookmarkGraph;

use super::cli::{NavigateArgs, NavigateTarget};
use super::env::SpiceEnv;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    Prev,
    Next,
}

impl Direction {
    fn label(self) -> &'static str {
        match self {
            Self::Prev => "prev",
            Self::Next => "next",
        }
    }

    fn bound_name(self) -> &'static str {
        match self {
            Self::Prev => "root",
            Self::Next => "head",
        }
    }

    fn prompt(self) -> &'static str {
        match self {
            Self::Prev => "Select previous bookmark",
            Self::Next => "Select next bookmark",
        }
    }
}

struct ResolvedTarget {
    name: String,
    commit_id: CommitId,
}

/// Execute `jj-spice stack navigate`.
pub(crate) async fn run(
    args: &NavigateArgs,
    global_args: &GlobalArgs,
    env: &mut SpiceEnv,
    trunk: &CommitId,
) -> Result<(), Box<dyn std::error::Error>> {
    validate_global_args(global_args)?;
    snapshot_working_copy(env).await?;

    let workspace_name = env.workspace.workspace_name().to_owned();
    let wc_id = env
        .repo
        .view()
        .get_wc_commit_id(&workspace_name)
        .ok_or("working copy has no commit")?
        .clone();

    let target = resolve_target_commit(env, trunk, &wc_id, args.target)?;

    if !args.new && target.commit_id == wc_id {
        writeln!(env.ui.status(), "Already at bookmark '{}'.", target.name)?;
        return Ok(());
    }

    if !args.new && is_immutable(env, &target.commit_id).await? {
        return Err(format!(
            "bookmark '{}' points to an immutable commit; pass --new to create a new commit on top",
            target.name
        )
        .into());
    }

    apply_navigation(env, &wc_id, &target, args.new).await
}

fn validate_global_args(global_args: &GlobalArgs) -> Result<(), Box<dyn std::error::Error>> {
    if global_args.ignore_working_copy {
        return Err("cannot navigate when --ignore-working-copy is set".into());
    }
    if global_args.at_operation.is_some() {
        return Err("cannot navigate when --at-operation is set".into());
    }
    Ok(())
}

fn resolve_target_commit(
    env: &SpiceEnv,
    trunk: &CommitId,
    wc_id: &CommitId,
    target: NavigateTarget,
) -> Result<ResolvedTarget, Box<dyn std::error::Error>> {
    let graph = BookmarkGraph::build_active_graph(env.repo.as_ref(), trunk, wc_id)?;
    let index = env.repo.index();
    let ctx = StackContext {
        graph: &graph,
        wc_id,
        is_ancestor: |anc: &CommitId, desc: &CommitId| Ok(block_on(index.is_ancestor(anc, desc))?),
    };
    let name = ctx.resolve_target(target, |prompt, candidates| {
        prompt_bookmark(&env.ui, prompt, candidates)
    })?;
    let commit_id = graph
        .get_node(&name)
        .and_then(|node| node.commits().first())
        .ok_or_else(|| format!("bookmark '{name}' has no resolved commit"))?
        .clone();
    Ok(ResolvedTarget { name, commit_id })
}

async fn apply_navigation(
    env: &mut SpiceEnv,
    wc_id: &CommitId,
    target: &ResolvedTarget,
    create_new: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let workspace_name = env.workspace.workspace_name().to_owned();
    let old_wc_commit = env.repo.store().get_commit_async(wc_id).await?;
    let target_commit = env.repo.store().get_commit_async(&target.commit_id).await?;

    let mut tx = env.repo.start_transaction();
    let (new_wc_commit, tx_desc) = if create_new {
        let commit = tx
            .repo_mut()
            .check_out(workspace_name, &target_commit)
            .await?;
        (
            commit,
            format!("navigate to new commit on bookmark {}", target.name),
        )
    } else {
        tx.repo_mut().edit(workspace_name, &target_commit).await?;
        (
            target_commit.clone(),
            format!("navigate to bookmark {}", target.name),
        )
    };

    tx.repo_mut().rebase_descendants().await?;
    let new_repo = tx.commit(tx_desc).await?;
    update_working_copy(
        &new_repo,
        &mut env.workspace,
        Some(&old_wc_commit),
        &new_wc_commit,
    )
    .await?;
    env.repo = new_repo;

    print_navigation_status(&env.ui, &target.name, new_wc_commit.id(), create_new)?;
    Ok(())
}

fn print_navigation_status(
    ui: &Ui,
    target_name: &str,
    commit_id: &CommitId,
    create_new: bool,
) -> std::io::Result<()> {
    let short_commit = &commit_id.hex()[..8];
    if create_new {
        writeln!(
            ui.status(),
            "Working copy (@) now at new commit {short_commit} on bookmark '{target_name}'."
        )
    } else {
        writeln!(
            ui.status(),
            "Working copy (@) now at bookmark '{target_name}' ({short_commit})."
        )
    }
}

struct SnapshotUpdate<'a> {
    workspace_name: jj_lib::ref_name::WorkspaceNameBuf,
    wc_commit: &'a jj_lib::commit::Commit,
    new_tree: jj_lib::merged_tree::MergedTree,
    wc_is_immutable: bool,
}

/// Snapshot any uncommitted on-disk changes into the working-copy commit before
/// moving `@`, preventing data loss when checking out another commit.
async fn snapshot_working_copy(env: &mut SpiceEnv) -> Result<(), Box<dyn std::error::Error>> {
    let workspace_name = env.workspace.workspace_name().to_owned();
    let Some(wc_id) = env.repo.view().get_wc_commit_id(&workspace_name).cloned() else {
        return Ok(());
    };
    let wc_commit = env.repo.store().get_commit_async(&wc_id).await?;
    let wc_is_immutable = is_immutable(env, wc_commit.id()).await?;

    let mut locked_ws = env.workspace.start_working_copy_mutation().await?;
    let options = SnapshotOptions {
        base_ignores: GitIgnoreFile::empty(),
        progress: None,
        start_tracking_matcher: &EverythingMatcher,
        force_tracking_matcher: &NothingMatcher,
        max_new_file_size: u64::MAX,
    };
    let (new_tree, _stats) = locked_ws.locked_wc().snapshot(&options).await?;

    if new_tree.tree_ids_and_labels() != wc_commit.tree().tree_ids_and_labels() {
        let update = SnapshotUpdate {
            workspace_name,
            wc_commit: &wc_commit,
            new_tree,
            wc_is_immutable,
        };
        let new_repo = commit_snapshot(&env.repo, update).await?;
        locked_ws.finish(new_repo.op_id().clone()).await?;
        env.repo = new_repo;
    }

    Ok(())
}

async fn commit_snapshot(
    repo: &std::sync::Arc<jj_lib::repo::ReadonlyRepo>,
    update: SnapshotUpdate<'_>,
) -> Result<std::sync::Arc<jj_lib::repo::ReadonlyRepo>, Box<dyn std::error::Error>> {
    let mut tx = repo.start_transaction();
    tx.set_is_snapshot(true);
    let new_wc_commit = if update.wc_is_immutable {
        tx.repo_mut()
            .new_commit(vec![update.wc_commit.id().clone()], update.new_tree)
            .write()
            .await?
    } else {
        tx.repo_mut()
            .rewrite_commit(update.wc_commit)
            .set_tree(update.new_tree)
            .write()
            .await?
    };
    tx.repo_mut()
        .set_wc_commit(update.workspace_name, new_wc_commit.id().clone())?;
    tx.repo_mut().rebase_descendants().await?;
    Ok(tx.commit("snapshot working copy").await?)
}

/// Return true if `commit_id` is in `::immutable_heads()`.
async fn is_immutable(
    env: &SpiceEnv,
    commit_id: &CommitId,
) -> Result<bool, Box<dyn std::error::Error>> {
    let immutable_expr = env.resolve_revset_in(env.repo.as_ref(), "::immutable_heads()")?;
    let revset = immutable_expr
        .intersection(&RevsetExpression::commit(commit_id.clone()))
        .evaluate(env.repo.as_ref())?;
    Ok(!revset.is_empty().await?)
}

/// Prompt the user to choose one bookmark when multiple candidates exist.
fn prompt_bookmark(
    ui: &Ui,
    prompt: &str,
    candidates: &[String],
) -> Result<String, Box<dyn std::error::Error>> {
    writeln!(ui.stdout_formatter(), "Multiple target bookmarks found:")?;
    for (i, name) in candidates.iter().enumerate() {
        writeln!(ui.stdout_formatter(), "  {i}: {name}")?;
    }
    let choices: Vec<String> = (0..candidates.len()).map(|i| i.to_string()).collect();
    let index = ui.prompt_choice(prompt, &choices, Some(0))?;
    Ok(candidates[index].clone())
}

struct StackContext<'a, A> {
    graph: &'a BookmarkGraph<'a>,
    wc_id: &'a CommitId,
    is_ancestor: A,
}

impl<A> StackContext<'_, A>
where
    A: Fn(&CommitId, &CommitId) -> Result<bool, Box<dyn std::error::Error>>,
{
    /// Resolve the destination bookmark name in `graph` from `wc_id` and `target`.
    fn resolve_target<S>(
        &self,
        target: NavigateTarget,
        mut select: S,
    ) -> Result<String, Box<dyn std::error::Error>>
    where
        S: FnMut(&str, &[String]) -> Result<String, Box<dyn std::error::Error>>,
    {
        if self.graph.head_bookmarks.is_empty() && self.graph.root_bookmarks().is_empty() {
            return Err("no bookmarks found in the current stack".into());
        }

        match target {
            NavigateTarget::Head => select_candidate(
                &self.graph.head_bookmarks,
                "Select head bookmark",
                "no head bookmark found in the current stack",
                &mut select,
            ),
            NavigateTarget::Root => select_candidate(
                self.graph.root_bookmarks(),
                "Select root bookmark",
                "no root bookmark found in the current stack",
                &mut select,
            ),
            NavigateTarget::Prev { count } => {
                self.step_along_stack(Direction::Prev, count.get(), &mut select)
            }
            NavigateTarget::Next { count } => {
                self.step_along_stack(Direction::Next, count.get(), &mut select)
            }
        }
    }

    /// Walk `count` bookmark steps in `direction` from `wc_id`.
    fn step_along_stack<S>(
        &self,
        direction: Direction,
        count: usize,
        select: &mut S,
    ) -> Result<String, Box<dyn std::error::Error>>
    where
        S: FnMut(&str, &[String]) -> Result<String, Box<dyn std::error::Error>>,
    {
        let mut candidates = self.initial_candidates(direction)?;

        for step in 1..=count {
            if candidates.is_empty() {
                return Err(out_of_bounds_error(direction, count, step).into());
            }

            let chosen = select_candidate(&candidates, direction.prompt(), "", select)?;
            if step == count {
                return Ok(chosen);
            }
            candidates = neighbors_of_many(self.graph, &[chosen.as_str()], direction);
        }

        unreachable!("count is NonZeroUsize so loop executes at least once")
    }

    fn initial_candidates(
        &self,
        direction: Direction,
    ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let nodes: Vec<_> = self.graph.iter_graph()?.collect();
        let direct: Vec<&str> = nodes
            .iter()
            .filter(|node| node.commits().contains(self.wc_id))
            .map(|node| node.name())
            .collect();

        if !direct.is_empty() {
            return Ok(neighbors_of_many(self.graph, &direct, direction));
        }

        let matching = self.qualifying_bookmarks(&nodes, direction)?;
        let mut nearest = BTreeSet::new();
        for &(name, commit_id) in &matching {
            if !self.is_dominated(commit_id, &matching, direction)? {
                nearest.insert(name.to_string());
            }
        }
        Ok(nearest.into_iter().collect())
    }

    fn qualifying_bookmarks<'b>(
        &self,
        nodes: &[&'b jj_spice_lib::bookmark::graph::BookmarkNode<'b>],
        direction: Direction,
    ) -> Result<Vec<(&'b str, &'b CommitId)>, Box<dyn std::error::Error>> {
        let mut matching = Vec::new();
        for node in nodes {
            let Some(commit_id) = node.commits().first() else {
                continue;
            };
            if commit_id == self.wc_id {
                continue;
            }
            let qualifies = match direction {
                Direction::Prev => (self.is_ancestor)(commit_id, self.wc_id)?,
                Direction::Next => (self.is_ancestor)(self.wc_id, commit_id)?,
            };
            if qualifies {
                matching.push((node.name(), commit_id));
            }
        }
        Ok(matching)
    }

    fn is_dominated(
        &self,
        commit_id: &CommitId,
        matching: &[(&str, &CommitId)],
        direction: Direction,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        for &(_, other_id) in matching {
            if other_id == commit_id {
                continue;
            }
            let other_is_closer = match direction {
                Direction::Prev => (self.is_ancestor)(commit_id, other_id)?,
                Direction::Next => (self.is_ancestor)(other_id, commit_id)?,
            };
            if other_is_closer {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn out_of_bounds_error(direction: Direction, count: usize, step: usize) -> String {
    if step == 1 {
        format!("already at the {} of the stack", direction.bound_name())
    } else {
        format!(
            "cannot move {} {count} steps: reached the {} of the stack after {} step(s)",
            direction.label(),
            direction.bound_name(),
            step - 1
        )
    }
}

/// Collect sorted, deduplicated neighbor bookmark names in `direction`.
fn neighbors_of_many(
    graph: &BookmarkGraph<'_>,
    names: &[&str],
    direction: Direction,
) -> Vec<String> {
    let mut result = BTreeSet::new();
    for &name in names {
        let edges = match direction {
            Direction::Prev => graph.edges_for(name),
            Direction::Next => graph.descendants_for(name),
        };
        for edge in edges {
            result.insert(edge.target);
        }
    }
    result.into_iter().collect()
}

fn select_candidate<S>(
    candidates: &[String],
    prompt: &str,
    empty_err: &str,
    select: &mut S,
) -> Result<String, Box<dyn std::error::Error>>
where
    S: FnMut(&str, &[String]) -> Result<String, Box<dyn std::error::Error>>,
{
    match candidates {
        [] => Err(empty_err.into()),
        [only] => Ok(only.clone()),
        many => select(prompt, many),
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use clap::Parser as _;
    use jj_lib::commit::Commit;
    use jj_lib::op_store::RefTarget;
    use jj_lib::ref_name::RefName;

    use super::*;
    use crate::commands::cli::Cli;
    use crate::commands::env::test_repo;

    fn nz(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).unwrap()
    }

    fn resolve_target<A, S>(
        graph: &BookmarkGraph<'_>,
        wc_id: &CommitId,
        target: NavigateTarget,
        is_ancestor: A,
        select: S,
    ) -> Result<String, Box<dyn std::error::Error>>
    where
        A: Fn(&CommitId, &CommitId) -> Result<bool, Box<dyn std::error::Error>>,
        S: FnMut(&str, &[String]) -> Result<String, Box<dyn std::error::Error>>,
    {
        StackContext {
            graph,
            wc_id,
            is_ancestor,
        }
        .resolve_target(target, select)
    }

    fn default_global_args() -> GlobalArgs {
        Cli::try_parse_from(["jj-spice", "stack", "navigate", "head"])
            .unwrap()
            .global_args
    }

    /// Build a linear stack: `trunk -> a -> b -> c` and return `(env, trunk, a, b, c)`.
    async fn setup_linear_stack(
        path: &std::path::Path,
    ) -> (SpiceEnv, Commit, Commit, Commit, Commit) {
        let mut env = test_repo::init(path, false).await;
        let root = env.repo.store().root_commit_id().clone();

        let mut tx = env.repo.start_transaction();
        let trunk = test_repo::commit(tx.repo_mut(), &root, "trunk").await;
        let a = test_repo::commit(tx.repo_mut(), trunk.id(), "feat a").await;
        let b = test_repo::commit(tx.repo_mut(), a.id(), "feat b").await;
        let c = test_repo::commit(tx.repo_mut(), b.id(), "feat c").await;

        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(trunk.id().clone()));
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("a"), RefTarget::normal(a.id().clone()));
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("b"), RefTarget::normal(b.id().clone()));
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("c"), RefTarget::normal(c.id().clone()));

        let ws = env.workspace.workspace_name().to_owned();
        tx.repo_mut().edit(ws, &b).await.unwrap();
        tx.repo_mut().rebase_descendants().await.unwrap();
        let repo = tx.commit("setup linear stack").await.unwrap();
        update_working_copy(&repo, &mut env.workspace, None, &b)
            .await
            .unwrap();
        env.repo = repo;

        (env, trunk, a, b, c)
    }

    #[tokio::test]
    async fn resolve_linear_stack_prev_next_head_root() {
        let dir = tempfile::tempdir().unwrap();
        let (env, trunk, a, b, c) = setup_linear_stack(dir.path()).await;
        let graph =
            BookmarkGraph::build_active_graph(env.repo.as_ref(), trunk.id(), b.id()).unwrap();
        let index = env.repo.index();
        let is_anc = |anc: &CommitId, desc: &CommitId| Ok(block_on(index.is_ancestor(anc, desc))?);
        let no_prompt = |_: &str, _: &[String]| -> Result<String, Box<dyn std::error::Error>> {
            panic!("unexpected prompt")
        };

        assert_eq!(
            resolve_target(
                &graph,
                b.id(),
                NavigateTarget::Prev { count: nz(1) },
                is_anc,
                no_prompt
            )
            .unwrap(),
            "a"
        );
        assert_eq!(
            resolve_target(
                &graph,
                b.id(),
                NavigateTarget::Next { count: nz(1) },
                is_anc,
                no_prompt
            )
            .unwrap(),
            "c"
        );
        assert_eq!(
            resolve_target(
                &graph,
                a.id(),
                NavigateTarget::Next { count: nz(2) },
                is_anc,
                no_prompt
            )
            .unwrap(),
            "c"
        );
        assert_eq!(
            resolve_target(
                &graph,
                c.id(),
                NavigateTarget::Prev { count: nz(2) },
                is_anc,
                no_prompt
            )
            .unwrap(),
            "a"
        );
        assert_eq!(
            resolve_target(&graph, b.id(), NavigateTarget::Head, is_anc, no_prompt).unwrap(),
            "c"
        );
        assert_eq!(
            resolve_target(&graph, b.id(), NavigateTarget::Root, is_anc, no_prompt).unwrap(),
            "a"
        );
    }

    #[tokio::test]
    async fn resolve_out_of_bounds_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        let (env, trunk, a, b, c) = setup_linear_stack(dir.path()).await;
        let graph =
            BookmarkGraph::build_active_graph(env.repo.as_ref(), trunk.id(), b.id()).unwrap();
        let index = env.repo.index();
        let is_anc = |anc: &CommitId, desc: &CommitId| Ok(block_on(index.is_ancestor(anc, desc))?);
        let no_prompt = |_: &str, _: &[String]| -> Result<String, Box<dyn std::error::Error>> {
            panic!("unexpected prompt")
        };

        let err_at_root = resolve_target(
            &graph,
            a.id(),
            NavigateTarget::Prev { count: nz(1) },
            is_anc,
            no_prompt,
        )
        .unwrap_err()
        .to_string();
        assert!(err_at_root.contains("already at the root"), "{err_at_root}");

        let err_at_head = resolve_target(
            &graph,
            c.id(),
            NavigateTarget::Next { count: nz(1) },
            is_anc,
            no_prompt,
        )
        .unwrap_err()
        .to_string();
        assert!(err_at_head.contains("already at the head"), "{err_at_head}");

        let err_past_head = resolve_target(
            &graph,
            b.id(),
            NavigateTarget::Next { count: nz(3) },
            is_anc,
            no_prompt,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err_past_head.contains("reached the head of the stack after 1 step(s)"),
            "{err_past_head}"
        );

        let err_past_root = resolve_target(
            &graph,
            b.id(),
            NavigateTarget::Prev { count: nz(2) },
            is_anc,
            no_prompt,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err_past_root.contains("reached the root of the stack after 1 step(s)"),
            "{err_past_root}"
        );
    }

    #[tokio::test]
    async fn resolve_unbookmarked_wc_middle_above_head_and_below_root() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_repo::init(dir.path(), false).await;
        let root = env.repo.store().root_commit_id().clone();

        // trunk -> below -> a -> mid -> b -> above
        let mut tx = env.repo.start_transaction();
        let trunk = test_repo::commit(tx.repo_mut(), &root, "trunk").await;
        let below = test_repo::commit(tx.repo_mut(), trunk.id(), "below").await;
        let a = test_repo::commit(tx.repo_mut(), below.id(), "a").await;
        let mid = test_repo::commit(tx.repo_mut(), a.id(), "mid").await;
        let b = test_repo::commit(tx.repo_mut(), mid.id(), "b").await;
        let above = test_repo::commit(tx.repo_mut(), b.id(), "above").await;

        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(trunk.id().clone()));
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("a"), RefTarget::normal(a.id().clone()));
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("b"), RefTarget::normal(b.id().clone()));
        env.repo = tx.commit("unbookmarked setup").await.unwrap();

        let graph =
            BookmarkGraph::build_active_graph(env.repo.as_ref(), trunk.id(), above.id()).unwrap();
        let index = env.repo.index();
        let is_anc = |anc: &CommitId, desc: &CommitId| Ok(block_on(index.is_ancestor(anc, desc))?);
        let no_prompt = |_: &str, _: &[String]| -> Result<String, Box<dyn std::error::Error>> {
            panic!("unexpected prompt")
        };

        // Middle: prev -> a, next -> b
        assert_eq!(
            resolve_target(
                &graph,
                mid.id(),
                NavigateTarget::Prev { count: nz(1) },
                is_anc,
                no_prompt
            )
            .unwrap(),
            "a"
        );
        assert_eq!(
            resolve_target(
                &graph,
                mid.id(),
                NavigateTarget::Next { count: nz(1) },
                is_anc,
                no_prompt
            )
            .unwrap(),
            "b"
        );

        // Above head: prev 1 -> b, prev 2 -> a, next -> error
        assert_eq!(
            resolve_target(
                &graph,
                above.id(),
                NavigateTarget::Prev { count: nz(1) },
                is_anc,
                no_prompt
            )
            .unwrap(),
            "b"
        );
        assert_eq!(
            resolve_target(
                &graph,
                above.id(),
                NavigateTarget::Prev { count: nz(2) },
                is_anc,
                no_prompt
            )
            .unwrap(),
            "a"
        );
        assert!(
            resolve_target(
                &graph,
                above.id(),
                NavigateTarget::Next { count: nz(1) },
                is_anc,
                no_prompt
            )
            .is_err()
        );

        // Below root: next 1 -> a, next 2 -> b, prev -> error
        assert_eq!(
            resolve_target(
                &graph,
                below.id(),
                NavigateTarget::Next { count: nz(1) },
                is_anc,
                no_prompt
            )
            .unwrap(),
            "a"
        );
        assert_eq!(
            resolve_target(
                &graph,
                below.id(),
                NavigateTarget::Next { count: nz(2) },
                is_anc,
                no_prompt
            )
            .unwrap(),
            "b"
        );
        assert!(
            resolve_target(
                &graph,
                below.id(),
                NavigateTarget::Prev { count: nz(1) },
                is_anc,
                no_prompt
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn resolve_fork_invokes_selector_for_next_and_head() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_repo::init(dir.path(), false).await;
        let root = env.repo.store().root_commit_id().clone();

        // trunk -> base -> left
        //               \-> right
        let mut tx = env.repo.start_transaction();
        let trunk = test_repo::commit(tx.repo_mut(), &root, "trunk").await;
        let base = test_repo::commit(tx.repo_mut(), trunk.id(), "base").await;
        let left = test_repo::commit(tx.repo_mut(), base.id(), "left").await;
        let right = test_repo::commit(tx.repo_mut(), base.id(), "right").await;

        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(trunk.id().clone()));
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("base"), RefTarget::normal(base.id().clone()));
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("left"), RefTarget::normal(left.id().clone()));
        tx.repo_mut().set_local_bookmark_target(
            RefName::new("right"),
            RefTarget::normal(right.id().clone()),
        );
        env.repo = tx.commit("fork setup").await.unwrap();

        let graph =
            BookmarkGraph::build_active_graph(env.repo.as_ref(), trunk.id(), base.id()).unwrap();
        let index = env.repo.index();
        let is_anc = |anc: &CommitId, desc: &CommitId| Ok(block_on(index.is_ancestor(anc, desc))?);

        let mut seen_candidates: Vec<Vec<String>> = Vec::new();
        let chosen_next = resolve_target(
            &graph,
            base.id(),
            NavigateTarget::Next { count: nz(1) },
            is_anc,
            |_prompt, candidates| {
                seen_candidates.push(candidates.to_vec());
                Ok(candidates[1].clone())
            },
        )
        .unwrap();
        assert_eq!(chosen_next, "right");
        assert_eq!(
            seen_candidates,
            vec![vec!["left".to_string(), "right".to_string()]]
        );

        let chosen_head = resolve_target(
            &graph,
            base.id(),
            NavigateTarget::Head,
            is_anc,
            |_prompt, candidates| Ok(candidates[0].clone()),
        )
        .unwrap();
        assert_eq!(chosen_head, "left");
    }

    #[tokio::test]
    async fn run_navigates_edit_noop_and_new_and_preserves_dirty_file() {
        let dir = tempfile::tempdir().unwrap();
        let (mut env, trunk, a, b, c) = setup_linear_stack(dir.path()).await;
        let global = default_global_args();
        let ws = env.workspace.workspace_name().to_owned();

        // Write an unsnapshotted file on `b` before navigating to `a`.
        std::fs::write(dir.path().join("dirty.txt"), "unsaved work\n").unwrap();

        run(
            &NavigateArgs {
                new: false,
                target: NavigateTarget::Prev { count: nz(1) },
            },
            &global,
            &mut env,
            trunk.id(),
        )
        .await
        .unwrap();

        // Working copy is now on `a`, and `b` preserved `dirty.txt`.
        assert_eq!(env.repo.view().get_wc_commit_id(&ws), Some(a.id()));
        assert!(!dir.path().join("dirty.txt").exists());
        let b_after_id = env
            .repo
            .view()
            .get_local_bookmark(RefName::new("b"))
            .as_normal()
            .unwrap()
            .clone();
        assert_ne!(b_after_id, *b.id());

        // Navigating to `root` when already at `a` is a no-op (no new op).
        let op_before = env.repo.op_id().clone();
        run(
            &NavigateArgs {
                new: false,
                target: NavigateTarget::Root,
            },
            &global,
            &mut env,
            trunk.id(),
        )
        .await
        .unwrap();
        assert_eq!(env.repo.op_id(), &op_before);

        // Navigating to `head` with `--new` creates a new commit whose parent is `c` (rebased).
        run(
            &NavigateArgs {
                new: true,
                target: NavigateTarget::Head,
            },
            &global,
            &mut env,
            trunk.id(),
        )
        .await
        .unwrap();

        let c_after_id = env
            .repo
            .view()
            .get_local_bookmark(RefName::new("c"))
            .as_normal()
            .unwrap()
            .clone();
        assert_ne!(c_after_id, *c.id());
        let wc_id = env.repo.view().get_wc_commit_id(&ws).unwrap().clone();
        assert_ne!(wc_id, c_after_id);
        let wc_commit = env.repo.store().get_commit_async(&wc_id).await.unwrap();
        assert_eq!(wc_commit.parent_ids(), &[c_after_id]);
    }

    #[tokio::test]
    async fn run_rejects_ignore_working_copy_and_at_operation() {
        let dir = tempfile::tempdir().unwrap();
        let (mut env, trunk, _a, _b, _c) = setup_linear_stack(dir.path()).await;

        let mut ignore_wc = default_global_args();
        ignore_wc.ignore_working_copy = true;
        let err = run(
            &NavigateArgs {
                new: false,
                target: NavigateTarget::Head,
            },
            &ignore_wc,
            &mut env,
            trunk.id(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("--ignore-working-copy"), "{err}");

        let mut at_op = default_global_args();
        at_op.at_operation = Some("@".to_string());
        let err = run(
            &NavigateArgs {
                new: false,
                target: NavigateTarget::Head,
            },
            &at_op,
            &mut env,
            trunk.id(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("--at-operation"), "{err}");
    }
}
