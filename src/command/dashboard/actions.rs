//! Action enum and dispatcher for dashboard key handling.

use super::app::{App, CommandPaletteState, DashboardTab, PaletteCommand, ViewMode};
use super::diff_ops::DiffOps;
use super::keymap::Context;

/// All possible actions in the dashboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    // Global actions
    ShowHelp,
    Quit,

    // Dashboard navigation
    Next,
    Previous,
    JumpToSelected,
    JumpToIndex(usize),
    JumpToLast,
    PeekSelected,

    // Tab switching
    SwitchTab,

    // Dashboard commands
    CycleColorScheme,
    CycleSortMode,
    ToggleScopeFilter,
    ToggleStaleFilter,
    EnterInputMode,
    ExitInputMode,
    ScrollPreviewUp,
    ScrollPreviewDown,
    IncreasePreviewSize,
    DecreasePreviewSize,
    LoadWipDiff,
    SendCommitDashboard,
    TriggerMergeDashboard,
    KillSelected,

    // Input mode
    SendKey(String),

    // Diff view navigation
    CloseDiff,
    ScrollUp,
    ScrollDown,
    ScrollPageUp,
    ScrollPageDown,
    ToggleDiffType,
    EnterPatchMode,
    SendCommitDiff,
    TriggerMergeDiff,

    // Patch mode
    StageAndNext,
    SkipHunk,
    UndoStagedHunk,
    SplitHunk,
    StartComment,
    PrevHunk,
    NextHunk,
    ExitPatchMode,

    // Shared (both tabs)
    OpenTip,
    DismissTip,
    OpenPr,
    OpenPrChecks,

    // Worktree view
    WorktreeNext,
    WorktreePrevious,
    WorktreeJumpToIndex(usize),
    ToggleWorktreeMark,
    ClearWorktreeMarks,
    RemoveSelectedWorktree,
    CloseSelectedWorktreeWindow,
    StartSweep,
    CycleWorktreeSortMode,
    JumpToSelectedWorktree,
    ShowProjectPicker,
    ShowBaseBranchPicker,
    AddWorktree,

    // Filter mode
    EnterFilterMode,
    AcceptFilter,
    ClearFilter,
    FilterAppendChar(char),
    FilterDeleteChar,

    // Comment input
    CancelComment,
    SendComment,
    DeleteChar,
    AppendChar(char),

    // Command palette
    ShowCommandPalette,
}

/// Apply an action to the app state.
/// Returns true if preview should be refreshed immediately.
pub fn apply_action(app: &mut App, action: Action) -> bool {
    // A remote agent no local pane relays has no pane to type into, kill or
    // diff; its row opens a window instead.
    if matches!(
        action,
        Action::EnterInputMode
            | Action::LoadWipDiff
            | Action::SendCommitDashboard
            | Action::TriggerMergeDashboard
            | Action::KillSelected
    ) && app.active_tab == DashboardTab::Agents
        && let Some(remote) = app.selected_detached()
    {
        app.report_detached(&remote);
        return false;
    }
    match action {
        // Global
        Action::ShowHelp => app.show_help = true,
        Action::Quit => match app.active_tab {
            DashboardTab::Agents => {
                if !app.filter_text.is_empty() {
                    app.filter_text.clear();
                    app.apply_filters();
                } else {
                    app.should_quit = true;
                }
            }
            DashboardTab::Worktrees => {
                if !app.worktree_filter_text.is_empty() {
                    app.worktree_filter_text.clear();
                    app.trigger_worktree_refetch();
                } else {
                    app.should_quit = true;
                }
            }
        },

        // Dashboard navigation
        Action::Next => app.next(),
        Action::Previous => app.previous(),
        Action::JumpToSelected => app.jump_to_selected(),
        Action::JumpToIndex(idx) => app.jump_to_index(idx),
        Action::JumpToLast => app.jump_to_last(),
        Action::PeekSelected => app.peek_selected(),

        // Dashboard commands
        Action::CycleColorScheme => app.cycle_color_scheme(),
        Action::CycleSortMode => app.cycle_sort_mode(),
        Action::ToggleScopeFilter => app.toggle_scope_mode(),
        Action::ToggleStaleFilter => app.toggle_stale_filter(),
        Action::EnterInputMode => {
            if app.table_state.selected().is_some() && !app.agents.is_empty() {
                app.input_mode = true;
            }
        }
        Action::ExitInputMode => app.input_mode = false,
        Action::ScrollPreviewUp => {
            app.scroll_preview_up(app.preview_height, app.preview_line_count)
        }
        Action::ScrollPreviewDown => {
            app.scroll_preview_down(app.preview_height, app.preview_line_count)
        }
        Action::IncreasePreviewSize => app.increase_preview_size(),
        Action::DecreasePreviewSize => app.decrease_preview_size(),
        Action::LoadWipDiff => app.load_diff(false),
        Action::SendCommitDashboard => app.send_commit_to_selected(),
        Action::TriggerMergeDashboard => app.trigger_merge_for_selected(),
        Action::KillSelected => app.kill_selected(),
        Action::OpenTip => app.open_tip(),
        Action::DismissTip => app.dismiss_tip(),

        // Shared (both tabs)
        Action::OpenPr => app.open_pr_for_selected(),
        Action::OpenPrChecks => app.open_pr_checks_for_selected(),

        // Tab switching
        Action::SwitchTab => app.switch_tab(),

        // Worktree view
        Action::WorktreeNext => app.worktree_next(),
        Action::WorktreePrevious => app.worktree_previous(),
        Action::WorktreeJumpToIndex(idx) => app.worktree_jump_to_index(idx),
        Action::ToggleWorktreeMark => app.toggle_worktree_mark(),
        Action::ClearWorktreeMarks => app.marked.clear(),
        Action::RemoveSelectedWorktree => app.remove_selected_worktree(),
        Action::CloseSelectedWorktreeWindow => app.close_selected_worktree_window(),
        Action::StartSweep => app.start_sweep(),
        Action::CycleWorktreeSortMode => app.cycle_worktree_sort_mode(),
        Action::JumpToSelectedWorktree => app.jump_to_selected_worktree(),
        Action::ShowProjectPicker => app.show_project_picker(),
        Action::ShowBaseBranchPicker => app.show_base_branch_picker(),
        Action::AddWorktree => app.show_add_worktree(),

        // Filter mode (tab-aware)
        Action::EnterFilterMode => match app.active_tab {
            DashboardTab::Agents => app.filter_active = true,
            DashboardTab::Worktrees => app.worktree_filter_active = true,
        },
        Action::AcceptFilter => match app.active_tab {
            DashboardTab::Agents => app.filter_active = false,
            DashboardTab::Worktrees => app.worktree_filter_active = false,
        },
        Action::ClearFilter => {
            match app.active_tab {
                DashboardTab::Agents => {
                    app.filter_active = false;
                    app.filter_text.clear();
                    app.apply_filters();
                }
                DashboardTab::Worktrees => {
                    app.worktree_filter_active = false;
                    app.worktree_filter_text.clear();
                    // Trigger re-fetch to restore full list
                    app.trigger_worktree_refetch();
                }
            }
        }
        Action::FilterAppendChar(c) => {
            match app.active_tab {
                DashboardTab::Agents => {
                    app.filter_text.push(c);
                    app.apply_filters();
                }
                DashboardTab::Worktrees => {
                    app.worktree_filter_text.push(c);
                    // Trigger re-fetch to apply filter
                    app.trigger_worktree_refetch();
                }
            }
        }
        Action::FilterDeleteChar => {
            match app.active_tab {
                DashboardTab::Agents => {
                    app.filter_text.pop();
                    app.apply_filters();
                }
                DashboardTab::Worktrees => {
                    app.worktree_filter_text.pop();
                    // Trigger re-fetch to apply filter
                    app.trigger_worktree_refetch();
                }
            }
        }

        // Input mode
        Action::SendKey(key) => {
            app.send_key_to_selected(&key);
            app.refresh_preview();
            return true;
        }

        // Diff view
        Action::CloseDiff => app.close_diff(),
        Action::ScrollUp => {
            if let ViewMode::Diff(ref mut diff) = app.view_mode {
                diff.scroll_up();
            }
        }
        Action::ScrollDown => {
            if let ViewMode::Diff(ref mut diff) = app.view_mode {
                diff.scroll_down();
            }
        }
        Action::ScrollPageUp => {
            if let ViewMode::Diff(ref mut diff) = app.view_mode {
                diff.scroll_page_up();
            }
        }
        Action::ScrollPageDown => {
            if let ViewMode::Diff(ref mut diff) = app.view_mode {
                diff.scroll_page_down();
            }
        }
        Action::ToggleDiffType => {
            let is_branch_diff = if let ViewMode::Diff(ref diff) = app.view_mode {
                diff.is_branch_diff
            } else {
                false
            };
            app.load_diff(!is_branch_diff);
        }
        Action::EnterPatchMode => app.enter_patch_mode(),
        Action::SendCommitDiff => app.send_commit_to_agent(),
        Action::TriggerMergeDiff => app.trigger_merge(),

        // Patch mode
        Action::StageAndNext => app.stage_and_next(),
        Action::SkipHunk => app.skip_hunk(),
        Action::UndoStagedHunk => {
            app.undo_staged_hunk();
        }
        Action::SplitHunk => {
            app.split_current_hunk();
        }
        Action::StartComment => {
            if let ViewMode::Diff(ref mut diff) = app.view_mode {
                diff.comment_input = Some(String::new());
            }
        }
        Action::PrevHunk => app.prev_hunk(),
        Action::NextHunk => {
            let _ = app.next_hunk();
        }
        Action::ExitPatchMode => app.exit_patch_mode(),

        // Comment input
        Action::CancelComment => {
            if let ViewMode::Diff(ref mut diff) = app.view_mode {
                diff.comment_input = None;
            }
        }
        Action::SendComment => app.send_hunk_comment(),
        Action::DeleteChar => {
            if let ViewMode::Diff(ref mut diff) = app.view_mode
                && let Some(ref mut input) = diff.comment_input
            {
                input.pop();
            }
        }
        Action::AppendChar(c) => {
            if let ViewMode::Diff(ref mut diff) = app.view_mode
                && let Some(ref mut input) = diff.comment_input
            {
                input.push(c);
            }
        }

        // Command palette
        Action::ShowCommandPalette => {
            let ctx = super::get_context(app);
            let commands = palette_commands(ctx, app);
            app.pending_command_palette = Some(CommandPaletteState {
                commands,
                filter: String::new(),
                cursor: 0,
            });
        }
    }
    false
}

/// Build the list of palette commands available in the given context.
fn palette_commands(ctx: Context, app: &App) -> Vec<PaletteCommand> {
    match ctx {
        Context::DashboardNormal => {
            let mut cmds = vec![
                PaletteCommand {
                    label: "Show help",
                    key_hint: "?",
                    action: Action::ShowHelp,
                },
                PaletteCommand {
                    label: "Quit",
                    key_hint: "q",
                    action: Action::Quit,
                },
                PaletteCommand {
                    label: "Switch to worktrees",
                    key_hint: "Tab",
                    action: Action::SwitchTab,
                },
                PaletteCommand {
                    label: "Jump to agent",
                    key_hint: "Enter",
                    action: Action::JumpToSelected,
                },
                PaletteCommand {
                    label: "Last agent",
                    key_hint: "Bksp",
                    action: Action::JumpToLast,
                },
                PaletteCommand {
                    label: "Peek agent",
                    key_hint: "p",
                    action: Action::PeekSelected,
                },
                PaletteCommand {
                    label: "View diff",
                    key_hint: "d",
                    action: Action::LoadWipDiff,
                },
                PaletteCommand {
                    label: "Commit changes",
                    key_hint: "c",
                    action: Action::SendCommitDashboard,
                },
                PaletteCommand {
                    label: "Merge branch",
                    key_hint: "m",
                    action: Action::TriggerMergeDashboard,
                },
                PaletteCommand {
                    label: "Change base branch",
                    key_hint: "b",
                    action: Action::ShowBaseBranchPicker,
                },
                PaletteCommand {
                    label: "Open PR in browser",
                    key_hint: "o",
                    action: Action::OpenPr,
                },
                PaletteCommand {
                    label: "Open PR checks",
                    key_hint: "O",
                    action: Action::OpenPrChecks,
                },
                PaletteCommand {
                    label: "Kill agent",
                    key_hint: "X",
                    action: Action::KillSelected,
                },
                PaletteCommand {
                    label: "Remove worktree",
                    key_hint: "r",
                    action: Action::RemoveSelectedWorktree,
                },
                PaletteCommand {
                    label: "Sweep cleanup",
                    key_hint: "R",
                    action: Action::StartSweep,
                },
                PaletteCommand {
                    label: "Cycle sort mode",
                    key_hint: "s",
                    action: Action::CycleSortMode,
                },
                PaletteCommand {
                    label: "Toggle session filter",
                    key_hint: "F",
                    action: Action::ToggleScopeFilter,
                },
                PaletteCommand {
                    label: "Toggle stale filter",
                    key_hint: "f",
                    action: Action::ToggleStaleFilter,
                },
                PaletteCommand {
                    label: "Enter input mode",
                    key_hint: "i",
                    action: Action::EnterInputMode,
                },
                PaletteCommand {
                    label: "Cycle theme",
                    key_hint: "T",
                    action: Action::CycleColorScheme,
                },
                PaletteCommand {
                    label: "Filter agents",
                    key_hint: "/",
                    action: Action::EnterFilterMode,
                },
            ];
            // Only show "Add worktree" if on agents tab but it's useful cross-tab
            if app.active_tab == DashboardTab::Agents {
                cmds.push(PaletteCommand {
                    label: "Add worktree",
                    key_hint: "",
                    action: Action::AddWorktree,
                });
            }
            cmds
        }
        Context::WorktreeNormal => vec![
            PaletteCommand {
                label: "Show help",
                key_hint: "?",
                action: Action::ShowHelp,
            },
            PaletteCommand {
                label: "Quit",
                key_hint: "q",
                action: Action::Quit,
            },
            PaletteCommand {
                label: "Switch to agents",
                key_hint: "Tab",
                action: Action::SwitchTab,
            },
            PaletteCommand {
                label: "Jump to worktree",
                key_hint: "Enter",
                action: Action::JumpToSelectedWorktree,
            },
            PaletteCommand {
                label: "Open PR in browser",
                key_hint: "o",
                action: Action::OpenPr,
            },
            PaletteCommand {
                label: "Open PR checks",
                key_hint: "O",
                action: Action::OpenPrChecks,
            },
            PaletteCommand {
                label: "Add worktree",
                key_hint: "a",
                action: Action::AddWorktree,
            },
            PaletteCommand {
                label: "Toggle selection",
                key_hint: "Space",
                action: Action::ToggleWorktreeMark,
            },
            PaletteCommand {
                label: "Clear selection",
                key_hint: "Esc",
                action: Action::ClearWorktreeMarks,
            },
            PaletteCommand {
                label: "Remove selected worktrees",
                key_hint: "r",
                action: Action::RemoveSelectedWorktree,
            },
            PaletteCommand {
                label: "Close mux window",
                key_hint: "c",
                action: Action::CloseSelectedWorktreeWindow,
            },
            PaletteCommand {
                label: "Sweep cleanup",
                key_hint: "R",
                action: Action::StartSweep,
            },
            PaletteCommand {
                label: "Cycle sort mode",
                key_hint: "s",
                action: Action::CycleWorktreeSortMode,
            },
            PaletteCommand {
                label: "Change base branch",
                key_hint: "b",
                action: Action::ShowBaseBranchPicker,
            },
            PaletteCommand {
                label: "Switch project",
                key_hint: "p",
                action: Action::ShowProjectPicker,
            },
            PaletteCommand {
                label: "Filter worktrees",
                key_hint: "/",
                action: Action::EnterFilterMode,
            },
            PaletteCommand {
                label: "Cycle theme",
                key_hint: "T",
                action: Action::CycleColorScheme,
            },
        ],
        Context::DiffNormal => {
            let mut cmds = vec![
                PaletteCommand {
                    label: "Close diff",
                    key_hint: "q",
                    action: Action::CloseDiff,
                },
                PaletteCommand {
                    label: "Toggle WIP/Review",
                    key_hint: "Tab",
                    action: Action::ToggleDiffType,
                },
                PaletteCommand {
                    label: "Commit changes",
                    key_hint: "c",
                    action: Action::SendCommitDiff,
                },
                PaletteCommand {
                    label: "Merge branch",
                    key_hint: "m",
                    action: Action::TriggerMergeDiff,
                },
            ];
            // Only show patch mode for WIP diffs
            if let ViewMode::Diff(ref diff) = app.view_mode
                && !diff.is_branch_diff
            {
                cmds.push(PaletteCommand {
                    label: "Enter patch mode",
                    key_hint: "a",
                    action: Action::EnterPatchMode,
                });
            }
            cmds
        }
        Context::Patch => vec![
            PaletteCommand {
                label: "Stage hunk",
                key_hint: "y",
                action: Action::StageAndNext,
            },
            PaletteCommand {
                label: "Skip hunk",
                key_hint: "n",
                action: Action::SkipHunk,
            },
            PaletteCommand {
                label: "Undo last staged",
                key_hint: "u",
                action: Action::UndoStagedHunk,
            },
            PaletteCommand {
                label: "Split hunk",
                key_hint: "s",
                action: Action::SplitHunk,
            },
            PaletteCommand {
                label: "Add comment",
                key_hint: "o",
                action: Action::StartComment,
            },
            PaletteCommand {
                label: "Commit changes",
                key_hint: "c",
                action: Action::SendCommitDiff,
            },
            PaletteCommand {
                label: "Merge branch",
                key_hint: "m",
                action: Action::TriggerMergeDiff,
            },
            PaletteCommand {
                label: "Exit patch mode",
                key_hint: "Esc",
                action: Action::ExitPatchMode,
            },
        ],
        // Don't offer palette in text-entry contexts
        _ => Vec::new(),
    }
}
