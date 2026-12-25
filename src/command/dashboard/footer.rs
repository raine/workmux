//! Key hints of the dashboard footers, shared by rendering and mouse
//! hit-testing so a click always runs the hint drawn under it.

use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Span;

use super::actions::Action;
use super::app::App;
use super::diff::DiffView;
use super::layout::remote_tip_footer;

/// Columns of the ` │ ` separator between hints.
const FOOTER_PIPE_WIDTH: u16 = 3;

/// One `key Label` hint, with a `(value)` when it shows a setting.
#[derive(Debug, Clone)]
pub(super) struct FooterHint {
    key: &'static str,
    label: String,
    /// The setting's current value, and whether to highlight it.
    value: Option<(&'static str, bool)>,
    /// What a click runs; `None` when the hint stands for several keys.
    pub action: Option<Action>,
}

impl FooterHint {
    pub fn action(key: &'static str, label: impl Into<String>, action: Action) -> Self {
        Self {
            action: Some(action),
            ..Self::label(key, label)
        }
    }

    pub fn label(key: &'static str, label: impl Into<String>) -> Self {
        Self {
            key,
            label: label.into(),
            value: None,
            action: None,
        }
    }

    fn toggle(
        key: &'static str,
        label: &str,
        value: &'static str,
        active: bool,
        action: Action,
    ) -> Self {
        Self {
            value: Some((value, active)),
            ..Self::action(key, label, action)
        }
    }

    pub fn spans(
        &self,
        dimmed: Style,
        bold_text: Style,
        active_style: Style,
    ) -> Vec<Span<'static>> {
        let mut spans = footer_cmd(self.key, &self.label, dimmed, bold_text);
        if let Some((value, active)) = self.value {
            spans.push(Span::styled(" ", bold_text));
            spans.push(Span::styled(
                format!("({value})"),
                if active { active_style } else { dimmed },
            ));
        }
        spans
    }

    pub fn width(&self) -> u16 {
        let plain = Style::default();
        let spans = self.spans(plain, plain, plain);
        spans.iter().map(Span::width).sum::<usize>() as u16
    }
}

pub(super) fn footer_cmd(k: &str, l: &str, dimmed: Style, bold_text: Style) -> Vec<Span<'static>> {
    vec![
        Span::styled(k.to_string(), dimmed),
        Span::styled(format!(" {l}"), bold_text),
    ]
}

pub(super) fn footer_pipe(pipe_style: Style) -> Span<'static> {
    Span::styled(" \u{2502} ", pipe_style)
}

/// A footer line: two leading spaces, then the items separated by ` │ `.
pub(super) fn footer_line(
    items: impl IntoIterator<Item = Vec<Span<'static>>>,
    pipe_style: Style,
) -> Vec<Span<'static>> {
    let mut spans = vec![Span::raw("  ")];
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            spans.push(footer_pipe(pipe_style));
        }
        spans.extend(item);
    }
    spans
}

pub(super) fn hint_widths(hints: &[FooterHint]) -> Vec<u16> {
    hints.iter().map(FooterHint::width).collect()
}

/// What a click at `column` runs in a footer whose first hint starts at `start`.
pub(super) fn footer_action_at(start: u16, column: u16, hints: &[FooterHint]) -> Option<Action> {
    let mut x = start;
    for hint in hints {
        let end = x.saturating_add(hint.width());
        if (x..end).contains(&column) {
            return hint.action.clone();
        }
        x = end.saturating_add(FOOTER_PIPE_WIDTH);
    }
    None
}

/// Fit the remote servers tip into the agents footer. Returns the hints that
/// stay, and the tip's area unless the footer is too narrow for it.
pub(super) fn place_remote_tip(
    footer: Rect,
    hints: Vec<FooterHint>,
) -> (Vec<FooterHint>, Option<Rect>) {
    let Some(layout) = remote_tip_footer(footer, &hint_widths(&hints)) else {
        return (hints, None);
    };
    let kept = hints
        .into_iter()
        .zip(&layout.keep)
        .filter_map(|(hint, keep)| keep.then_some(hint))
        .collect();
    (kept, Some(layout.tip))
}

pub(super) fn agent_footer_hints(app: &App) -> Vec<FooterHint> {
    agent_hints(
        app.sort_mode.label(),
        app.scope_mode.label(),
        app.hide_stale,
        &app.filter_text,
    )
}

pub(super) fn agent_hints(
    sort: &'static str,
    scope: &'static str,
    hide_stale: bool,
    filter: &str,
) -> Vec<FooterHint> {
    let stale = if hide_stale { "hidden" } else { "shown" };
    let mut hints = vec![
        FooterHint::action("i", "Input", Action::EnterInputMode),
        FooterHint::action("d", "Diff", Action::LoadWipDiff),
        FooterHint::action("o", "PR", Action::OpenPr),
        FooterHint::label("1-9", "Jump"),
        FooterHint::toggle("s", "Sort", sort, true, Action::CycleSortMode),
        FooterHint::toggle(
            "F",
            "Scope",
            scope,
            scope != "all",
            Action::ToggleScopeFilter,
        ),
        FooterHint::toggle("f", "Stale", stale, hide_stale, Action::ToggleStaleFilter),
    ];
    if !filter.is_empty() {
        hints.push(FooterHint::action("/", filter, Action::EnterFilterMode));
    }
    hints.push(FooterHint::action("Tab", "Worktrees", Action::SwitchTab));
    hints.push(FooterHint::action("q", "Quit", Action::Quit));
    hints
}

pub(super) fn worktree_footer_hints(app: &App) -> Vec<FooterHint> {
    worktree_hints(
        app.worktree_sort_mode.label(),
        !app.marked.is_empty(),
        &app.worktree_filter_text,
    )
}

pub(super) fn worktree_hints(sort: &'static str, marked: bool, filter: &str) -> Vec<FooterHint> {
    let mut hints = vec![
        FooterHint::action("Enter", "Open", Action::JumpToSelectedWorktree),
        FooterHint::action("a", "Add", Action::AddWorktree),
        FooterHint::action("Space", "Select", Action::ToggleWorktreeMark),
        FooterHint::action("r", "Remove", Action::RemoveSelectedWorktree),
    ];
    if marked {
        hints.push(FooterHint::action(
            "Esc",
            "Clear",
            Action::ClearWorktreeMarks,
        ));
    }
    hints.extend([
        FooterHint::action("R", "Sweep", Action::StartSweep),
        FooterHint::action("c", "Close", Action::CloseSelectedWorktreeWindow),
        FooterHint::action("o", "PR", Action::OpenPr),
        FooterHint::label("1-9", "Jump"),
        FooterHint::toggle("s", "Sort", sort, true, Action::CycleWorktreeSortMode),
        FooterHint::action("p", "Project", Action::ShowProjectPicker),
    ]);
    if !filter.is_empty() {
        hints.push(FooterHint::action("/", filter, Action::EnterFilterMode));
    }
    hints.push(FooterHint::action("Tab", "Agents", Action::SwitchTab));
    hints.push(FooterHint::action("q", "Quit", Action::Quit));
    hints
}

pub(super) fn diff_footer_hints(diff: &DiffView) -> Vec<FooterHint> {
    if diff.patch_mode {
        if diff.comment_input.is_some() {
            return vec![
                FooterHint::action("Enter", "Send", Action::SendComment),
                FooterHint::action("Esc", "Cancel", Action::CancelComment),
            ];
        }
        let mut hints = vec![
            FooterHint::action("y", "Stage", Action::StageAndNext),
            FooterHint::action("n", "Skip", Action::SkipHunk),
        ];
        if !diff.staged_hunks.is_empty() {
            hints.push(FooterHint::action("u", "Undo", Action::UndoStagedHunk));
        }
        hints.extend([
            FooterHint::action("s", "Split", Action::SplitHunk),
            FooterHint::action("o", "Comment", Action::StartComment),
            FooterHint::label("j/k", "Nav"),
            FooterHint::action("q", "Quit", Action::ExitPatchMode),
        ]);
        return hints;
    }

    let mut hints = vec![FooterHint::action(
        "Tab",
        "WIP | review",
        Action::ToggleDiffType,
    )];
    // Only uncommitted changes can be staged hunk by hunk.
    if !diff.is_branch_diff && (diff.lines_added > 0 || diff.lines_removed > 0) {
        hints.push(FooterHint::action("a", "Patch", Action::EnterPatchMode));
    }
    hints.extend([
        FooterHint::label("j/k", "Scroll"),
        FooterHint::action("c", "Commit", Action::SendCommitDiff),
        FooterHint::action("m", "Merge", Action::TriggerMergeDiff),
        FooterHint::action("q", "Close", Action::CloseDiff),
    ]);
    hints
}
