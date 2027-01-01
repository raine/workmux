use anyhow::{Context, Result, anyhow, ensure};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::cmd::Cmd;
use crate::git;
use crate::sandbox;
use tracing::{debug, info};

use super::cleanup;
use super::context::WorkflowContext;
use super::types::{RemoveResult, WorktreeCleanupIdentity, WorktreeInfo};

/// A clean linked Git worktree and the exact branch tip the user selected.
#[derive(Clone, Debug)]
pub struct MarkedWorktree {
    pub path: PathBuf,
    pub handle: String,
    pub branch: String,
    pub unmerged: bool,
    identity: WorktreeCleanupIdentity,
    head: String,
    main: String,
}

impl MarkedWorktree {
    pub fn capture(wt: &WorktreeInfo, ctx: &WorkflowContext) -> Result<Self> {
        ensure!(
            !wt.is_main && !ctx.is_main_worktree(&wt.path),
            "Main worktree"
        );
        ensure!(!ctx.jj, "Remove jj workspaces individually");
        ensure!(wt.branch != ctx.main_branch, "Protected main branch");
        let identity = cleanup::capture_worktree_identity(&wt.path, &wt.repo_key)?
            .context("Worktree missing")?;
        let head = Cmd::new("git")
            .workdir(&wt.path)
            .args(&["rev-parse", "--verify", "HEAD^{commit}"])
            .run_and_capture_stdout()?;
        let unmerged = Self::is_unmerged(&wt.path, &head, &ctx.main_branch)?;
        let target = Self {
            path: wt.path.clone(),
            handle: wt.handle.clone(),
            branch: wt.branch.clone(),
            unmerged,
            identity,
            head,
            main: ctx.main_branch.clone(),
        };
        target.validate(true)?;
        Ok(target)
    }

    fn is_unmerged(path: &std::path::Path, head: &str, main: &str) -> Result<bool> {
        // A short revision can resolve to a tag instead of the main branch.
        let base = if git::local_branch_exists_in(main, Some(path))? {
            format!("refs/heads/{main}")
        } else {
            format!("refs/remotes/origin/{main}")
        };
        let commits = Cmd::new("git")
            .workdir(path)
            .args(&["rev-list", "-1", head, "--not", &base, "--"])
            .run_and_capture_stdout()
            .context("Cannot verify merge status")?;
        Ok(!commits.is_empty())
    }

    pub(super) fn validate(&self, keep: bool) -> Result<()> {
        let repo = &self.identity.repository;
        ensure!(
            cleanup::capture_worktree_identity(&self.path, &repo.common_dir)?.as_ref()
                == Some(&self.identity),
            "Worktree identity changed"
        );
        ensure!(
            repo.admin_dir.parent() == Some(repo.common_dir.join("worktrees").as_path()),
            "Expected a linked Git worktree"
        );
        ensure!(
            !repo.admin_dir.join("locked").try_exists()?,
            "Locked worktree"
        );
        ensure!(
            !std::env::current_dir()?.starts_with(&self.path),
            "Remove the dashboard's own worktree individually"
        );
        ensure!(
            crate::state::StateStore::new()?
                .list_containers(&self.handle)
                .is_empty(),
            "Remove worktrees with registered containers individually"
        );
        let trees = git::list_worktrees_in(Some(&repo.common_dir))?;
        ensure!(
            !trees
                .iter()
                .any(|(path, _)| path != &self.path && path.starts_with(&self.path)),
            "Contains another worktree"
        );
        // A detached checkout can still own a branch during rebase or bisect.
        for (path, branch) in &trees {
            if branch != "(detached)" {
                continue;
            }
            let admin = git::RepositoryIdentity::discover(path)?.admin_dir;
            for file in [
                "rebase-merge/head-name",
                "rebase-apply/head-name",
                "BISECT_START",
            ] {
                let state = admin.join(file);
                if state.try_exists()? {
                    let name = std::fs::read_to_string(state)?;
                    let name = name.trim();
                    ensure!(
                        name.strip_prefix("refs/heads/").unwrap_or(name) != self.branch,
                        "Branch in use by another worktree"
                    );
                }
            }
        }
        ensure!(
            trees
                .iter()
                .filter(|(p, b)| p.file_name() == self.path.file_name() || *b == self.branch)
                .count()
                == 1
                && trees.contains(&(self.path.clone(), self.branch.clone())),
            "Ambiguous or changed worktree"
        );
        let git = || Cmd::new("git").workdir(&self.path);
        let reference = git()
            .args(&["symbolic-ref", "--quiet", "HEAD"])
            .run_and_capture_stdout()
            .context("Detached or unknown branch")?;
        ensure!(
            reference == format!("refs/heads/{}", self.branch),
            "Branch changed"
        );
        let head = git()
            .args(&["rev-parse", "--verify", "HEAD"])
            .run_and_capture_stdout()?;
        ensure!(head == self.head, "Branch tip changed");
        if !keep {
            ensure!(
                !repo
                    .common_dir
                    .join(format!("refs/heads/{}.lock", self.branch))
                    .try_exists()?,
                "Branch locked"
            );
            ensure!(
                self.unmerged || !Self::is_unmerged(&self.path, &self.head, &self.main)?,
                "Branch is now unmerged"
            );
        }
        let status = git()
            .args(&[
                "--no-optional-locks",
                "status",
                "--porcelain",
                "--untracked-files=normal",
                "--ignore-submodules=none",
            ])
            .run()
            .context("Cannot verify worktree status")?;
        ensure!(status.stderr.is_empty(), "Cannot verify worktree status");
        ensure!(status.stdout.is_empty(), "Uncommitted changes");
        Ok(())
    }

    pub fn remove(&self, keep: bool, ctx: &WorkflowContext) -> Result<RemoveResult> {
        ensure!(
            !ctx.jj
                && self.main == ctx.main_branch
                && self.identity.repository.common_dir == ctx.git_common_dir.canonicalize()?,
            "Repository or main branch changed"
        );
        let target = resolve_removal(&self.handle, ctx)?;
        remove_resolved(target, false, keep, ctx, false, Some(self))
    }

    pub(super) fn delete_branch(&self) -> Result<()> {
        let dir = &self.identity.repository.common_dir;
        ensure!(
            !git::list_worktrees_in(Some(dir))?
                .iter()
                .any(|(_, b)| *b == self.branch),
            "Branch is still checked out"
        );
        // Compare and delete atomically, even for an unmerged tip.
        Cmd::new("git")
            .workdir(dir)
            .args(&[
                "update-ref",
                "--no-deref",
                "-d",
                &format!("refs/heads/{}", self.branch),
                &self.head,
            ])
            .run()
            .context("Branch deletion failed")?;
        let _ = Cmd::new("git")
            .workdir(dir)
            .args(&[
                "config",
                "--local",
                "--remove-section",
                &format!("branch.{}", self.branch),
            ])
            .run();
        Ok(())
    }
}

pub fn fallback_worktree_path(handle: &str, context: &WorkflowContext) -> Result<Option<PathBuf>> {
    let path = context.worktree_base_dir()?.join(handle);
    let Some(admin_dir) = git::linked_worktree_admin_dir(&path) else {
        return Ok(None);
    };
    let expected_parent = context.git_common_dir.join("worktrees");
    Ok((!admin_dir.is_dir() && admin_dir.starts_with(expected_parent)).then_some(path))
}

/// Remove a worktree without merging
pub fn remove(
    handle: &str,
    force: bool,
    keep_branch: bool,
    context: &WorkflowContext,
) -> Result<RemoveResult> {
    let target = resolve_removal(handle, context)?;
    remove_resolved(target, force, keep_branch, context, true, None)
}

/// Remove the exact worktree selected in the dashboard. Directory names
/// can repeat under different parents in the same repository.
pub fn remove_quiet(
    path: &Path,
    force: bool,
    keep_branch: bool,
    context: &WorkflowContext,
) -> Result<RemoveResult> {
    let target = git::list_worktrees_in(Some(&context.execution_dir))?
        .into_iter()
        .find(|(root, _)| root == path)
        .with_context(|| format!("Worktree '{}' is not registered", path.display()))?;
    remove_resolved(target, force, keep_branch, context, false, None)
}

fn resolve_removal(handle: &str, context: &WorkflowContext) -> Result<(PathBuf, String)> {
    // Get worktree path and branch - this also validates that the worktree exists
    // Smart resolution: try handle first, then branch name
    let workdir = Some(context.execution_dir.as_path());
    match git::find_worktree_in(handle, workdir) {
        Ok(worktree) => Ok(worktree),
        Err(e) => {
            if let Some(path) = fallback_worktree_path(handle, context)? {
                Ok((path, String::new()))
            } else {
                Err(anyhow!(
                    "Worktree '{}' not found. Use 'workmux list' to see available worktrees.",
                    handle
                )
                .context(e))
            }
        }
    }
}

fn remove_resolved(
    (worktree_path, branch_name): (PathBuf, String),
    force: bool,
    keep_branch: bool,
    context: &WorkflowContext,
    show_hook_output: bool,
    marked: Option<&MarkedWorktree>,
) -> Result<RemoveResult> {
    info!(path = %worktree_path.display(), force, keep_branch, "remove:start");
    let workdir = Some(context.execution_dir.as_path());

    if let Some(target) = marked {
        ensure!(
            target.path == worktree_path && target.branch == branch_name,
            "Worktree or branch changed"
        );
        target.validate(keep_branch)?;
    }

    // Extract actual handle from worktree path (directory name)
    // User may have provided branch name (with slashes) but window names use handle (with dashes)
    let actual_handle = worktree_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            anyhow!(
                "Could not derive handle from worktree path: {}",
                worktree_path.display()
            )
        })?;

    debug!(handle = actual_handle, branch = branch_name, path = %worktree_path.display(), "remove:worktree resolved");

    // Capture metadata before cleanup removes it.
    let mode = git::get_worktree_mode_opt_in(actual_handle, workdir)
        .unwrap_or(crate::config::MuxMode::Window);
    let attachment = git::get_worktree_attachment_in(actual_handle, workdir);

    // Safety Check: Prevent deleting the main worktree itself, regardless of branch.
    if context.is_main_worktree(&worktree_path) {
        return Err(anyhow!(
            "Cannot remove branch '{}' because it is checked out in the main worktree at '{}'. \
            Switch the main worktree to a different branch first, or create a linked worktree for '{}'.",
            branch_name,
            context.main_worktree_root.display(),
            branch_name
        ));
    }

    if branch_name.is_empty() && !keep_branch {
        return Err(anyhow!(
            "Worktree '{}' has broken Git metadata, so its branch cannot be determined. \
            Use --keep-branch to remove only the worktree directory.",
            actual_handle
        ));
    }

    let bookmark = context
        .jj
        .then(|| git::get_worktree_meta_in(actual_handle, crate::jj::BOOKMARK_META_KEY, workdir))
        .flatten();
    let checked_out_branch = if bookmark.is_some() {
        bookmark.clone()
    } else if branch_name.is_empty() {
        None
    } else {
        git::worktree_branch_in(&worktree_path, &context.execution_dir)?
    };
    // Detached HEAD has no branch to delete, including when a branch named
    // "(detached)" exists elsewhere in the repository.
    let keep_branch = keep_branch || checked_out_branch.is_none();

    // Safety Check: Prevent deleting the main branch by name. A linked worktree
    // on the main branch can still be removed when the branch is kept.
    if !keep_branch && checked_out_branch.as_deref() == Some(context.main_branch.as_str()) {
        return Err(anyhow!(
            "Cannot delete the main branch ('{}'). \
            Use --keep-branch to remove the worktree while keeping the branch.",
            context.main_branch
        ));
    }

    if bookmark.is_some() {
        if !force {
            crate::jj::check_removal(&worktree_path, &branch_name, keep_branch)?;
        }
    } else if marked.is_none()
        && worktree_path.exists()
        && !git::has_missing_admin_dir(&worktree_path)
        && git::has_uncommitted_changes(&worktree_path)?
        && !force
    {
        return Err(anyhow!(
            "Worktree has uncommitted changes. Use --force to delete anyway."
        ));
    }

    // Container registrations are keyed by handle alone. Batch removal refuses
    // registered handles to avoid stopping another repository's containers.
    if marked.is_none() {
        sandbox::stop_containers_for_handle(actual_handle);
    }

    info!(branch = %branch_name, keep_branch, "remove:cleanup start");
    let cleanup_result = cleanup::cleanup_impl(
        context,
        &branch_name,
        actual_handle,
        &worktree_path,
        cleanup::CleanupOptions {
            force,
            keep_branch,
            no_hooks: false,
            show_hook_output,
        },
        false,
        marked,
    )?;

    if attachment.manages_mux() {
        cleanup::navigate_to_target_and_close(
            context.mux.as_ref(),
            &context.prefix,
            &context.main_branch,
            actual_handle,
            &cleanup_result,
            mode,
            context.config.default_session(),
        )?;
    }

    let cleanup_scheduled = cleanup_result.deferred_cleanup.is_some();
    if cleanup_scheduled && show_hook_output {
        if context.jj {
            println!("✓ Scheduled removal of workspace '{}'", actual_handle);
        } else if checked_out_branch.is_none() {
            println!("✓ Scheduled removal of worktree '{}'", actual_handle);
        } else if keep_branch {
            println!(
                "✓ Scheduled removal of worktree '{}' (branch '{}' will be kept)",
                actual_handle, branch_name
            );
        } else {
            println!(
                "✓ Scheduled removal of worktree '{}' and branch '{}'",
                actual_handle, branch_name
            );
        }
        io::stdout().flush()?;
    }

    Ok(RemoveResult {
        branch_removed: checked_out_branch,
        cleanup_scheduled,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::multiplexer::{BackendType, create_backend};
    use crate::test_support;

    #[test]
    fn remove_uses_context_repository_not_process_cwd() {
        const TEST_NAME: &str =
            "workflow::remove::tests::remove_uses_context_repository_not_process_cwd";
        if !test_support::is_isolated_child(TEST_NAME) {
            let temp = tempfile::tempdir().unwrap();
            let repo_a = temp.path().join("repo-a");
            let repo_b = temp.path().join("repo-b");
            let worktree_a = temp.path().join("repo-a__worktrees/shared");
            let worktree_b = temp.path().join("repo-b__worktrees/shared");
            std::fs::create_dir_all(&repo_a).unwrap();
            std::fs::create_dir_all(&repo_b).unwrap();
            std::fs::create_dir_all(worktree_a.parent().unwrap()).unwrap();
            std::fs::create_dir_all(worktree_b.parent().unwrap()).unwrap();
            test_support::init_repo(&repo_a);
            test_support::init_repo(&repo_b);

            for (repo, worktree) in [(&repo_a, &worktree_a), (&repo_b, &worktree_b)] {
                test_support::run_git(
                    repo,
                    &[
                        "worktree",
                        "add",
                        "-b",
                        "shared",
                        worktree.to_str().unwrap(),
                    ],
                );
                git::set_worktree_attachment_in(
                    "shared",
                    git::WorktreeAttachment::Headless,
                    Some(repo),
                )
                .unwrap();
            }

            test_support::run_isolated_test(
                TEST_NAME,
                &repo_a,
                &[
                    ("WM_TEST_TEMP", temp.path()),
                    ("XDG_STATE_HOME", temp.path()),
                ],
            );
            return;
        }

        println!("{}", test_support::ISOLATED_TEST_CANARY);
        let temp = std::env::var_os("WM_TEST_TEMP").map(PathBuf::from).unwrap();
        let repo_a = temp.join("repo-a");
        let repo_b = temp.join("repo-b");
        let ctx = WorkflowContext::new_in(
            &repo_b,
            Config::default(),
            create_backend(BackendType::Tmux),
            None,
        )
        .unwrap();

        remove("shared", true, false, &ctx).unwrap();

        assert!(temp.join("repo-a__worktrees/shared").exists());
        assert!(!temp.join("repo-b__worktrees/shared").exists());
        assert!(git::branch_exists_in("shared", Some(&repo_a)).unwrap());
        assert!(!git::branch_exists_in("shared", Some(&repo_b)).unwrap());
    }
}
