//! Worktree tab: navigation, removal, sweep, project picker, and preview.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::Context as _;

use crate::git;
use crate::multiplexer::Multiplexer;
use crate::workflow;

use super::super::agent;
use super::super::sort::WorktreeSortMode;
use super::App;
use super::types::*;

fn merge_worktree_prs(
    worktrees: &mut [workflow::types::WorktreeInfo],
    statuses: &std::collections::HashMap<
        PathBuf,
        std::collections::HashMap<String, crate::github::PrSummary>,
    >,
) {
    for wt in worktrees {
        if wt.pr_info.is_some() || wt.is_main {
            continue;
        }
        wt.pr_info = statuses
            .get(&wt.repo_key)
            .and_then(|prs| prs.get(&wt.branch))
            .cloned();
    }
}

/// Delete the last word from a string (Emacs Ctrl+w behavior).
fn delete_word_backward(s: &mut String) {
    // Trim trailing whitespace first
    let trimmed_len = s.trim_end().len();
    s.truncate(trimmed_len);
    // Then delete back to the previous word boundary
    if let Some(pos) = s.rfind(|c: char| c == '/' || c == '-' || c.is_whitespace()) {
        s.truncate(pos);
    } else {
        s.clear();
    }
}

fn default_add_worktree_base(repo_path: &Path) -> String {
    crate::config::Config::load_with_location_from(repo_path, None)
        .ok()
        .and_then(|(config, _)| {
            workflow::resolve_configured_base_branch(&config, repo_path)
                .ok()
                .flatten()
        })
        .or_else(|| {
            git::get_current_branch_in(repo_path)
                .ok()
                .map(|branch| branch.trim().to_string())
                .filter(|branch| !branch.is_empty())
        })
        .or_else(|| {
            let main_root = git::get_main_worktree_root_in(Some(repo_path)).ok()?;
            let common_dir = git::get_git_common_dir_in(Some(repo_path)).ok()?;
            crate::jj::detect(&main_root, &common_dir)
                .ok()?
                .then(|| crate::jj::default_base(repo_path).ok())
                .flatten()
        })
        .or_else(|| git::get_default_branch_in(Some(repo_path)).ok())
        .unwrap_or_else(|| "main".to_string())
}

fn list_branches_for_status(app: &mut App, repo_path: &Path) -> Option<Vec<String>> {
    match git::list_local_branches_in(Some(repo_path)) {
        Ok(branches) => Some(branches),
        Err(_) => {
            app.status_message = Some((
                "Failed to list branches".to_string(),
                std::time::Instant::now(),
            ));
            None
        }
    }
}

fn run_add_worktree_job(
    job: AddWorktreeJob,
    repo_path: PathBuf,
    mux: Arc<dyn Multiplexer>,
) -> anyhow::Result<String> {
    match job {
        AddWorktreeJob::CreateBranch { name, base_branch } => {
            let (config, config_location) =
                crate::config::Config::load_with_location_from(&repo_path, None)?;
            crate::remote::reject_remote_placement(&config)?;
            let ctx = workflow::WorkflowContext::new_in(
                &repo_path,
                config.clone(),
                mux,
                config_location,
            )?;
            let handle = crate::naming::derive_handle(&name, None, &config)?;
            let mut options = workflow::types::SetupOptions::new(true, true, true);
            options.focus_window = false;
            options.mode = config.mode();

            let result = workflow::create(
                &ctx,
                workflow::CreateArgs {
                    branch_name: &name,
                    handle: &handle,
                    base_branch: base_branch.as_deref(),
                    remote_branch: None,
                    checkout_ref: None,
                    prompt: None,
                    options,
                    mode_override: None,
                    agent: None,
                    is_explicit_name: false,
                    prompt_file_only: false,
                    fork_source: None,
                    rescue: None,
                },
            )?;
            Ok(result.branch_name)
        }
        AddWorktreeJob::CheckoutPr { pr_number } => {
            let (config, config_location) =
                crate::config::Config::load_with_location_from(&repo_path, None)?;
            crate::remote::reject_remote_placement(&config)?;

            let pr_details = crate::github::get_pr_details_in(Some(&repo_path), pr_number)
                .with_context(|| format!("Failed to fetch PR #{}", pr_number))?;
            crate::workflow::pr::validate_pr_branch_name(
                &pr_details.head_ref_name,
                Some(&repo_path),
            )?;

            let current_repo_owner = git::get_repo_owner_in(Some(&repo_path))
                .context("Failed to determine repository owner")?;
            let is_fork = pr_details.is_fork(&current_repo_owner);
            let fork_owner = &pr_details.head_repository_owner.login;

            let remote_name = if is_fork {
                git::ensure_fork_remote_in(fork_owner, Some(&repo_path))?
            } else {
                "origin".to_string()
            };

            let local_branch = if is_fork {
                format!("{}-{}", fork_owner, pr_details.head_ref_name)
            } else {
                pr_details.head_ref_name.clone()
            };
            let remote_branch = format!("{}/{}", remote_name, pr_details.head_ref_name);
            // Compare the checkout against the PR target branch in the target
            // repository (origin), not the head it was populated from.
            let base_branch = crate::workflow::pr::pr_base_branch(&pr_details.base_ref_name);

            let ctx = workflow::WorkflowContext::new_in(
                &repo_path,
                config.clone(),
                mux,
                config_location,
            )?;
            let handle = crate::naming::derive_handle(&local_branch, None, &config)?;
            let mut options = workflow::types::SetupOptions::new(true, true, true);
            options.focus_window = false;
            options.mode = config.mode();

            let result = workflow::create(
                &ctx,
                workflow::CreateArgs {
                    branch_name: &local_branch,
                    handle: &handle,
                    base_branch: base_branch.as_deref(),
                    remote_branch: Some(&remote_branch),
                    checkout_ref: Some(crate::workflow::pr::CheckoutRef {
                        number: pr_number,
                        forge: crate::workflow::pr::Forge::Github,
                    }),
                    prompt: None,
                    options,
                    mode_override: None,
                    agent: None,
                    is_explicit_name: false,
                    prompt_file_only: false,
                    fork_source: None,
                    rescue: None,
                },
            )?;
            Ok(result.branch_name)
        }
    }
}

fn worktree_context(
    path: &Path,
    mux: Arc<dyn Multiplexer>,
) -> anyhow::Result<workflow::WorkflowContext> {
    let (config, config_location) = crate::config::Config::load_with_location_from(path, None)?;
    workflow::WorkflowContext::new_in(path, config, mux, config_location)
}

fn remove_worktree(
    handle: &str,
    path: &Path,
    keep_branch: bool,
    mux: Arc<dyn Multiplexer>,
) -> anyhow::Result<workflow::types::RemoveResult> {
    let ctx = worktree_context(path, mux)?;
    workflow::remove_quiet(handle, true, keep_branch, &ctx)
}

fn spawn_add_worktree_job(
    job: AddWorktreeJob,
    repo_path: PathBuf,
    mux: Arc<dyn Multiplexer>,
    tx: mpsc::Sender<AppEvent>,
) {
    std::thread::spawn(move || {
        let result = run_add_worktree_job(job, repo_path, mux).map_err(|e| e.to_string());
        let _ = tx.send(AppEvent::AddWorktreeResult(result));
    });
}

impl App {
    /// Reset the worktree fetch timer to trigger an immediate refetch
    pub fn trigger_worktree_refetch(&mut self) {
        self.last_worktree_fetch = std::time::Instant::now() - Duration::from_secs(60);
    }

    /// Switch between Agents and Worktrees tabs
    pub fn switch_tab(&mut self) {
        self.active_tab = match self.active_tab {
            DashboardTab::Agents => DashboardTab::Worktrees,
            DashboardTab::Worktrees => DashboardTab::Agents,
        };
        if self.active_tab == DashboardTab::Worktrees {
            // Trigger immediate fetch on switch
            self.last_worktree_fetch = std::time::Instant::now();
            self.spawn_worktree_fetch();
        }
    }

    /// Spawn background thread to fetch worktree list
    pub(super) fn spawn_worktree_fetch(&self) {
        if self
            .is_worktree_fetching
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }

        let tx = self.event_tx.clone();
        let is_fetching = self.is_worktree_fetching.clone();
        let config = self.config.clone();
        let mux = self.mux.clone();
        let repo_override = self
            .worktree_project_override
            .as_ref()
            .map(|(_, p)| p.clone());

        std::thread::spawn(move || {
            struct ResetFlag(Arc<AtomicBool>);
            impl Drop for ResetFlag {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::SeqCst);
                }
            }
            let _reset = ResetFlag(is_fetching);

            // fetch_pr_status=false: the dashboard fetches PR status separately,
            // and workflow::list's spinner would corrupt the TUI output
            if let Ok(worktrees) =
                workflow::list_in(&config, mux.as_ref(), false, &[], repo_override.as_deref())
            {
                let _ = tx.send(AppEvent::WorktreeList(worktrees));
            }
        });
    }

    /// Cycle to the next worktree sort mode.
    pub fn cycle_worktree_sort_mode(&mut self) {
        self.worktree_sort_mode = self.worktree_sort_mode.next();
        self.worktree_sort_mode.save();
        self.apply_worktree_filters();
    }

    /// Sort worktrees according to the current sort mode.
    fn sort_worktrees(&mut self) {
        match self.worktree_sort_mode {
            WorktreeSortMode::Natural => {} // Keep original order from git
            WorktreeSortMode::Age => {
                self.worktrees
                    .sort_by_key(|worktree| std::cmp::Reverse(worktree.created_at));
            }
        }
    }

    /// Apply filter text to worktree list and restore selection
    pub(super) fn apply_worktree_filters(&mut self) {
        // Reset from baseline
        self.worktrees = self.all_worktrees.clone();

        // Merge PR data from dashboard's own PR fetching into worktrees
        // (workflow::list is called with fetch_pr_status=false to avoid spinner)
        merge_worktree_prs(&mut self.worktrees, &self.pr_statuses);

        self.marked.retain(|target| {
            self.worktrees
                .iter()
                .any(|wt| wt.path == target.path && wt.branch == target.branch && !wt.is_main)
        });

        // Apply name filter
        if !self.worktree_filter_text.is_empty() {
            let filter = self.worktree_filter_text.to_lowercase();
            self.worktrees.retain(|w| {
                let handle = w.handle.to_lowercase();
                handle.contains(&filter) || w.branch.to_lowercase().contains(&filter)
            });
        }

        // Sort after filtering
        self.sort_worktrees();

        // Restore selection by path. When the selected worktree is gone (e.g.
        // removed), keep the cursor at the same row so it lands on a neighbor.
        if let Some(ref path) = self.selected_worktree_path {
            if let Some(idx) = self.worktrees.iter().position(|w| &w.path == path) {
                self.worktree_table_state.select(Some(idx));
            } else if self.worktrees.is_empty() {
                self.selected_worktree_path = None;
                self.worktree_table_state.select(None);
            } else {
                let idx = self
                    .worktree_table_state
                    .selected()
                    .unwrap_or(0)
                    .min(self.worktrees.len() - 1);
                self.worktree_table_state.select(Some(idx));
                self.selected_worktree_path = Some(self.worktrees[idx].path.clone());
            }
        } else if !self.worktrees.is_empty() && self.worktree_table_state.selected().is_none() {
            self.worktree_table_state.select(Some(0));
            self.selected_worktree_path = self.worktrees.first().map(|w| w.path.clone());
        }

        self.update_worktree_preview();
    }

    pub fn select_worktree(&mut self, index: usize) {
        if index >= self.worktrees.len() {
            return;
        }
        self.worktree_table_state.select(Some(index));
        self.selected_worktree_path = self
            .worktrees
            .get(index)
            .map(|worktree| worktree.path.clone());
        self.update_worktree_preview();
    }

    pub fn worktree_next(&mut self) {
        if self.worktrees.is_empty() {
            return;
        }
        let i = self.worktree_table_state.selected().unwrap_or(0);
        let next = if i >= self.worktrees.len() - 1 {
            0
        } else {
            i + 1
        };
        self.select_worktree(next);
    }

    pub fn worktree_previous(&mut self) {
        if self.worktrees.is_empty() {
            return;
        }
        let i = self.worktree_table_state.selected().unwrap_or(0);
        let prev = if i == 0 {
            self.worktrees.len() - 1
        } else {
            i - 1
        };
        self.select_worktree(prev);
    }

    pub fn worktree_jump_to_index(&mut self, index: usize) {
        if index < self.worktrees.len() {
            self.worktree_table_state.select(Some(index));
            self.selected_worktree_path = self.worktrees.get(index).map(|w| w.path.clone());
            self.jump_to_selected_worktree();
        }
    }

    pub fn toggle_worktree_mark(&mut self) {
        let Some(wt) = self
            .worktree_table_state
            .selected()
            .and_then(|i| self.worktrees.get(i))
        else {
            return;
        };
        self.status_message = None;
        if let Some(i) = self.marked.iter().position(|m| m.path == wt.path) {
            self.marked.remove(i);
            return;
        }
        let target = (|| {
            anyhow::ensure!(!wt.is_main, "Main worktree");
            anyhow::ensure!(!self.removals.contains(&wt.path), "Removal in progress");
            let ctx = worktree_context(&wt.path, self.mux.clone())?;
            workflow::MarkedWorktree::capture(wt, &ctx)
        })();
        match target {
            Ok(target) => self.marked.push(target),
            Err(error) => {
                self.status_message = Some((
                    format!("Cannot select {}: {error:#}", wt.handle),
                    std::time::Instant::now(),
                ))
            }
        }
    }

    /// Confirm marked worktrees only on the Worktrees tab. Without marks,
    /// use the current row or the selected agent's worktree.
    pub fn remove_selected_worktree(&mut self) {
        if self.active_tab == DashboardTab::Worktrees && !self.marked.is_empty() {
            self.pending_remove = Some(RemovePlan::Batch {
                targets: self.marked.clone(),
                keep: false,
                scroll: 0,
            });
            return;
        }
        let worktree = match self.active_tab {
            DashboardTab::Worktrees => {
                let Some(selected) = self.worktree_table_state.selected() else {
                    return;
                };
                self.worktrees.get(selected).cloned()
            }
            DashboardTab::Agents => {
                let Some(selected) = self.table_state.selected() else {
                    return;
                };
                let Some(agent) = self.agents.get(selected) else {
                    return;
                };
                let agent_path = &agent.path;
                self.worktrees
                    .iter()
                    .find(|w| w.path == *agent_path)
                    .cloned()
            }
        };

        let Some(worktree) = worktree else {
            return;
        };

        // Block removal of main worktree
        if worktree.is_main || self.removals.contains(&worktree.path) {
            return;
        }

        let is_dirty = git::has_uncommitted_changes(&worktree.path).unwrap_or(true);

        self.pending_remove = Some(RemovePlan::Single(SingleRemove {
            handle: worktree.handle.clone(),
            path: worktree.path.clone(),
            is_dirty,
            is_unmerged: worktree.has_unmerged,
            keep_branch: false,
            force_armed: false,
        }));
    }

    /// Toggle keep-branch in the pending remove plan.
    pub fn toggle_remove_keep_branch(&mut self) {
        match &mut self.pending_remove {
            Some(RemovePlan::Single(plan)) => plan.keep_branch = !plan.keep_branch,
            Some(RemovePlan::Batch { keep, .. }) => *keep = !*keep,
            None => {}
        }
    }

    /// Arm force mode for dirty worktree removal.
    pub fn arm_remove_force(&mut self) {
        if let Some(RemovePlan::Single(plan)) = &mut self.pending_remove
            && plan.is_dirty
        {
            plan.force_armed = true;
        }
    }

    /// Execute the pending remove confirmation.
    pub fn confirm_remove(&mut self) {
        let plan = match self.pending_remove.take() {
            None => return,
            Some(RemovePlan::Single(plan)) => plan,
            Some(RemovePlan::Batch { targets, keep, .. }) => {
                return self.remove_marked(targets, keep);
            }
        };

        // Dirty worktrees require force to be armed
        if plan.is_dirty && !plan.force_armed {
            self.pending_remove = Some(RemovePlan::Single(plan));
            return;
        }

        if !self.removals.start(plan.path.clone()) {
            return;
        }
        self.marked.retain(|target| target.path != plan.path);
        let mux = self.mux.clone();
        let tx = self.event_tx.clone();
        std::thread::spawn(move || {
            let result = remove_worktree(&plan.handle, &plan.path, plan.keep_branch, mux)
                .map_err(|error| format!("{error:#}"));
            let _ = tx.send(AppEvent::RemoveWorktreeResult(plan.path, result));
        });
    }

    fn remove_marked(&mut self, targets: Vec<workflow::MarkedWorktree>, keep: bool) {
        if targets
            .iter()
            .any(|target| self.removals.contains(&target.path))
        {
            self.status_message = Some((
                "Removal already in progress".into(),
                std::time::Instant::now(),
            ));
            return;
        }
        let total = targets.len();
        self.sweep_progress = Some(SweepProgress {
            total,
            current: 1,
            handle: targets[0].handle.clone(),
        });
        let mux = self.mux.clone();
        let tx = self.event_tx.clone();
        std::thread::spawn(move || {
            let mut removed = Vec::new();
            for (i, target) in targets.iter().enumerate() {
                let _ = tx.send(AppEvent::SweepProgressUpdate(
                    i + 1,
                    total,
                    target.handle.clone(),
                ));
                let result = worktree_context(&target.path, mux.clone())
                    .and_then(|ctx| target.remove(keep, &ctx));
                if let Err(error) = result {
                    let _ = tx.send(AppEvent::BatchComplete(
                        removed,
                        Some(format!("{}: {error:#}", target.handle)),
                    ));
                    return;
                }
                removed.push(target.path.clone());
            }
            let _ = tx.send(AppEvent::BatchComplete(removed, None));
        });
    }

    pub(super) fn handle_remove_worktree_result(
        &mut self,
        path: PathBuf,
        result: Result<workflow::types::RemoveResult, String>,
    ) {
        let handle = path.file_name().unwrap_or_default().to_string_lossy();
        let removed = result
            .as_ref()
            .is_ok_and(|result| !result.cleanup_scheduled);
        self.removals.finish(&path, removed);
        match result {
            Ok(result) if result.cleanup_scheduled => {
                self.status_message = Some((
                    format!("Removal scheduled for '{handle}'"),
                    std::time::Instant::now(),
                ));
            }
            Ok(_) => {
                self.all_worktrees.retain(|wt| wt.path != path);
                self.apply_worktree_filters();
            }
            Err(error) => {
                self.status_message = Some((
                    format!("Failed to remove '{handle}': {error}"),
                    std::time::Instant::now(),
                ));
            }
        }
        self.trigger_worktree_refetch();
    }

    /// Close the mux window/session for the selected worktree without removing it.
    pub fn close_selected_worktree_window(&mut self) {
        let Some(selected) = self.worktree_table_state.selected() else {
            return;
        };
        let Some(worktree) = self.worktrees.get(selected) else {
            return;
        };

        if worktree.is_main || !worktree.has_mux_window || self.removals.contains(&worktree.path) {
            return;
        }

        let prefix = self.config.window_prefix();
        if worktree.mode == crate::config::MuxMode::Window {
            let target_name = crate::git::get_worktree_target_window(&worktree.handle)
                .unwrap_or_else(|| worktree.handle.clone());
            let full_name = crate::multiplexer::util::prefixed(prefix, &target_name);
            let parent_session = crate::git::get_worktree_window_session(&worktree.handle);
            let window_token = self
                .mux
                .supports_window_ownership()
                .then(|| crate::git::get_worktree_window_token(&worktree.handle))
                .flatten();
            let target = if let Some(token) = window_token {
                self.mux
                    .resolve_owned_window_targets(
                        &token,
                        &full_name,
                        parent_session.as_deref(),
                        &worktree.path,
                    )
                    .ok()
                    .and_then(|targets| {
                        targets
                            .iter()
                            .find(|owned| owned.is_primary)
                            .map(|owned| owned.target.clone())
                    })
            } else {
                Some(crate::multiplexer::WindowTarget::new(
                    full_name,
                    parent_session,
                ))
            };
            if let Some(target) = target {
                let _ = self.mux.kill_window_target(&target);
            }
        } else {
            let target_name = crate::git::get_worktree_target_session(&worktree.handle)
                .unwrap_or_else(|| worktree.handle.clone());
            let full_name = crate::multiplexer::util::prefixed(prefix, &target_name);
            let _ = crate::multiplexer::handle::MuxHandle::kill_full(
                self.mux.as_ref(),
                worktree.mode,
                &full_name,
            );
        }
        self.trigger_worktree_refetch();
    }

    /// Build the sweep candidate list and open the sweep modal.
    /// If worktree data hasn't been loaded yet, triggers a background fetch
    /// and opens an empty sweep modal (data will arrive on next refresh).
    pub fn start_sweep(&mut self) {
        // Ensure worktree data is loaded (may not be if called from agents view)
        if self.worktrees.is_empty() {
            self.spawn_worktree_fetch();
        }

        let gone = git::get_gone_branches().unwrap_or_default();

        let mut candidates: Vec<SweepCandidate> = Vec::new();

        for wt in &self.worktrees {
            if wt.is_main || self.removals.contains(&wt.path) {
                continue;
            }

            let status = self.git_statuses.get(&wt.path);
            let is_dirty = status.is_some_and(|s| s.is_dirty);
            let has_upstream = status.is_some_and(|s| s.has_upstream);

            // Determine reason: PR merged > PR closed > upstream gone > merged locally
            let reason = if let Some(ref pr) = wt.pr_info {
                match pr.state.as_str() {
                    "MERGED" => Some(SweepReason::PrMerged),
                    "CLOSED" => Some(SweepReason::PrClosed),
                    _ => {
                        if gone.contains(&wt.branch) {
                            Some(SweepReason::UpstreamGone)
                        } else {
                            None
                        }
                    }
                }
            } else if gone.contains(&wt.branch) {
                Some(SweepReason::UpstreamGone)
            } else if !has_upstream && !wt.has_unmerged {
                Some(SweepReason::MergedLocally)
            } else {
                None
            };

            let Some(reason) = reason else { continue };

            candidates.push(SweepCandidate {
                handle: wt.handle.clone(),
                path: wt.path.clone(),
                reason,
                is_dirty,
                selected: !is_dirty, // Pre-select non-dirty candidates
            });
        }

        self.pending_sweep = Some(SweepState {
            candidates,
            cursor: 0,
        });
    }

    /// Toggle selection of the current sweep candidate.
    pub fn sweep_toggle(&mut self) {
        if let Some(ref mut sweep) = self.pending_sweep
            && let Some(candidate) = sweep.candidates.get_mut(sweep.cursor)
            && !candidate.is_dirty
        {
            candidate.selected = !candidate.selected;
        }
    }

    /// Move cursor up in sweep modal.
    pub fn sweep_up(&mut self) {
        if let Some(ref mut sweep) = self.pending_sweep {
            sweep.cursor = sweep.cursor.saturating_sub(1);
        }
    }

    /// Move cursor down in sweep modal.
    pub fn sweep_down(&mut self) {
        if let Some(ref mut sweep) = self.pending_sweep
            && sweep.cursor + 1 < sweep.candidates.len()
        {
            sweep.cursor += 1;
        }
    }

    /// Execute sweep: remove all selected candidates in a background thread.
    pub fn confirm_sweep(&mut self) {
        let Some(sweep) = self.pending_sweep.take() else {
            return;
        };

        let paths_to_remove: Vec<(String, PathBuf)> = sweep
            .candidates
            .into_iter()
            .filter(|c| c.selected)
            .map(|c| (c.handle, c.path))
            .collect();

        if paths_to_remove.is_empty() {
            return;
        }

        let total = paths_to_remove.len();
        let mux = self.mux.clone();
        let tx = self.event_tx.clone();

        self.sweep_progress = Some(SweepProgress {
            total,
            current: 1,
            handle: paths_to_remove[0].0.clone(),
        });

        std::thread::spawn(move || {
            let mut outcome = SweepOutcome {
                completed: 0,
                scheduled: 0,
            };
            let mut failures = 0;
            for (i, (handle, path)) in paths_to_remove.iter().enumerate() {
                let _ = tx.send(AppEvent::SweepProgressUpdate(i + 1, total, handle.clone()));

                match remove_worktree(handle, path, false, mux.clone()) {
                    Ok(result) if result.cleanup_scheduled => outcome.scheduled += 1,
                    Ok(_) => outcome.completed += 1,
                    Err(_) => failures += 1,
                }
            }

            if failures > 0 {
                let _ = tx.send(AppEvent::SweepComplete(Err(format!(
                    "Completed {}, scheduled {}, failed {} of {} worktrees",
                    outcome.completed, outcome.scheduled, failures, total
                ))));
            } else {
                let _ = tx.send(AppEvent::SweepComplete(Ok(outcome)));
            }
        });
    }

    // ── Project picker methods ─────────────────────────────────────

    /// Discover projects from cached repo roots and open the picker modal.
    pub fn show_project_picker(&mut self) {
        // Deduplicate by project name, keeping one representative path per project
        let mut by_name: std::collections::BTreeMap<String, PathBuf> =
            std::collections::BTreeMap::new();

        for root in self.repo_roots.values() {
            let name = agent::extract_project_name(root);
            by_name.entry(name).or_insert_with(|| root.clone());
        }

        let projects: Vec<ProjectEntry> = by_name
            .into_iter()
            .map(|(name, path)| ProjectEntry { name, path })
            .collect();

        let current_name = self
            .worktree_project_override
            .as_ref()
            .map(|(name, _)| name.clone())
            .or_else(|| {
                self.current_worktree
                    .as_deref()
                    .map(agent::extract_project_name)
            });

        let initial_cursor = current_name
            .as_ref()
            .and_then(|name| projects.iter().position(|p| &p.name == name))
            .unwrap_or(0);

        self.pending_project_picker = Some(ProjectPicker {
            projects,
            cursor: initial_cursor,
            filter: String::new(),
            current_name,
        });
    }

    /// Move cursor down in project picker.
    pub fn project_picker_down(&mut self) {
        if let Some(ref mut picker) = self.pending_project_picker {
            let filtered = picker.filtered();
            if !filtered.is_empty() && picker.cursor + 1 < filtered.len() {
                picker.cursor += 1;
            }
        }
    }

    /// Move cursor up in project picker.
    pub fn project_picker_up(&mut self) {
        if let Some(ref mut picker) = self.pending_project_picker {
            picker.cursor = picker.cursor.saturating_sub(1);
        }
    }

    /// Append a character to the project picker filter.
    pub fn project_picker_filter_append(&mut self, c: char) {
        if let Some(ref mut picker) = self.pending_project_picker {
            picker.filter.push(c);
            picker.cursor = 0;
        }
    }

    /// Delete the last character from the project picker filter.
    pub fn project_picker_filter_delete(&mut self) {
        if let Some(ref mut picker) = self.pending_project_picker {
            picker.filter.pop();
            picker.cursor = 0;
        }
    }

    /// Confirm project picker selection: set override and trigger refetch.
    pub fn confirm_project_picker(&mut self) {
        let Some(picker) = self.pending_project_picker.take() else {
            return;
        };
        let filtered = picker.filtered();
        let Some(&idx) = filtered.get(picker.cursor) else {
            return;
        };
        let selected = &picker.projects[idx];

        self.marked.clear();
        self.worktree_project_override = Some((selected.name.clone(), selected.path.clone()));
        self.worktrees.clear();
        self.all_worktrees.clear();
        self.last_worktree_fetch = std::time::Instant::now();
        self.spawn_worktree_fetch();

        // Switch to worktrees tab to show the result
        if self.active_tab != DashboardTab::Worktrees {
            self.active_tab = DashboardTab::Worktrees;
        }
    }

    // ── Base branch picker methods ──────────────────────────────────

    /// Open the base branch picker for the selected worktree (works from both tabs).
    pub fn show_base_branch_picker(&mut self) {
        // Resolve repo path, branch, and current base from whichever tab is active
        let (repo_path, worktree_branch, current_base) = match self.active_tab {
            DashboardTab::Worktrees => {
                let Some(selected) = self.worktree_table_state.selected() else {
                    return;
                };
                let Some(worktree) = self.worktrees.get(selected) else {
                    return;
                };
                if worktree.is_main || worktree.branch == "(detached)" {
                    return;
                }
                (
                    worktree.path.clone(),
                    worktree.branch.clone(),
                    worktree.base_branch.clone(),
                )
            }
            DashboardTab::Agents => {
                let Some(selected) = self.table_state.selected() else {
                    return;
                };
                let Some(agent) = self.agents.get(selected) else {
                    return;
                };
                let path = agent.path.clone();
                let branch = match git::get_current_branch_in(&path) {
                    Ok(b) if !b.is_empty() && b != "(detached)" => b,
                    _ => return,
                };
                let base = git::get_branch_base_in(&branch, Some(&path)).ok();
                (path, branch, base)
            }
        };

        // List local branches, excluding the worktree's own branch
        let Some(branches) = list_branches_for_status(self, &repo_path) else {
            return;
        };
        let mut branches: Vec<_> = branches
            .into_iter()
            .filter(|b| *b != worktree_branch)
            .collect();

        // Pin current base to the top if it exists in the list
        if let Some(ref base) = current_base
            && let Some(pos) = branches.iter().position(|b| b == base)
        {
            let pinned = branches.remove(pos);
            branches.insert(0, pinned);
        }

        let initial_cursor = 0;

        self.pending_base_picker = Some(BaseBranchPicker {
            branches,
            cursor: initial_cursor,
            filter: String::new(),
            current_base,
            worktree_branch,
            repo_path,
        });
    }

    /// Move cursor down in base branch picker.
    pub fn base_picker_down(&mut self) {
        if let Some(ref mut picker) = self.pending_base_picker {
            let filtered = picker.filtered();
            if !filtered.is_empty() && picker.cursor + 1 < filtered.len() {
                picker.cursor += 1;
            }
        }
    }

    /// Move cursor up in base branch picker.
    pub fn base_picker_up(&mut self) {
        if let Some(ref mut picker) = self.pending_base_picker {
            picker.cursor = picker.cursor.saturating_sub(1);
        }
    }

    /// Append a character to the base branch picker filter.
    pub fn base_picker_filter_append(&mut self, c: char) {
        if let Some(ref mut picker) = self.pending_base_picker {
            picker.filter.push(c);
            picker.cursor = 0;
        }
    }

    /// Delete the last character from the base branch picker filter.
    pub fn base_picker_filter_delete(&mut self) {
        if let Some(ref mut picker) = self.pending_base_picker {
            picker.filter.pop();
            picker.cursor = 0;
        }
    }

    /// Confirm base branch picker selection: set the base and trigger refetch.
    pub fn confirm_base_picker(&mut self) {
        let Some(picker) = self.pending_base_picker.take() else {
            return;
        };
        let filtered = picker.filtered();
        let Some(&idx) = filtered.get(picker.cursor) else {
            return;
        };
        let new_base = &picker.branches[idx];

        if let Err(e) =
            git::set_branch_base_in(&picker.worktree_branch, new_base, Some(&picker.repo_path))
        {
            self.status_message = Some((
                format!("Failed to set base: {}", e),
                std::time::Instant::now(),
            ));
            return;
        }

        // Update in-memory state immediately so the UI reflects the change
        let new_base_owned = new_base.to_string();
        for wt in self
            .all_worktrees
            .iter_mut()
            .chain(self.worktrees.iter_mut())
        {
            if wt.branch == picker.worktree_branch {
                wt.base_branch = Some(new_base_owned.clone());
            }
        }
        // Also update the cached GitStatus so the Git column and detail panel refresh
        if let Some(status) = self.git_statuses.get_mut(&picker.repo_path) {
            status.base_branch = new_base_owned.clone();
        }

        self.status_message = Some((
            format!(
                "Base for '{}' set to '{}'",
                picker.worktree_branch, new_base
            ),
            std::time::Instant::now(),
        ));

        self.trigger_worktree_refetch();
    }

    /// Open a multiplexer window or session for the selected worktree.
    pub fn open_selected_worktree(&mut self) {
        let Some(selected) = self.worktree_table_state.selected() else {
            return;
        };
        let Some(worktree) = self.worktrees.get(selected) else {
            return;
        };

        if self.removals.contains(&worktree.path) {
            return;
        }

        let result = (|| -> anyhow::Result<_> {
            let ctx = worktree_context(&worktree.path, self.mux.clone())?;
            let mut options = workflow::types::SetupOptions::new(false, false, true);
            options.mode = ctx.config.mode();
            workflow::open(&worktree.handle, &ctx, options, false, None, None, None)
        })();

        match result {
            Ok(_) => {
                self.trigger_worktree_refetch();
                if self.should_close_after_jump() {
                    self.should_jump = true;
                }
            }
            Err(e) => {
                self.status_message = Some((
                    format!("Failed to open worktree: {e:#}"),
                    std::time::Instant::now(),
                ));
            }
        }
    }

    /// Jump to the selected worktree's agent or mux window.
    /// Tries the agent pane first, then falls back to workflow::open
    /// which switches to an existing window/session or creates one.
    pub fn jump_to_selected_worktree(&mut self) {
        let Some(selected) = self.worktree_table_state.selected() else {
            return;
        };
        let Some(worktree) = self.worktrees.get(selected) else {
            return;
        };

        if self.removals.contains(&worktree.path) {
            return;
        }

        // Try agent pane first for direct pane targeting
        if let Some(agent) = self.all_agents.iter().find(|a| a.path == worktree.path) {
            let target = agent.pane_id.clone();
            self.switch_to_pane_and_track(&target);
            return;
        }

        // Fall back to workflow::open (switches to existing or creates new)
        self.open_selected_worktree();
    }

    // ── Add worktree methods ───────────────────────────────────────

    /// Get the repo path for the current worktree view context.
    fn worktree_repo_path(&self) -> Option<PathBuf> {
        self.worktree_project_override
            .as_ref()
            .map(|(_, p)| p.clone())
            .or_else(|| self.current_worktree.clone())
            .or_else(|| self.worktrees.first().map(|w| w.path.clone()))
    }

    /// Open the add-worktree modal with unified picker (branches pre-fetched).
    pub fn show_add_worktree(&mut self) {
        let Some(repo_path) = self.worktree_repo_path() else {
            self.status_message = Some((
                "No project context available".to_string(),
                std::time::Instant::now(),
            ));
            return;
        };

        let Some(branches) = list_branches_for_status(self, &repo_path) else {
            return;
        };

        let default_branch = default_add_worktree_base(&repo_path);

        // Collect branches that already have worktrees
        let occupied_branches: std::collections::HashSet<String> =
            self.worktrees.iter().map(|w| w.branch.clone()).collect();

        self.pending_add_worktree = Some(AddWorktreeState {
            branches,
            occupied_branches,
            cursor: 0,
            filter: String::new(),
            tab_prefix: None,
            base_branch: default_branch,
            editing_base: false,
            base_filter: String::new(),
            base_tab_prefix: None,
            repo_path,
            mode: AddWorktreeMode::Branch,
            pr_list: None,
            pr_request_counter: 0,
        });
    }

    /// Append a character to the add-worktree filter/name input.
    pub fn add_worktree_append(&mut self, c: char) {
        if let Some(ref mut state) = self.pending_add_worktree {
            state.filter.push(c);
            state.tab_prefix = None;
            state.cursor = 0;
        }
    }

    /// Delete the last character from the add-worktree filter/name input.
    pub fn add_worktree_delete(&mut self) {
        if let Some(ref mut state) = self.pending_add_worktree {
            state.filter.pop();
            state.tab_prefix = None;
            state.cursor = 0;
        }
    }

    /// Delete the last word from the add-worktree filter (Ctrl+w).
    pub fn add_worktree_delete_word(&mut self) {
        if let Some(ref mut state) = self.pending_add_worktree {
            delete_word_backward(&mut state.filter);
            state.tab_prefix = None;
            state.cursor = 0;
        }
    }

    /// Clear the add-worktree filter (Ctrl+u).
    pub fn add_worktree_clear(&mut self) {
        if let Some(ref mut state) = self.pending_add_worktree {
            state.filter.clear();
            state.tab_prefix = None;
            state.cursor = 0;
        }
    }

    /// Move cursor down in the add-worktree picker.
    pub fn add_worktree_down(&mut self) {
        if let Some(ref mut state) = self.pending_add_worktree {
            let max_idx = match state.mode {
                AddWorktreeMode::Branch => {
                    let has_create_row = !state.filter.trim().is_empty();
                    if has_create_row {
                        state.selectable_count()
                    } else {
                        state.selectable_count().saturating_sub(1)
                    }
                }
                AddWorktreeMode::Pr => state.filtered_prs().len().saturating_sub(1),
            };
            if state.cursor < max_idx {
                state.cursor += 1;
            }
        }
    }

    /// Move cursor up in the add-worktree picker.
    pub fn add_worktree_up(&mut self) {
        if let Some(ref mut state) = self.pending_add_worktree {
            state.cursor = state.cursor.saturating_sub(1);
        }
    }

    /// Tab-complete: cycle through matching branch names.
    /// First press saves the typed prefix and fills the first match.
    /// Subsequent presses cycle to the next match, wrapping around.
    pub fn add_worktree_tab_complete(&mut self) {
        let Some(ref mut state) = self.pending_add_worktree else {
            return;
        };
        if state.mode == AddWorktreeMode::Pr {
            return;
        }

        if let Some(completion) = cycle_branch_completion(
            &state.branches,
            &mut state.tab_prefix,
            &mut state.filter,
            Some(&state.occupied_branches),
        ) {
            state.filter = completion.branch;
            if let Some(cursor) = completion.picker_cursor {
                state.cursor = cursor;
            }
        }
    }

    /// Toggle between Branch and PR modes (Ctrl+p).
    pub fn add_worktree_toggle_pr_mode(&mut self) {
        let Some(ref mut state) = self.pending_add_worktree else {
            return;
        };

        match state.mode {
            AddWorktreeMode::Branch => {
                state.mode = AddWorktreeMode::Pr;
                state.cursor = 0;
                state.editing_base = false;
                // Start async fetch if not already loaded
                if state.pr_list.is_none() {
                    state.pr_request_counter += 1;
                    let request_id = state.pr_request_counter;
                    state.pr_list = Some(PrListState::Loading);
                    let tx = self.event_tx.clone();
                    let repo_path = state.repo_path.clone();
                    std::thread::spawn(move || {
                        let result = crate::github::list_open_prs(&repo_path);
                        match result {
                            Ok(prs) => {
                                let _ = tx.send(AppEvent::AddWorktreePrList(request_id, Ok(prs)));
                            }
                            Err(e) => {
                                let _ = tx.send(AppEvent::AddWorktreePrList(
                                    request_id,
                                    Err(e.to_string()),
                                ));
                            }
                        }
                    });
                }
            }
            AddWorktreeMode::Pr => {
                state.mode = AddWorktreeMode::Branch;
                state.cursor = 0;
            }
        }
    }

    /// Toggle base branch editing mode (Ctrl+b).
    pub fn add_worktree_toggle_base(&mut self) {
        if let Some(ref mut state) = self.pending_add_worktree {
            // No base editing in PR mode
            if state.mode == AddWorktreeMode::Pr {
                return;
            }
            if state.editing_base {
                // Accept current base_filter as the base branch if non-empty
                let text = state.base_filter.trim().to_string();
                if !text.is_empty() {
                    state.base_branch = text;
                }
                state.editing_base = false;
                state.base_filter.clear();
                state.base_tab_prefix = None;
            } else {
                state.editing_base = true;
                state.base_filter = state.base_branch.clone();
                state.base_tab_prefix = None;
            }
        }
    }

    /// Tab-complete for the base branch field.
    pub fn add_worktree_base_tab_complete(&mut self) {
        let Some(ref mut state) = self.pending_add_worktree else {
            return;
        };

        if let Some(completion) = cycle_branch_completion(
            &state.branches,
            &mut state.base_tab_prefix,
            &mut state.base_filter,
            None,
        ) {
            state.base_filter = completion.branch;
        }
    }

    /// Append a character to the base branch filter.
    pub fn add_worktree_base_append(&mut self, c: char) {
        if let Some(ref mut state) = self.pending_add_worktree {
            state.base_filter.push(c);
            state.base_tab_prefix = None;
        }
    }

    /// Delete last character from the base branch filter.
    pub fn add_worktree_base_delete(&mut self) {
        if let Some(ref mut state) = self.pending_add_worktree {
            state.base_filter.pop();
            state.base_tab_prefix = None;
        }
    }

    /// Delete last word from the base branch filter (Ctrl+w).
    pub fn add_worktree_base_delete_word(&mut self) {
        if let Some(ref mut state) = self.pending_add_worktree {
            delete_word_backward(&mut state.base_filter);
            state.base_tab_prefix = None;
        }
    }

    /// Clear the base branch filter (Ctrl+u).
    pub fn add_worktree_base_clear(&mut self) {
        if let Some(ref mut state) = self.pending_add_worktree {
            state.base_filter.clear();
            state.base_tab_prefix = None;
        }
    }

    /// Handle Enter - create the worktree or checkout a PR.
    pub fn add_worktree_confirm_selection(&mut self) {
        let Some(ref mut state) = self.pending_add_worktree else {
            return;
        };

        // If editing base, confirm the base field first
        if state.editing_base {
            self.add_worktree_toggle_base();
            return;
        }

        match state.mode {
            AddWorktreeMode::Branch => {
                if state.cursor == 0 {
                    // Check for PR number detection (e.g. "#123" or "123")
                    if let Some(pr_number) = state.detected_pr_number() {
                        let repo_path = state.repo_path.clone();
                        self.pending_add_worktree = None;
                        self.do_checkout_pr(pr_number, repo_path);
                        return;
                    }

                    // "Create new branch" selected
                    let name = state.filter.trim().to_string();
                    if name.is_empty() {
                        return;
                    }
                    let base = state.base_branch.clone();
                    let repo_path = state.repo_path.clone();
                    self.pending_add_worktree = None;
                    self.do_create_worktree(name, Some(base), repo_path);
                } else {
                    // Existing branch selected
                    let filtered = state.filtered();
                    let Some(&idx) = filtered.get(state.cursor - 1) else {
                        return;
                    };
                    let branch = state.branches[idx].clone();
                    let repo_path = state.repo_path.clone();
                    self.pending_add_worktree = None;
                    self.do_create_worktree(branch, None, repo_path);
                }
            }
            AddWorktreeMode::Pr => {
                let filtered = state.filtered_prs();
                let Some(&idx) = filtered.get(state.cursor) else {
                    return;
                };
                let prs = match &state.pr_list {
                    Some(PrListState::Loaded { prs, .. }) => prs,
                    _ => return,
                };
                let pr_number = prs[idx].number;
                let repo_path = state.repo_path.clone();
                self.pending_add_worktree = None;
                self.do_checkout_pr(pr_number, repo_path);
            }
        }
    }

    /// Checkout a PR in a background thread (quiet, no stdout/spinner).
    fn do_checkout_pr(&mut self, pr_number: u32, repo_path: PathBuf) {
        spawn_add_worktree_job(
            AddWorktreeJob::CheckoutPr { pr_number },
            repo_path,
            self.mux.clone(),
            self.event_tx.clone(),
        );

        self.status_message = Some((
            format!("Checking out PR #{}...", pr_number),
            std::time::Instant::now(),
        ));
    }

    /// Execute worktree creation in a background thread.
    fn do_create_worktree(
        &mut self,
        name: String,
        base_branch: Option<String>,
        repo_path: PathBuf,
    ) {
        let status_name = name.clone();
        spawn_add_worktree_job(
            AddWorktreeJob::CreateBranch { name, base_branch },
            repo_path,
            self.mux.clone(),
            self.event_tx.clone(),
        );

        self.status_message = Some((
            format!("Creating worktree '{}'...", status_name),
            std::time::Instant::now(),
        ));
    }

    /// Handle the result of a background add-worktree operation.
    pub fn handle_add_worktree_result(&mut self, result: Result<String, String>) {
        match result {
            Ok(branch) => {
                self.status_message = Some((
                    format!("Created worktree '{}'", branch),
                    std::time::Instant::now(),
                ));
                self.trigger_worktree_refetch();
            }
            Err(e) => {
                self.status_message = Some((
                    format!("Failed to create worktree: {}", e),
                    std::time::Instant::now(),
                ));
            }
        }
    }

    /// Update the preview for the selected worktree (git log)
    fn update_worktree_preview(&mut self) {
        let current_path = self
            .worktree_table_state
            .selected()
            .and_then(|idx| self.worktrees.get(idx))
            .map(|w| w.path.clone());

        if current_path != self.worktree_preview_path {
            self.worktree_preview_path = current_path.clone();
            self.worktree_preview = None;

            if let Some(path) = current_path {
                let tx = self.event_tx.clone();
                std::thread::spawn(move || {
                    let output = crate::git::unattended_git(Some(&path)).and_then(|mut command| {
                        command
                            .args(["log", "--format=%h\t%ar\t%s", "-n", "20"])
                            .output()
                            .map_err(anyhow::Error::from)
                    });
                    if let Ok(out) = output {
                        let log = String::from_utf8_lossy(&out.stdout).to_string();
                        let _ = tx.send(AppEvent::WorktreeLog(path, log));
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MuxMode;
    use crate::github::{ClosingIssue, PrSummary};
    use crate::workflow::types::WorktreeInfo;
    use std::collections::HashMap;

    fn worktree(repo: &str, name: &str, is_main: bool) -> WorktreeInfo {
        WorktreeInfo {
            repo_key: format!("{repo}/.git").into(),
            handle: name.into(),
            branch: name.into(),
            path: format!("{repo}/worktrees/{name}").into(),
            is_main,
            mode: MuxMode::Window,
            has_mux_window: false,
            has_unmerged: false,
            pr_info: None,
            agent_status: None,
            created_at: None,
            base_branch: None,
        }
    }

    #[test]
    fn worktree_context_uses_selected_repository_and_config() {
        let repo = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "--initial-branch=main"])
            .arg(repo.path())
            .output()
            .unwrap();
        assert!(status.status.success());
        std::fs::write(
            repo.path().join(".workmux.yaml"),
            "main_branch: main\nwindow_prefix: selected-\n",
        )
        .unwrap();
        let mux = crate::multiplexer::create_backend(crate::multiplexer::BackendType::Tmux);
        let ctx = worktree_context(repo.path(), mux).unwrap();
        assert_eq!(ctx.execution_dir, repo.path().canonicalize().unwrap());
        assert_eq!(ctx.main_worktree_root, ctx.execution_dir);
        assert_eq!(ctx.prefix, "selected-");
        assert_eq!(ctx.config_source_dir, ctx.execution_dir);
    }

    fn pr(number: u32) -> PrSummary {
        PrSummary {
            number,
            title: format!("PR {number}"),
            state: "OPEN".into(),
            is_draft: false,
            checks: None,
            check_meta: None,
            url: None,
            closing_issues: vec![ClosingIssue {
                number: 201,
                repository: "test/project".into(),
            }],
        }
    }

    #[test]
    fn bare_worktree_prs_survive_first_checkout_removal() {
        let first = worktree("/project", "branch-1", false);
        let second = worktree("/project", "branch-2", false);
        let statuses = HashMap::from([(
            first.repo_key.clone(),
            HashMap::from([
                (first.branch.clone(), pr(101)),
                (second.branch.clone(), pr(102)),
            ]),
        )]);
        let mut rows = vec![first, second.clone()];
        merge_worktree_prs(&mut rows, &statuses);
        assert_eq!(rows[0].pr_info, Some(pr(101)));
        assert_eq!(rows[1].pr_info, Some(pr(102)));
        let mut refreshed = vec![second];
        merge_worktree_prs(&mut refreshed, &statuses);
        assert_eq!(refreshed[0].pr_info, Some(pr(102)));
    }

    #[test]
    fn matching_project_and_branch_names_do_not_mix_prs() {
        let mut rows = vec![
            worktree("/a/project", "feature", false),
            worktree("/b/project", "feature", false),
        ];
        let statuses = HashMap::from([
            (
                rows[0].repo_key.clone(),
                HashMap::from([("feature".into(), pr(101))]),
            ),
            (
                rows[1].repo_key.clone(),
                HashMap::from([("feature".into(), pr(102))]),
            ),
        ]);
        merge_worktree_prs(&mut rows, &statuses);
        assert_eq!(rows[0].pr_info, Some(pr(101)));
        assert_eq!(rows[1].pr_info, Some(pr(102)));
    }

    #[test]
    fn ordinary_main_checkout_keeps_existing_pr_suppression() {
        let mut rows = vec![
            worktree("/project", "main", true),
            worktree("/project", "feature", false),
        ];
        let statuses = HashMap::from([(
            rows[0].repo_key.clone(),
            HashMap::from([("main".into(), pr(101)), ("feature".into(), pr(102))]),
        )]);
        merge_worktree_prs(&mut rows, &statuses);
        assert_eq!(rows[0].pr_info, None);
        assert_eq!(rows[1].pr_info, Some(pr(102)));
    }
}
