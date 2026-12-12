//! Dashboard view rendering (table, preview, footer).

use ansi_to_tui::IntoText;
use ratatui::{
    Frame,
    layout::{Constraint, Flex, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Cell, Paragraph, Row, Table},
};
use std::collections::{BTreeMap, HashSet};

use crate::agent_display::strip_oc_title_prefix;
use crate::config::AgentColumn;
use crate::multiplexer::{AgentPane, AgentStatus};

use super::super::app::usage::{UsageState, format_elapsed_since};
use super::super::app::{App, DashboardTab};
use super::super::layout::{
    FOOTER_HELP_WIDTH, dashboard_content_areas, dashboard_outer_areas, remote_tip_footer,
};
use super::super::spinner::SPINNER_FRAMES;
use super::format;
use super::format::{format_git_status, format_pr_status, truncate};
use super::theme::ThemePalette;
use super::worktree::{render_worktree_preview, render_worktree_table};

fn tab_header_spans(
    active_tab: DashboardTab,
    has_usage_tab: bool,
    palette: &ThemePalette,
) -> Vec<Span<'static>> {
    let active_style = Style::default()
        .fg(palette.header)
        .add_modifier(Modifier::BOLD);
    let inactive_style = Style::default().fg(palette.dimmed);
    let pipe_style = Style::default().fg(palette.border);
    let tab_style = |tab| {
        if active_tab == tab {
            active_style
        } else {
            inactive_style
        }
    };

    let mut spans = vec![
        Span::raw("  "),
        Span::styled("Agents", tab_style(DashboardTab::Agents)),
        Span::styled(" \u{2502} ", pipe_style),
        Span::styled("Worktrees", tab_style(DashboardTab::Worktrees)),
    ];
    if has_usage_tab {
        spans.push(Span::styled(" \u{2502} ", pipe_style));
        spans.push(Span::styled("Usage", tab_style(DashboardTab::Usage)));
    }
    spans
}

fn render_tab_header(f: &mut Frame, app: &App, area: Rect) {
    let rule_style = Style::default().fg(app.palette.border);
    let tabs_spans = tab_header_spans(app.active_tab, app.has_usage_tab(), &app.palette);
    let rule = Line::from(Span::styled(
        "\u{2500}".repeat(area.width as usize),
        rule_style,
    ));

    if app.show_sidebar_tip {
        let tip_new = Style::default().fg(app.palette.header);
        let tip_text = Style::default().fg(app.palette.text);
        let tip_accent = Style::default().fg(app.palette.accent);
        let tip_line = Line::from(vec![
            Span::styled("New: ", tip_new),
            Span::styled("Check out ", tip_text),
            Span::styled("workmux sidebar ", tip_accent),
        ]);
        let tip_width = 32u16;
        let cols = Layout::horizontal([Constraint::Fill(1), Constraint::Length(tip_width)])
            .split(Rect::new(area.x, area.y, area.width, 1));
        f.render_widget(Paragraph::new(Line::from(tabs_spans)), cols[0]);
        f.render_widget(Paragraph::new(tip_line), cols[1]);
        f.render_widget(
            Paragraph::new(rule),
            Rect::new(area.x, area.y + 1, area.width, 1),
        );
    } else {
        f.render_widget(Paragraph::new(vec![Line::from(tabs_spans), rule]), area);
    }
}

fn render_usage_panel(f: &mut Frame, app: &mut App, area: Rect) {
    let command = app.config.dashboard.usage_command().unwrap_or_default();
    render_usage_view(
        f,
        &mut app.usage,
        command,
        app.spinner_frame,
        &app.palette,
        area,
    );
}

fn render_usage_view(
    f: &mut Frame,
    usage: &mut UsageState,
    command: &str,
    spinner_frame: u8,
    palette: &ThemePalette,
    area: Rect,
) {
    let mut left_title = vec![Span::styled(
        " Usage",
        Style::default()
            .fg(palette.header)
            .add_modifier(Modifier::BOLD),
    )];
    if !command.is_empty() {
        left_title.push(Span::styled(
            format!(" \u{b7} {command}"),
            Style::default().fg(palette.dimmed),
        ));
    }
    if usage.is_running() {
        let spinner = SPINNER_FRAMES[spinner_frame as usize % SPINNER_FRAMES.len()];
        left_title.push(Span::styled(
            format!(" {spinner}"),
            Style::default().fg(palette.info),
        ));
    }
    left_title.push(Span::raw(" "));

    let mut block = Block::bordered()
        .title(Line::from(left_title))
        .border_style(Style::default().fg(palette.border));

    if let Some((clock, at)) = &usage.last_updated {
        let elapsed = format_elapsed_since(at.elapsed());
        let label = if clock.is_empty() {
            format!(" updated {elapsed} ")
        } else {
            format!(" updated {clock} ({elapsed}) ")
        };
        block = block.title_top(
            Line::from(Span::styled(label, Style::default().fg(palette.dimmed))).right_aligned(),
        );
    } else if usage.is_running() {
        block = block.title_top(
            Line::from(Span::styled(
                " refreshing\u{2026} ",
                Style::default().fg(palette.dimmed),
            ))
            .right_aligned(),
        );
    }

    let inner = block.inner(area);
    let show_error_banner = usage.has_output && usage.last_error.is_some() && inner.height >= 2;
    let output_area = if show_error_banner {
        Rect::new(
            inner.x,
            inner.y.saturating_add(1),
            inner.width,
            inner.height.saturating_sub(1),
        )
    } else {
        inner
    };

    usage.viewport_height = output_area.height;
    let total_lines = usage.parsed_lines.len();
    let max_scroll = usage.max_scroll();
    usage.scroll = usage.scroll.min(max_scroll);

    if usage.has_output && total_lines > output_area.height as usize && output_area.height > 0 {
        let first = usage.scroll + 1;
        let last = (usage.scroll + output_area.height as usize).min(total_lines);
        block = block.title_bottom(
            Line::from(Span::styled(
                format!(" {first}-{last}/{total_lines} "),
                Style::default().fg(palette.dimmed),
            ))
            .right_aligned(),
        );
    }

    f.render_widget(block, area);

    let pad_rect = |rect: Rect| {
        if rect.width > 2 {
            Rect::new(rect.x + 1, rect.y, rect.width - 2, rect.height)
        } else {
            rect
        }
    };

    if show_error_banner && let Some(err) = &usage.last_error {
        let banner_area = pad_rect(Rect::new(inner.x, inner.y, inner.width, 1));
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!("Last refresh failed: {err}"),
                Style::default().fg(palette.danger),
            ))),
            banner_area,
        );
    }

    let padded_output = pad_rect(output_area);
    if usage.has_output {
        let start = usage.scroll;
        let end = (start + output_area.height as usize).min(total_lines);
        let visible = usage.parsed_lines[start..end].to_vec();
        f.render_widget(Paragraph::new(Text::from(visible)), padded_output);
    } else if let Some(err) = &usage.last_error {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!("Error: {err}"),
                Style::default().fg(palette.danger),
            ))),
            padded_output,
        );
    } else {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!("Running `{command}`\u{2026}"),
                Style::default().fg(palette.dimmed),
            ))),
            padded_output,
        );
    }
}

/// Render the dashboard view (table + preview + footer).
pub fn render_dashboard(f: &mut Frame, app: &mut App) {
    let area = f.area();

    // Check if backend supports preview
    let supports_preview = app.mux.supports_preview();

    let outer = dashboard_outer_areas(area);
    let tab_area = outer[0];
    let footer_area = outer[2];
    let (table_area, preview_area) = dashboard_content_areas(
        outer[1],
        supports_preview,
        app.preview_size,
        app.config.dashboard.layout.unwrap_or_default(),
    );

    // Tab header
    render_tab_header(f, app, tab_area);

    match app.active_tab {
        DashboardTab::Agents => {
            render_table(f, app, table_area);
            if let Some(preview) = preview_area {
                render_preview(f, app, preview);
            }
        }
        DashboardTab::Worktrees => {
            render_worktree_table(f, app, table_area);
            if let Some(preview) = preview_area {
                render_worktree_preview(f, app, preview);
            }
        }
        DashboardTab::Usage => render_usage_panel(f, app, outer[1]),
    }

    // Footer - show status message if active, otherwise mode-specific help
    let mut remote_tip_drawn = false;
    if let Some((msg, _)) = &app.status_message {
        let p = &app.palette;
        f.render_widget(
            Paragraph::new(Line::from(vec![Span::styled(
                format!("  {msg}"),
                Style::default().fg(p.text),
            )])),
            footer_area,
        );
    } else {
        match app.active_tab {
            DashboardTab::Agents => {
                if app.filter_active {
                    f.render_widget(render_footer_filter(app), footer_area);
                } else if app.input_mode {
                    f.render_widget(render_footer_input(app), footer_area);
                } else {
                    remote_tip_drawn = render_footer_normal(f, app, footer_area);
                }
            }
            DashboardTab::Worktrees => {
                if app.worktree_filter_active {
                    f.render_widget(render_worktree_footer_filter(app), footer_area);
                } else {
                    render_worktree_footer_normal(f, app, footer_area);
                }
            }
            DashboardTab::Usage => render_usage_footer_normal(f, app, footer_area),
        }
    }
    if remote_tip_drawn {
        app.note_remote_tip_drawn();
    }
}

/// Per-agent cell content, assembled before the configured column order is
/// applied so every column reads from the same row.
struct AgentRowData {
    jump_key: String,
    project: String,
    worktree_display: String,
    worktree_base: String,
    worktree_suffix: String,
    is_main: bool,
    is_current: bool,
    machine: String,
    git_spans: Vec<(String, Style)>,
    pr_spans: Option<Vec<(String, Style)>>,
    pr_title: String,
    pr_issues: String,
    window_index_label: String,
    label: String,
    status_spans: Vec<(String, Style)>,
    duration_line: Line<'static>,
    title: String,
    prompt: String,
}

/// Auto-sized widths of the agents table columns that size to their content.
struct AgentColumnWidths {
    project: u16,
    worktree: u16,
    machine: u16,
    git: u16,
    pr: u16,
    pr_title: u16,
    pr_issues: u16,
    label: u16,
    title: u16,
    prompt: u16,
}

/// Columns to render, given the configured order. The PR column carries content
/// only once an agent has GitHub status, the Machine column only while an
/// agent is remote, and the Label column only while an agent has a label, so
/// each drops out until then, unless dropping them would
/// blank the table.
fn visible_columns(
    configured: &[AgentColumn],
    show_pr_column: bool,
    show_machine_column: bool,
    show_label_column: bool,
) -> Vec<AgentColumn> {
    let visible: Vec<AgentColumn> = configured
        .iter()
        .copied()
        .filter(|column| match column {
            AgentColumn::Pr => show_pr_column,
            AgentColumn::Machine => show_machine_column,
            AgentColumn::Label => show_label_column,
            _ => true,
        })
        .collect();

    if visible.is_empty() {
        configured.to_vec()
    } else {
        visible
    }
}

/// Build the cell of one configured column for one agent row.
fn agent_cell(column: AgentColumn, row: &AgentRowData, palette: &ThemePalette) -> Cell<'static> {
    match column {
        AgentColumn::Number => {
            Cell::from(row.jump_key.clone()).style(Style::default().fg(palette.keycap))
        }
        AgentColumn::Project => Cell::from(row.project.clone()),
        AgentColumn::Worktree => {
            let worktree_style = format::make_row_style(row.is_current, row.is_main, palette);
            // Worktree name with dimmed pane suffix
            let worktree_line = if row.worktree_suffix.is_empty() {
                Line::from(Span::styled(row.worktree_base.clone(), worktree_style))
            } else {
                Line::from(vec![
                    Span::styled(row.worktree_base.clone(), worktree_style),
                    Span::styled(
                        row.worktree_suffix.clone(),
                        Style::default().fg(palette.dimmed),
                    ),
                ])
            };
            Cell::from(worktree_line)
        }
        AgentColumn::Machine => Cell::from(row.machine.clone()),
        AgentColumn::Git => Cell::from(format::spans_to_line(row.git_spans.clone())),
        AgentColumn::Pr => Cell::from(format::spans_to_line(
            row.pr_spans.clone().unwrap_or_default(),
        )),
        AgentColumn::PrTitle => Cell::from(row.pr_title.clone()),
        AgentColumn::PrIssues => Cell::from(row.pr_issues.clone()),
        AgentColumn::Window => {
            Cell::from(row.window_index_label.clone()).style(Style::default().fg(palette.dimmed))
        }
        AgentColumn::Label => Cell::from(row.label.clone()),
        AgentColumn::Status => Cell::from(format::spans_to_line(row.status_spans.clone())),
        AgentColumn::Time => Cell::from(row.duration_line.clone()),
        AgentColumn::Title => Cell::from(row.title.clone()),
        AgentColumn::Prompt => {
            Cell::from(row.prompt.clone()).style(Style::default().fg(palette.dimmed))
        }
    }
}

/// The question an agent is waiting on replaces its title, so the table shows
/// what needs the human.
fn title_or_question(title: String, agent: &AgentPane) -> String {
    match (agent.status, agent.waiting_reason.as_ref()) {
        (Some(AgentStatus::Waiting), Some(reason)) => reason.clone(),
        _ => title,
    }
}

/// Longest label the agents table shows before cutting it with an ellipsis.
const MAX_LABEL_WIDTH: usize = 32;

/// Width of the highlight symbol the agents table reserves before its columns.
const HIGHLIGHT_SYMBOL_WIDTH: u16 = 2;

/// Cut prompts to the width their column receives. Prompts are long, and the
/// table clips cell text without marking the cut.
fn truncate_prompts(
    row_data: &mut [AgentRowData],
    columns: &[AgentColumn],
    widths: &AgentColumnWidths,
    table_width: u16,
) {
    let Some(index) = columns.iter().position(|c| *c == AgentColumn::Prompt) else {
        return;
    };
    // Mirror the table's own column layout: a selection gutter, then the
    // constraints laid out from the start with one cell of spacing.
    let column_area = Rect::new(0, 0, table_width.saturating_sub(HIGHLIGHT_SYMBOL_WIDTH), 1);
    let width = Layout::horizontal(agent_column_constraints(columns, widths))
        .flex(Flex::Start)
        .spacing(1)
        .split(column_area)[index]
        .width;
    for row in row_data {
        row.prompt = crate::util::truncate_with_ellipsis(&row.prompt, width as usize);
    }
}

/// Width constraints of the configured agent columns, in order.
fn agent_column_constraints(
    columns: &[AgentColumn],
    widths: &AgentColumnWidths,
) -> Vec<Constraint> {
    let last_column = columns.len().saturating_sub(1);
    columns
        .iter()
        .enumerate()
        .map(|(index, column)| match column {
            AgentColumn::Number => Constraint::Length(2), // jump key
            AgentColumn::Project => Constraint::Length(widths.project), // auto-sized
            AgentColumn::Worktree => Constraint::Length(widths.worktree), // auto-sized
            AgentColumn::Machine => Constraint::Length(widths.machine), // auto-sized
            AgentColumn::Git => Constraint::Length(widths.git), // auto-sized
            AgentColumn::Pr => Constraint::Length(widths.pr), // auto-sized
            AgentColumn::PrTitle if index == last_column => Constraint::Fill(1),
            AgentColumn::PrTitle => Constraint::Length(widths.pr_title),
            AgentColumn::PrIssues if index == last_column => Constraint::Fill(1),
            AgentColumn::PrIssues => Constraint::Length(widths.pr_issues),
            AgentColumn::Window => Constraint::Length(4), // window index
            AgentColumn::Label => Constraint::Length(widths.label), // auto-sized
            AgentColumn::Status => Constraint::Length(8), // fixed (icons)
            AgentColumn::Time => Constraint::Length(10),  // HH:MM:SS + padding
            // A Fill column absorbs slack at its own position, which would
            // strand every column after it against the right edge. Only the
            // trailing title takes the remaining width; elsewhere it sizes to
            // its content like any other column, leaving the slack at the end.
            AgentColumn::Title if index == last_column => Constraint::Fill(1),
            AgentColumn::Title => Constraint::Length(widths.title),
            AgentColumn::Prompt if index == last_column => Constraint::Fill(1),
            AgentColumn::Prompt => Constraint::Length(widths.prompt),
        })
        .collect()
}

/// Assemble the agents table. Header cells, row cells and width constraints are
/// all derived from `columns`, so a reordered config can never desynchronise
/// them.
fn build_agent_table(
    columns: &[AgentColumn],
    row_data: Vec<AgentRowData>,
    widths: AgentColumnWidths,
    header_state: format::ResourceHeaderState<'_>,
) -> Table<'static> {
    let palette = header_state.palette;

    let header_cells: Vec<format::ResourceHeaderCell> = columns
        .iter()
        .map(|column| match column {
            AgentColumn::Number => format::ResourceHeaderCell::Plain("#"),
            AgentColumn::Project => format::ResourceHeaderCell::Plain("Project"),
            AgentColumn::Worktree => format::ResourceHeaderCell::Plain("Worktree"),
            AgentColumn::Machine => format::ResourceHeaderCell::Plain("Machine"),
            AgentColumn::Git => format::ResourceHeaderCell::Git,
            AgentColumn::Pr => format::ResourceHeaderCell::Pr,
            AgentColumn::PrTitle => format::ResourceHeaderCell::Plain("PR Title"),
            AgentColumn::PrIssues => format::ResourceHeaderCell::Plain("PR Issues"),
            AgentColumn::Window => format::ResourceHeaderCell::Plain("Win"),
            AgentColumn::Label => format::ResourceHeaderCell::Plain("Label"),
            AgentColumn::Status => format::ResourceHeaderCell::Plain("Status"),
            AgentColumn::Time => format::ResourceHeaderCell::Plain("Time"),
            AgentColumn::Title => format::ResourceHeaderCell::Plain("Title"),
            AgentColumn::Prompt => format::ResourceHeaderCell::Plain("Prompt"),
        })
        .collect();

    let rows: Vec<Row> = row_data
        .into_iter()
        .map(|row_data| {
            let cells: Vec<Cell> = columns
                .iter()
                .map(|column| agent_cell(*column, &row_data, palette))
                .collect();

            let row = Row::new(cells);
            // Subtle background for the active worktree row
            if row_data.is_current {
                row.style(Style::default().bg(palette.current_row_bg))
            } else {
                row
            }
        })
        .collect();

    let constraints = agent_column_constraints(columns, &widths);

    let highlight_symbol = Text::from(Line::from(Span::styled(
        "▌ ",
        Style::default().fg(palette.info),
    )));
    let row_highlight_style = Style::default().bg(palette.highlight_row_bg);

    Table::new(rows, constraints)
        .header(format::resource_table_header(header_state, &header_cells))
        .block(Block::default())
        .row_highlight_style(row_highlight_style)
        .highlight_symbol(highlight_symbol)
}

fn render_table(f: &mut Frame, app: &mut App, area: Rect) {
    // Show the GitHub column when at least one agent has a PR or checks.
    let show_pr_column = app.has_any_github_status();
    let show_check_counts = app.config.dashboard.show_check_counts();
    // Show the machine column when at least one listed agent is remote.
    let show_machine_column = app.agents.iter().any(|agent| agent.remote.is_some());
    let show_label_column = app.agents.iter().any(|agent| agent.label.is_some());
    let columns = visible_columns(
        &app.config.dashboard.agent_columns(),
        show_pr_column,
        show_machine_column,
        show_label_column,
    );

    // Group agents by (session, window_name) to detect multi-pane windows
    let mut window_groups: BTreeMap<(String, String), Vec<usize>> = BTreeMap::new();
    for (idx, agent) in app.agents.iter().enumerate() {
        let key = (agent.session.clone(), agent.window_name.clone());
        window_groups.entry(key).or_default().push(idx);
    }

    // Build a set of windows with multiple panes
    let multi_pane_windows: HashSet<(String, String)> = window_groups
        .iter()
        .filter(|(_, indices)| indices.len() > 1)
        .map(|(key, _)| key.clone())
        .collect();

    // Track position within each window group for pane numbering
    let mut window_positions: BTreeMap<(String, String), usize> = BTreeMap::new();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    // Pre-compute row data to calculate max widths
    let mut row_data: Vec<_> = app
        .agents
        .iter()
        .enumerate()
        .map(|(idx, agent)| {
            let key = (agent.session.clone(), agent.window_name.clone());
            let is_multi_pane = multi_pane_windows.contains(&key);

            let pane_suffix = if is_multi_pane {
                let pos = window_positions.entry(key.clone()).or_insert(0);
                *pos += 1;
                format!(" ({})", pos)
            } else {
                String::new()
            };

            let jump_key = if idx < 9 {
                format!("{}", idx + 1)
            } else {
                String::new()
            };

            let project = App::extract_project_name(agent);
            let (worktree_name, is_main) = app.extract_worktree_name(agent);
            // Check if this agent corresponds to the current working directory.
            // Try canonicalized comparison first (handles symlinks), fall back to direct comparison.
            let is_current = app.current_worktree.as_ref().is_some_and(|cwd| {
                // Try canonical comparison first (resolves symlinks like /var -> /private/var on macOS)
                if let (Ok(cwd_canonical), Ok(agent_canonical)) =
                    (cwd.canonicalize(), agent.path.canonicalize())
                {
                    cwd_canonical == agent_canonical
                } else {
                    // Fall back to direct comparison
                    agent.path == *cwd
                }
            });
            let worktree_display = format!("{}{}", worktree_name, pane_suffix);
            let worktree_base = truncate(
                &worktree_name,
                25usize.saturating_sub(pane_suffix.chars().count()),
            );
            let worktree_suffix = pane_suffix;
            let title = agent
                .pane_title
                .as_ref()
                .map(|t| {
                    let t = strip_oc_title_prefix(t);
                    t.strip_prefix("... ").unwrap_or(t).to_string()
                })
                .unwrap_or_default();
            let title = agent
                .remote
                .as_ref()
                .and_then(|remote| crate::remote::agents::row_title(remote, now, Some(&title)))
                .unwrap_or(title);
            let title = title_or_question(title, agent);
            let status_spans = app.get_status_display(agent);
            let elapsed = app.get_elapsed(agent);
            let duration = elapsed
                .map(|d| app.format_duration(d))
                .unwrap_or_else(|| "-".to_string());
            let duration_line = format::elapsed_time_line(duration, elapsed, &app.palette);

            // Get git status for this worktree (may be None if not yet fetched).
            // A remote worktree's comes from the node with its agents.
            let git_spans = match &agent.remote {
                Some(remote) if remote.git.is_none() => Vec::new(),
                Some(remote) => {
                    format_git_status(remote.git.as_ref(), app.spinner_frame, &app.palette)
                }
                None => {
                    let git_status = app.git_statuses.get(&agent.path);
                    format_git_status(git_status, app.spinner_frame, &app.palette)
                }
            };

            let pr = app.get_pr_for_agent(agent);
            let pr_title = pr.map(|pr| pr.title.clone()).unwrap_or_default();
            let pr_issues = format::format_pr_issues(pr);

            // Get PR status for this agent (only if column is shown)
            let pr_spans = if show_pr_column {
                let checks = app.get_checks_for_agent(agent);
                Some(format_pr_status(
                    pr,
                    checks,
                    show_check_counts,
                    app.spinner_frame,
                    &app.palette,
                ))
            } else {
                None
            };

            AgentRowData {
                jump_key,
                project,
                worktree_display,
                worktree_base,
                worktree_suffix,
                is_main,
                is_current,
                machine: agent.remote.as_ref().map_or_else(
                    || "local".to_string(),
                    |remote| truncate(&remote.at.remote, 20),
                ),
                git_spans,
                pr_spans,
                pr_title,
                pr_issues,
                window_index_label: agent
                    .window_index
                    .map(|index| index.to_string())
                    .unwrap_or_default(),
                label: truncate(agent.label.as_deref().unwrap_or_default(), MAX_LABEL_WIDTH),
                status_spans,
                duration_line,
                title,
                prompt: agent.prompt.clone().unwrap_or_default(),
            }
        })
        .collect();

    // Calculate max project name width (with padding, capped)
    let project_names: Vec<String> = row_data.iter().map(|r| r.project.clone()).collect();
    let max_project_width = format::calc_column_width(&project_names, 5, 20, 2);

    // Calculate max worktree name width (with padding, capped)
    // Use at least 8 to fit the "Worktree" header, at most 25 to keep layout compact
    let worktree_names: Vec<String> = row_data
        .iter()
        .map(|r| r.worktree_display.clone())
        .collect();
    let max_worktree_width = format::calc_column_width(&worktree_names, 8, 25, 1);

    let machines: Vec<String> = row_data.iter().map(|r| r.machine.clone()).collect();
    let max_machine_width = format::calc_column_width(&machines, 7, 20, 1);

    // Calculate max git status width (sum of all span character counts)
    // Use chars().count() instead of len() because Nerd Font icons are multi-byte
    let max_git_width = row_data
        .iter()
        .map(|r| {
            r.git_spans
                .iter()
                .map(|(text, _)| text.chars().count())
                .sum::<usize>()
        })
        .max()
        .unwrap_or(4)
        .clamp(4, 30) // min 4, max 30 (increased for base branch)
        + 1; // padding

    // Calculate max PR status width (only if showing PR column)
    let max_pr_width = row_data
        .iter()
        .filter_map(|r| r.pr_spans.as_ref())
        .map(|spans| {
            spans
                .iter()
                .map(|(text, _)| text.chars().count())
                .sum::<usize>()
        })
        .max()
        .unwrap_or(4)
        .clamp(4, 20) // Accommodate check icons + counts + inline timer
        + 1;

    let pr_titles: Vec<String> = row_data.iter().map(|r| r.pr_title.clone()).collect();
    let max_pr_title_width = format::calc_column_width(&pr_titles, 8, 60, 1);
    let pr_issues: Vec<String> = row_data.iter().map(|r| r.pr_issues.clone()).collect();
    let max_pr_issues_width = format::calc_column_width(&pr_issues, 9, 40, 1);

    // Title width, used when the title is not the trailing column and so has to
    // size to its content. Capped to leave room for the columns after it.
    let titles: Vec<String> = row_data.iter().map(|r| r.title.clone()).collect();
    let max_title_width = format::calc_column_width(&titles, 5, 60, 1);
    let labels: Vec<String> = row_data.iter().map(|r| r.label.clone()).collect();
    let max_label_width = format::calc_column_width(&labels, 5, MAX_LABEL_WIDTH, 1);
    let prompts: Vec<String> = row_data.iter().map(|r| r.prompt.clone()).collect();
    let max_prompt_width = format::calc_column_width(&prompts, 6, 60, 1);

    let widths = AgentColumnWidths {
        project: max_project_width,
        worktree: max_worktree_width,
        machine: max_machine_width,
        git: max_git_width as u16,
        pr: max_pr_width as u16,
        pr_title: max_pr_title_width,
        pr_issues: max_pr_issues_width,
        label: max_label_width,
        title: max_title_width,
        prompt: max_prompt_width,
    };
    truncate_prompts(&mut row_data, &columns, &widths, area.width);

    let table = build_agent_table(
        &columns,
        row_data,
        widths,
        format::ResourceHeaderState {
            palette: &app.palette,
            spinner_frame: app.spinner_frame,
            git_fetching: app
                .is_git_fetching
                .load(std::sync::atomic::Ordering::Relaxed),
            pr_fetching: app.is_pr_fetching(),
        },
    );

    f.render_stateful_widget(table, area, &mut app.table_state);
}

fn render_preview(f: &mut Frame, app: &mut App, area: Rect) {
    // Get info about the selected agent for the title
    let selected_agent = app
        .table_state
        .selected()
        .and_then(|idx| app.agents.get(idx));

    let (title, title_style, border_style) = if app.input_mode {
        let worktree_name = selected_agent
            .map(|a| app.extract_worktree_name(a).0)
            .unwrap_or_default();
        (
            format!(" INPUT: {} ", worktree_name),
            Style::default()
                .fg(app.palette.success)
                .add_modifier(Modifier::BOLD),
            Style::default().fg(app.palette.success),
        )
    } else if let Some(agent) = selected_agent {
        let mut worktree_name = app.extract_worktree_name(agent).0;
        if let Some(remote) = &agent.remote {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            if !remote.host.is_empty() {
                worktree_name = format!("{worktree_name} · {}", remote.host);
            }
            if let Some(connectivity) = crate::remote::agents::connectivity(remote, now) {
                worktree_name = format!("{worktree_name} · {connectivity}");
            }
        }
        (
            format!(" Preview: {} ", worktree_name),
            Style::default().fg(app.palette.header),
            Style::default().fg(app.palette.border),
        )
    } else {
        (
            " Preview ".to_string(),
            Style::default().fg(app.palette.header),
            Style::default().fg(app.palette.border),
        )
    };

    let mut block = Block::bordered()
        .title(title)
        .title_style(title_style)
        .border_style(border_style);

    // Add right-aligned PR check detail to the preview border
    if let Some(agent) = selected_agent
        && let Some(pr) = app.get_pr_for_agent(agent)
    {
        let detail_spans = format::format_pr_details(pr, app.spinner_frame, &app.palette);
        if !detail_spans.is_empty() {
            let mut title_spans = vec![Span::raw(" ")];
            title_spans.extend(detail_spans);
            title_spans.push(Span::raw(" "));
            block = block.title_top(Line::from(title_spans).right_aligned());
        }
    }

    // Calculate the inner area to determine scroll offset
    let inner_area = block.inner(area);

    // Update preview height for scroll calculations
    app.preview_height = inner_area.height;

    // Get preview content or show placeholder
    let (text, line_count) = match (&app.preview, selected_agent) {
        (Some(preview), Some(_)) => {
            let trimmed = preview.trim_end();
            if trimmed.is_empty() {
                (Text::raw("(empty output)"), 1u16)
            } else {
                // Parse ANSI escape sequences to get colored text
                match trimmed.into_text() {
                    Ok(text) => {
                        let count = text.lines.len() as u16;
                        (text, count)
                    }
                    Err(_) => {
                        // Fallback: strip ANSI escapes to prevent raw control
                        // sequences from corrupting the terminal display
                        let safe = super::super::ansi::strip_ansi_escapes(trimmed);
                        let count = safe.lines().count() as u16;
                        (Text::raw(safe), count)
                    }
                }
            }
        }
        (None, Some(_)) => (Text::raw("(pane not available)"), 1),
        (_, None) => (Text::raw("(no agent selected)"), 1),
    };

    // Update line count for scroll calculations
    app.preview_line_count = line_count;

    // Calculate scroll offset: use manual scroll if set, otherwise auto-scroll to bottom
    let max_scroll = line_count.saturating_sub(inner_area.height);
    let scroll_offset = app.preview_scroll.unwrap_or(max_scroll);

    let paragraph = Paragraph::new(text).block(block).scroll((scroll_offset, 0));

    f.render_widget(paragraph, area);
}

// ── Footer rendering ────────────────────────────────────────────

/// Filter mode footer
fn render_footer_filter_mode<'a>(app: &'a App, filter_text: &'a str) -> Paragraph<'a> {
    Paragraph::new(Line::from(vec![
        Span::styled(
            "  /",
            Style::default()
                .fg(app.palette.keycap)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(filter_text),
        Span::styled("_", Style::default().fg(app.palette.keycap)),
        Span::raw("  "),
        Span::styled("Enter", Style::default().fg(app.palette.dimmed)),
        Span::raw(" accept  "),
        Span::styled("Esc", Style::default().fg(app.palette.dimmed)),
        Span::raw(" clear"),
    ]))
}

fn render_footer_filter<'a>(app: &'a App) -> Paragraph<'a> {
    render_footer_filter_mode(app, app.filter_text.as_str())
}

/// Input mode footer
fn render_footer_input<'a>(app: &'a App) -> Paragraph<'a> {
    Paragraph::new(Line::from(vec![
        Span::styled(
            "  INPUT MODE",
            Style::default()
                .fg(app.palette.success)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" \u{2014} type to send keys to agent  "),
        Span::styled(
            app.config.dashboard.input_exit_key().to_string(),
            Style::default().fg(app.palette.keycap),
        ),
        Span::raw(" exit"),
    ]))
}

// ── Shared footer helpers ───────────────────────────────────────

fn footer_cmd(k: &str, l: &str, dimmed: Style, bold_text: Style) -> Vec<Span<'static>> {
    vec![
        Span::styled(k.to_string(), dimmed),
        Span::styled(format!(" {l}"), bold_text),
    ]
}

fn footer_toggle(
    k: &str,
    l: &str,
    v: &str,
    active: bool,
    dimmed: Style,
    bold_text: Style,
    active_style: Style,
) -> Vec<Span<'static>> {
    vec![
        Span::styled(k.to_string(), dimmed),
        Span::styled(format!(" {l} "), bold_text),
        Span::styled(format!("({v})"), if active { active_style } else { dimmed }),
    ]
}

fn footer_pipe(pipe_style: Style) -> Span<'static> {
    Span::styled(" \u{2502} ", pipe_style)
}

fn render_right_help(f: &mut Frame, area: Rect, dimmed: Style, bold_text: Style) {
    let right = Line::from(vec![
        Span::styled("?", dimmed),
        Span::styled(" Help ", bold_text),
    ]);
    let cols = Layout::horizontal([Constraint::Fill(1), Constraint::Length(FOOTER_HELP_WIDTH)])
        .split(area);
    f.render_widget(Paragraph::new(right), cols[1]);
}

/// The remote servers tip shown left of `? Help`.
fn remote_tip_line(p: &ThemePalette) -> Line<'static> {
    let dimmed = Style::default().fg(p.dimmed);
    let bold_text = Style::default().fg(p.text).add_modifier(Modifier::BOLD);
    let mut spans = vec![
        Span::styled("New: ", Style::default().fg(p.header)),
        Span::styled("remote servers", Style::default().fg(p.accent)),
        Span::raw("  "),
    ];
    spans.extend(footer_cmd("g", "Guide", dimmed, bold_text));
    spans.push(Span::raw("  "));
    spans.extend(footer_cmd("x", "Hide", dimmed, bold_text));
    spans.push(footer_pipe(Style::default().fg(p.border)));
    Line::from(spans)
}

fn render_pinned_footer(
    f: &mut Frame,
    area: Rect,
    items: &[Vec<Span<'static>>],
    dimmed: Style,
    bold_text: Style,
    pipe_style: Style,
) {
    let mut s: Vec<Span<'static>> = vec![Span::raw("  ")];
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            s.push(footer_pipe(pipe_style));
        }
        s.extend(item.iter().cloned());
    }

    let cols = Layout::horizontal([Constraint::Fill(1), Constraint::Length(FOOTER_HELP_WIDTH)])
        .split(area);
    f.render_widget(Paragraph::new(Line::from(s)), cols[0]);
    render_right_help(f, area, dimmed, bold_text);
}

/// Render the agents footer hints. With `with_tip`, the remote servers tip
/// takes the place of lower-priority hints when the footer has room for it.
/// Returns whether the tip was drawn.
fn render_agent_footer(
    f: &mut Frame,
    area: Rect,
    items: Vec<Vec<Span<'static>>>,
    with_tip: bool,
    p: &ThemePalette,
) -> bool {
    let dimmed = Style::default().fg(p.dimmed);
    let bold_text = Style::default().fg(p.text).add_modifier(Modifier::BOLD);
    let pipe_style = Style::default().fg(p.border);

    let widths: Vec<u16> = items
        .iter()
        .map(|item| item.iter().map(Span::width).sum::<usize>() as u16)
        .collect();
    let Some(layout) = with_tip.then(|| remote_tip_footer(area, &widths)).flatten() else {
        render_pinned_footer(f, area, &items, dimmed, bold_text, pipe_style);
        return false;
    };
    let kept: Vec<_> = items
        .into_iter()
        .zip(&layout.keep)
        .filter_map(|(item, keep)| keep.then_some(item))
        .collect();
    render_pinned_footer(f, area, &kept, dimmed, bold_text, pipe_style);
    f.render_widget(Paragraph::new(remote_tip_line(p)), layout.tip);
    true
}

/// Normal mode footer with right-pinned help. Returns whether the remote
/// servers tip was drawn.
/// Whether the selected agent ended its turn asking for approval.
fn selected_agent_awaits_approval(app: &App) -> bool {
    app.table_state
        .selected()
        .and_then(|selected| app.agents.get(selected))
        .is_some_and(|agent| {
            agent.status == Some(AgentStatus::Waiting) && agent.waiting_reason.is_some()
        })
}

fn render_footer_normal(f: &mut Frame, app: &App, area: Rect) -> bool {
    let p = &app.palette;

    let dimmed = Style::default().fg(p.dimmed);
    let bold_text = Style::default().fg(p.text).add_modifier(Modifier::BOLD);
    let active_style = Style::default().fg(p.info);

    let sort = app.sort_mode.label();
    let scope = app.scope_mode.label();
    let stale = if app.hide_stale { "hidden" } else { "shown" };
    let scope_active = scope != "all";
    let stale_active = stale == "hidden";

    let mut items: Vec<Vec<Span<'static>>> = vec![
        footer_cmd("i", "Input", dimmed, bold_text),
        footer_cmd("d", "Diff", dimmed, bold_text),
        footer_cmd("o", "PR", dimmed, bold_text),
        footer_cmd("1-9", "Jump", dimmed, bold_text),
        footer_toggle("s", "Sort", sort, true, dimmed, bold_text, active_style),
        footer_toggle(
            "F",
            "Scope",
            scope,
            scope_active,
            dimmed,
            bold_text,
            active_style,
        ),
        footer_toggle(
            "f",
            "Stale",
            stale,
            stale_active,
            dimmed,
            bold_text,
            active_style,
        ),
    ];
    if selected_agent_awaits_approval(app) {
        items.insert(1, footer_cmd("a", "Approve", dimmed, bold_text));
    }
    if !app.filter_text.is_empty() {
        items.push(footer_cmd("/", &app.filter_text, dimmed, bold_text));
    }
    items.push(footer_cmd("Tab", "Worktrees", dimmed, bold_text));
    items.push(footer_cmd("q", "Quit", dimmed, bold_text));

    render_agent_footer(f, area, items, app.show_remote_tip, p)
}

/// Worktree filter mode footer
fn render_worktree_footer_filter<'a>(app: &'a App) -> Paragraph<'a> {
    render_footer_filter_mode(app, app.worktree_filter_text.as_str())
}

/// Worktree normal mode footer
fn render_worktree_footer_normal(f: &mut Frame, app: &App, area: Rect) {
    let p = &app.palette;

    let dimmed = Style::default().fg(p.dimmed);
    let bold_text = Style::default().fg(p.text).add_modifier(Modifier::BOLD);
    let pipe_style = Style::default().fg(p.border);
    let active_style = Style::default().fg(p.accent);

    let sort = app.worktree_sort_mode.label();

    let mut items: Vec<Vec<Span<'static>>> = vec![
        footer_cmd("Enter", "Open", dimmed, bold_text),
        footer_cmd("a", "Add", dimmed, bold_text),
        footer_cmd("r", "Remove", dimmed, bold_text),
        footer_cmd("R", "Sweep", dimmed, bold_text),
        footer_cmd("c", "Close", dimmed, bold_text),
        footer_cmd("o", "PR", dimmed, bold_text),
        footer_cmd("1-9", "Jump", dimmed, bold_text),
        footer_toggle("s", "Sort", sort, true, dimmed, bold_text, active_style),
        footer_cmd("p", "Project", dimmed, bold_text),
    ];
    if !app.worktree_filter_text.is_empty() {
        items.push(footer_cmd(
            "/",
            &app.worktree_filter_text,
            dimmed,
            bold_text,
        ));
    }
    let next_tab = DashboardTab::Worktrees.next(app.has_usage_tab()).label();
    items.push(footer_cmd("Tab", next_tab, dimmed, bold_text));
    items.push(footer_cmd("q", "Quit", dimmed, bold_text));

    render_pinned_footer(f, area, &items, dimmed, bold_text, pipe_style);
}

fn render_usage_footer_normal(f: &mut Frame, app: &App, area: Rect) {
    let p = &app.palette;
    let dimmed = Style::default().fg(p.dimmed);
    let bold_text = Style::default().fg(p.text).add_modifier(Modifier::BOLD);
    let pipe_style = Style::default().fg(p.border);

    let items = vec![
        footer_cmd("j/k", "Scroll", dimmed, bold_text),
        footer_cmd("PgUp/PgDn", "Page", dimmed, bold_text),
        footer_cmd("r", "Refresh", dimmed, bold_text),
        footer_cmd("Tab", "Agents", dimmed, bold_text),
        footer_cmd("q", "Quit", dimmed, bold_text),
    ];

    render_pinned_footer(f, area, &items, dimmed, bold_text, pipe_style);
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::widgets::TableState;

    use super::*;
    use crate::config::{ThemeConfig, ThemeMode};

    fn pane(status: Option<AgentStatus>, reason: Option<&str>) -> AgentPane {
        AgentPane {
            label: None,
            session: String::new(),
            window_name: "w".to_string(),
            pane_id: "%1".to_string(),
            window_id: String::new(),
            window_index: None,
            path: std::path::PathBuf::from("/tmp"),
            pane_title: Some("title".to_string()),
            status,
            status_ts: None,
            activity_ts: None,
            updated_ts: None,
            window_cmd: None,
            agent_command: None,
            agent_kind: Some("claude".to_string()),
            prompt: None,
            waiting_reason: reason.map(str::to_string),
            remote: None,
        }
    }

    #[test]
    fn waiting_question_replaces_the_title_only_while_waiting() {
        let waiting = pane(Some(AgentStatus::Waiting), Some("ship it?"));
        assert_eq!(title_or_question("t".into(), &waiting), "ship it?");
        let done = pane(Some(AgentStatus::Done), Some("ship it?"));
        assert_eq!(title_or_question("t".into(), &done), "t");
        let dialog = pane(Some(AgentStatus::Waiting), None);
        assert_eq!(title_or_question("t".into(), &dialog), "t");
    }

    fn palette() -> ThemePalette {
        ThemePalette::from_config(&ThemeConfig::default(), ThemeMode::Dark)
    }

    fn row(palette: &ThemePalette) -> AgentRowData {
        AgentRowData {
            label: "developer".to_string(),
            jump_key: "1".to_string(),
            project: "proj".to_string(),
            worktree_display: "wt".to_string(),
            worktree_base: "wt".to_string(),
            worktree_suffix: String::new(),
            is_main: false,
            is_current: false,
            machine: "devbox".to_string(),
            git_spans: vec![("+1".to_string(), Style::default())],
            pr_spans: Some(vec![("#7".to_string(), Style::default())]),
            pr_title: "fix the dashboard".to_string(),
            pr_issues: "#308 #270".to_string(),
            window_index_label: "3".to_string(),
            status_spans: vec![("work".to_string(), Style::default())],
            duration_line: format::elapsed_time_line("00:42".to_string(), Some(42), palette),
            title: "the title".to_string(),
            prompt: String::new(),
        }
    }

    fn render_header_row(width: u16, active: DashboardTab, has_usage: bool) -> String {
        let palette = palette();
        let mut terminal = Terminal::new(TestBackend::new(width, 1)).unwrap();
        terminal
            .draw(|f| {
                let spans = tab_header_spans(active, has_usage, &palette);
                f.render_widget(Paragraph::new(Line::from(spans)), f.area());
            })
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..width).map(|x| buffer[(x, 0)].symbol()).collect()
    }

    #[test]
    fn tab_header_renders_only_tabs_with_and_without_usage() {
        let without = render_header_row(60, DashboardTab::Agents, false);
        assert_eq!(without, format!("  Agents \u{2502} Worktrees{:40}", ""));

        let with = render_header_row(60, DashboardTab::Usage, true);
        assert_eq!(
            with,
            format!("  Agents \u{2502} Worktrees \u{2502} Usage{:32}", "")
        );
    }

    #[test]
    fn usage_view_renders_output_error_banner_and_scroll() {
        let palette = palette();
        let mut usage = UsageState::default();
        usage.apply_result(Ok(
            "\x1b[32mLine 1\x1b[0m\nLine 2\nLine 3\nLine 4\nLine 5".to_string()
        ));
        usage.apply_result(Err("timed out after 10s".to_string()));
        usage.scroll = 1;

        let mut terminal = Terminal::new(TestBackend::new(60, 6)).unwrap();
        terminal
            .draw(|f| render_usage_view(f, &mut usage, "toktop quota", 0, &palette, f.area()))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let rendered: Vec<String> = (0..6)
            .map(|y| (0..60).map(|x| buffer[(x, y)].symbol()).collect())
            .collect();

        assert!(rendered[0].contains("Usage"), "{rendered:?}");
        assert!(rendered[0].contains("updated"), "{rendered:?}");
        assert!(
            rendered[1].contains("Last refresh failed: timed out after 10s"),
            "{rendered:?}"
        );
        assert!(rendered[2].contains("Line 2"), "{rendered:?}");
        assert!(rendered[3].contains("Line 3"), "{rendered:?}");
        assert!(rendered[4].contains("Line 4"), "{rendered:?}");
        assert!(rendered[5].contains("2-4/5"), "{rendered:?}");
    }

    /// Render the agents table and return one line of the output buffer.
    fn render_line(columns: &[AgentColumn], line: u16) -> String {
        let palette = palette();
        let table = build_agent_table(
            columns,
            vec![row(&palette)],
            AgentColumnWidths {
                label: 10,
                project: 8,
                worktree: 9,
                machine: 8,
                git: 6,
                pr: 5,
                pr_title: 20,
                pr_issues: 12,
                title: 12,
                prompt: 6,
            },
            format::ResourceHeaderState {
                palette: &palette,
                spinner_frame: 0,
                git_fetching: false,
                pr_fetching: false,
            },
        );

        let width = 80u16;
        let mut terminal = Terminal::new(TestBackend::new(width, 4)).unwrap();
        terminal
            .draw(|f| f.render_stateful_widget(table, f.area(), &mut TableState::default()))
            .unwrap();

        let buffer = terminal.backend().buffer();
        (0..width)
            .map(|x| buffer[(x, line)].symbol())
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    /// Render the agents footer, offering the remote servers tip when `tip`
    /// is set, and return its text and whether the tip was drawn.
    fn render_agents_footer(width: u16, tip: bool) -> (String, bool) {
        let p = palette();
        let dimmed = Style::default().fg(p.dimmed);
        let bold = Style::default().fg(p.text).add_modifier(Modifier::BOLD);
        let items = vec![
            footer_cmd("i", "Input", dimmed, bold),
            footer_cmd("d", "Diff", dimmed, bold),
            footer_cmd("o", "PR", dimmed, bold),
            footer_cmd("1-9", "Jump", dimmed, bold),
            footer_toggle("s", "Sort", "priority", true, dimmed, bold, dimmed),
            footer_toggle("F", "Scope", "all", false, dimmed, bold, dimmed),
            footer_toggle("f", "Stale", "shown", false, dimmed, bold, dimmed),
            footer_cmd("Tab", "Worktrees", dimmed, bold),
            footer_cmd("q", "Quit", dimmed, bold),
        ];
        let mut drawn = false;
        let mut terminal = Terminal::new(TestBackend::new(width, 1)).unwrap();
        terminal
            .draw(|f| drawn = render_agent_footer(f, f.area(), items, tip, &p))
            .unwrap();
        let buffer = terminal.backend().buffer();
        ((0..width).map(|x| buffer[(x, 0)].symbol()).collect(), drawn)
    }

    #[test]
    fn remote_tip_columns_match_its_text() {
        use super::super::super::layout::{
            REMOTE_TIP_GUIDE_COLUMNS, REMOTE_TIP_HIDE_COLUMNS, REMOTE_TIP_WIDTH,
        };
        let line = remote_tip_line(&palette());
        assert_eq!(line.width() as u16, REMOTE_TIP_WIDTH);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        let columns = |range: std::ops::Range<u16>| {
            text.chars()
                .skip(range.start as usize)
                .take(range.len())
                .collect::<String>()
        };
        assert_eq!(columns(REMOTE_TIP_GUIDE_COLUMNS), "remote servers  g Guide");
        assert_eq!(columns(REMOTE_TIP_HIDE_COLUMNS), "x Hide");
    }

    const TIP: &str = "New: remote servers  g Guide  x Hide │ ? Help ";

    #[test]
    fn remote_tip_renders_between_hints_and_help() {
        let (line, drawn) = render_agents_footer(170, true);
        assert!(drawn);
        assert!(
            line.contains("f Stale (shown) │ Tab Worktrees │ q Quit"),
            "{line:?}"
        );
        assert!(line.ends_with(TIP), "{line:?}");
    }

    #[test]
    fn remote_tip_replaces_low_priority_hints_at_ordinary_widths() {
        let (line, drawn) = render_agents_footer(120, true);
        assert!(drawn);
        assert!(
            line.starts_with("  i Input │ d Diff │ o PR │ 1-9 Jump │ Tab Worktrees │ q Quit "),
            "{line:?}"
        );
        assert!(!line.contains("Sort"), "{line:?}");
        assert!(line.ends_with(TIP), "{line:?}");

        let (line, drawn) = render_agents_footer(80, true);
        assert!(drawn);
        assert_eq!(line, format!("  Tab Worktrees │ q Quit{:10}{TIP}", ""));
    }

    #[test]
    fn very_narrow_footers_omit_the_tip_and_keep_their_hints() {
        let (line, drawn) = render_agents_footer(50, true);
        assert!(!drawn);
        assert!(!line.contains("remote servers"), "{line:?}");
        assert!(line.starts_with("  i Input │ d Diff"), "{line:?}");
        assert_eq!(line, render_agents_footer(50, false).0);
    }

    #[test]
    fn footer_without_the_tip_is_unchanged() {
        let (line, drawn) = render_agents_footer(170, false);
        assert!(!drawn);
        assert!(!line.contains("remote servers"), "{line:?}");
        assert!(
            line.contains("f Stale (shown) │ Tab Worktrees │ q Quit"),
            "{line:?}"
        );
    }

    fn widths() -> AgentColumnWidths {
        AgentColumnWidths {
            label: 8,
            project: 8,
            worktree: 9,
            machine: 8,
            git: 6,
            pr: 5,
            pr_title: 20,
            pr_issues: 12,
            title: 12,
            prompt: 60,
        }
    }

    /// Render the agents table with the first row selected, after cutting
    /// prompts to their column, and return the first row's line.
    fn render_prompt_row(columns: &[AgentColumn], prompt: &str, width: u16) -> String {
        let palette = palette();
        let mut data = row(&palette);
        data.prompt = prompt.to_string();
        let mut rows = vec![data];
        truncate_prompts(&mut rows, columns, &widths(), width);
        let table = build_agent_table(
            columns,
            rows,
            widths(),
            format::ResourceHeaderState {
                palette: &palette,
                spinner_frame: 0,
                git_fetching: false,
                pr_fetching: false,
            },
        );

        let mut state = TableState::default();
        state.select(Some(0));
        let mut terminal = Terminal::new(TestBackend::new(width, 3)).unwrap();
        terminal
            .draw(|f| f.render_stateful_widget(table, f.area(), &mut state))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..width)
            .map(|x| buffer[(x, 1)].symbol())
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    #[test]
    fn trailing_prompt_is_cut_to_the_remaining_width_with_an_ellipsis() {
        let columns = [AgentColumn::Worktree, AgentColumn::Prompt];
        let line = render_prompt_row(&columns, "修正してください the dashboard layout bug", 30);
        // A visible ellipsis proves the cut text fit: the table clips
        // overflowing cells silently. Wide characters read back from the
        // buffer with a blank continuation cell.
        assert!(line.ends_with('…'), "{line:?}");
        assert!(line.contains("修 正"), "{line:?}");

        let short = render_prompt_row(&columns, "fix it", 30);
        assert!(short.ends_with("fix it"), "{short:?}");
    }

    #[test]
    fn inner_prompt_is_cut_to_its_content_width() {
        let columns = [AgentColumn::Prompt, AgentColumn::Status];
        let line = render_prompt_row(&columns, &"word ".repeat(30), 100);
        assert!(line.contains("…"), "{line:?}");
        assert!(line.trim_end().ends_with("work"), "{line:?}");
    }

    /// Reordered list, including the `#` jump key away from its usual place.
    const REORDERED: [AgentColumn; 4] = [
        AgentColumn::Title,
        AgentColumn::Status,
        AgentColumn::Number,
        AgentColumn::Project,
    ];

    /// Default columns while every agent is local and has GitHub status.
    fn local_default_columns() -> Vec<AgentColumn> {
        visible_columns(&crate::config::DEFAULT_AGENT_COLUMNS, true, false, false)
    }

    #[test]
    fn agents_table_header_follows_column_order() {
        assert_eq!(
            render_line(&local_default_columns(), 0),
            "#  Project  Worktree  Git    PR    Status   Time       Title"
        );
        assert_eq!(
            render_line(&REORDERED, 0),
            "Title        Status   #  Project"
        );
    }

    #[test]
    fn agents_table_rows_follow_column_order() {
        assert_eq!(
            render_line(&local_default_columns(), 1),
            "1  proj     wt        +1     #7    work     00:42      the title"
        );
        assert_eq!(render_line(&REORDERED, 1), "the title    work     1  proj");
    }

    #[test]
    fn agents_table_omits_unlisted_columns() {
        assert_eq!(
            render_line(&[AgentColumn::Worktree, AgentColumn::Title], 0),
            "Worktree  Title"
        );
        assert_eq!(
            render_line(&[AgentColumn::Worktree, AgentColumn::Title], 1),
            "wt        the title"
        );
    }

    #[test]
    fn agents_table_renders_opt_in_pr_metadata_without_pr_status() {
        assert_eq!(
            render_line(&[AgentColumn::PrTitle, AgentColumn::PrIssues], 0),
            "PR Title             PR Issues"
        );
        assert_eq!(
            render_line(&[AgentColumn::PrTitle, AgentColumn::PrIssues], 1),
            "fix the dashboard    #308 #270"
        );
    }

    #[test]
    fn agents_table_renders_window_index_column() {
        assert_eq!(
            render_line(&[AgentColumn::Window, AgentColumn::Worktree], 0),
            "Win  Worktree"
        );
        assert_eq!(
            render_line(&[AgentColumn::Window, AgentColumn::Worktree], 1),
            "3    wt"
        );
    }

    #[test]
    fn agents_table_keeps_columns_after_a_title_contiguous() {
        // A Fill title would push Status and Project to the right edge
        assert_eq!(
            render_line(&[AgentColumn::Title, AgentColumn::Status], 0),
            "Title        Status"
        );
        assert_eq!(
            render_line(&[AgentColumn::Title, AgentColumn::Status], 1),
            "the title    work"
        );
    }

    #[test]
    fn label_column_hidden_until_an_agent_has_a_label() {
        let configured = crate::config::DEFAULT_AGENT_COLUMNS;
        assert!(!visible_columns(&configured, true, false, false).contains(&AgentColumn::Label));
        assert!(visible_columns(&configured, true, false, true).contains(&AgentColumn::Label));
    }

    #[test]
    fn agents_table_shows_label_after_status() {
        let columns = visible_columns(&crate::config::DEFAULT_AGENT_COLUMNS, true, false, true);
        assert_eq!(
            render_line(&columns, 0),
            "#  Project  Worktree  Git    PR    Status   Label      Time       Title"
        );
        assert_eq!(
            render_line(&columns, 1),
            "1  proj     wt        +1     #7    work     developer  00:42      the title"
        );
    }

    #[test]
    fn agents_table_shows_machine_beside_worktree_by_default() {
        let columns = visible_columns(&crate::config::DEFAULT_AGENT_COLUMNS, true, true, false);
        assert_eq!(
            render_line(&columns, 0),
            "#  Project  Worktree  Machine  Git    PR    Status   Time       Title"
        );
        assert_eq!(
            render_line(&columns, 1),
            "1  proj     wt        devbox   +1     #7    work     00:42      the title"
        );
    }

    #[test]
    fn pr_column_hidden_until_an_agent_has_github_status() {
        assert_eq!(
            visible_columns(
                &[AgentColumn::Worktree, AgentColumn::Pr],
                false,
                true,
                false
            ),
            vec![AgentColumn::Worktree]
        );
        assert_eq!(
            visible_columns(&[AgentColumn::Worktree, AgentColumn::Pr], true, true, false),
            vec![AgentColumn::Worktree, AgentColumn::Pr]
        );
    }

    #[test]
    fn machine_column_hidden_until_an_agent_is_remote() {
        let configured = [AgentColumn::Worktree, AgentColumn::Machine];
        assert_eq!(
            visible_columns(&configured, true, false, false),
            vec![AgentColumn::Worktree]
        );
        assert_eq!(
            visible_columns(&configured, true, true, false),
            vec![AgentColumn::Worktree, AgentColumn::Machine]
        );
        // Leaving machine out of the configured list keeps it hidden.
        assert_eq!(
            visible_columns(&[AgentColumn::Worktree], true, true, false),
            vec![AgentColumn::Worktree]
        );
    }

    #[test]
    fn hiding_conditional_columns_never_empties_the_table() {
        assert_eq!(
            visible_columns(&[AgentColumn::Pr], false, false, false),
            vec![AgentColumn::Pr]
        );
        assert_eq!(
            visible_columns(&[AgentColumn::Machine], false, false, false),
            vec![AgentColumn::Machine]
        );
    }
}
