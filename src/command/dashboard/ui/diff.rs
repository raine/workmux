//! Diff view rendering (normal diff, patch mode, file list).

use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, List, ListItem, Paragraph},
};

use super::super::actions::Action;
use super::super::diff::DiffView;
use super::super::footer::{diff_footer_hints, footer_line};
use super::super::layout::diff_view_areas;
use super::theme::ThemePalette;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Render the diff view (replaces the entire dashboard).
pub fn render_diff_view(f: &mut Frame, diff: &mut DiffView, palette: &ThemePalette) {
    let has_files = !diff.file_list.is_empty();
    let (diff_area, footer_area, file_list_area) = diff_view_areas(f.area(), has_files);

    // Update viewport height for scroll calculations (subtract 2 for borders)
    diff.viewport_height = diff_area.height.saturating_sub(2);

    if diff.patch_mode {
        // Patch mode with optional file list sidebar
        render_patch_mode(f, diff, diff_area, footer_area, palette);
        if let Some(file_area) = file_list_area {
            render_file_list(f, diff, file_area, palette);
        }
    } else {
        // Normal diff mode with optional file list
        render_normal_diff(f, diff, diff_area, footer_area, palette);
        if let Some(file_area) = file_list_area {
            render_file_list(f, diff, file_area, palette);
        }
    }
}

/// Determine which file is currently visible based on scroll position or current hunk.
fn get_current_file_index(diff: &DiffView) -> Option<usize> {
    if diff.file_list.is_empty() {
        return None;
    }

    // In patch mode, use the current hunk's filename
    if diff.patch_mode && !diff.hunks.is_empty() {
        let current_filename = &diff.hunks[diff.current_hunk].filename;
        return diff
            .file_list
            .iter()
            .position(|f| &f.filename == current_filename);
    }

    // Find the last file whose start_line is <= current scroll position
    let mut current_idx = 0;
    for (idx, file) in diff.file_list.iter().enumerate() {
        if file.start_line <= diff.scroll {
            current_idx = idx;
        } else {
            break;
        }
    }
    Some(current_idx)
}

/// Render the file list sidebar (full paths, directory dimmed, left-truncate if needed).
fn render_file_list(f: &mut Frame, diff: &DiffView, area: Rect, palette: &ThemePalette) {
    let current_file_idx = get_current_file_index(diff);

    let block = Block::bordered()
        .title(format!(" Files ({}) ", diff.file_list.len()))
        .title_style(Style::default().fg(palette.header))
        .border_style(Style::default().fg(palette.dimmed));

    // Calculate available width (subtract borders)
    let inner_width = area.width.saturating_sub(2) as usize;

    let mut items: Vec<ListItem> = Vec::new();

    for (idx, file) in diff.file_list.iter().enumerate() {
        let is_current = current_file_idx == Some(idx);

        // Determine status indicator
        let (status_char, status_color) = if file.is_new {
            ("A", palette.success)
        } else if file.lines_added == 0 && file.lines_removed > 0 {
            ("D", palette.danger)
        } else {
            ("M", palette.warning)
        };

        // Format stats
        let stats = match (file.lines_added, file.lines_removed) {
            (0, 0) => String::new(),
            (a, 0) => format!("+{}", a),
            (0, r) => format!("-{}", r),
            (a, r) => format!("+{} -{}", a, r),
        };

        // Calculate space for path: inner_width - status(2) - stats - min_padding(1)
        let stats_width = if stats.is_empty() { 0 } else { stats.len() + 1 };
        let path_max_width = inner_width.saturating_sub(2 + stats_width);

        // Split into directory and basename
        let (dir, basename) = match file.filename.rsplit_once('/') {
            Some((d, b)) => (Some(d), b),
            None => (None, file.filename.as_str()),
        };

        // Truncate path from left if needed
        let full_path_width = file.filename.width();
        let (display_dir, display_basename) = if full_path_width > path_max_width {
            // Need to truncate - prioritize showing basename
            let basename_width = basename.width();
            if basename_width >= path_max_width {
                // Even basename doesn't fit, truncate it
                let target_width = path_max_width.saturating_sub(3); // "..." width
                let mut truncated = String::new();
                let mut width = 0;
                for c in basename.chars().rev() {
                    let cw = UnicodeWidthChar::width(c).unwrap_or(1);
                    if width + cw > target_width {
                        break;
                    }
                    truncated.push(c);
                    width += cw;
                }
                let truncated: String = truncated.chars().rev().collect();
                (None, format!("...{}", truncated))
            } else {
                // Truncate directory, keep full basename
                let dir_target_width = path_max_width.saturating_sub(3 + 1 + basename_width);
                match dir {
                    Some(d) if dir_target_width > 0 => {
                        let mut truncated = String::new();
                        let mut width = 0;
                        for c in d.chars().rev() {
                            let cw = UnicodeWidthChar::width(c).unwrap_or(1);
                            if width + cw > dir_target_width {
                                break;
                            }
                            truncated.push(c);
                            width += cw;
                        }
                        let truncated: String = truncated.chars().rev().collect();
                        (Some(format!("...{}", truncated)), basename.to_string())
                    }
                    Some(_) => (Some("...".to_string()), basename.to_string()),
                    None => (None, basename.to_string()),
                }
            }
        } else {
            (dir.map(|d| d.to_string()), basename.to_string())
        };

        // Calculate displayed path length
        let path_len = match &display_dir {
            Some(d) => d.width() + 1 + display_basename.width(), // dir/ + basename
            None => display_basename.width(),
        };

        // Calculate padding to right-align stats (minimum 1 space)
        // Total used: status(2) + path_len + padding + stats
        let padding = inner_width
            .saturating_sub(2) // status char + space
            .saturating_sub(path_len)
            .saturating_sub(stats.len())
            .max(1);

        // Build spans
        let mut spans = vec![Span::styled(
            format!("{} ", status_char),
            Style::default().fg(status_color),
        )];

        // Path with directory dimmed
        let basename_style = if is_current {
            Style::default()
                .fg(palette.text)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };

        if let Some(d) = display_dir {
            spans.push(Span::styled(
                format!("{}/", d),
                Style::default().fg(palette.dimmed),
            ));
        }
        spans.push(Span::styled(display_basename, basename_style));

        // Padding + stats (right-aligned)
        if !stats.is_empty() {
            spans.push(Span::raw(" ".repeat(padding)));
            // Color the stats
            if file.lines_added > 0 && file.lines_removed > 0 {
                spans.push(Span::styled(
                    format!("+{}", file.lines_added),
                    Style::default().fg(palette.success),
                ));
                spans.push(Span::styled(
                    format!(" -{}", file.lines_removed),
                    Style::default().fg(palette.danger),
                ));
            } else if file.lines_added > 0 {
                spans.push(Span::styled(stats, Style::default().fg(palette.success)));
            } else {
                spans.push(Span::styled(stats, Style::default().fg(palette.danger)));
            }
        }

        items.push(ListItem::new(Line::from(spans)));
    }

    let list = List::new(items).block(block);

    f.render_widget(list, area);
}

/// Render normal diff view (full diff with scroll).
fn render_normal_diff(
    f: &mut Frame,
    diff: &DiffView,
    content_area: Rect,
    footer_area: Rect,
    palette: &ThemePalette,
) {
    // Create block with title including diff stats
    let title = Line::from(vec![
        Span::styled(
            format!(" {} ", diff.title),
            Style::default()
                .fg(palette.header)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("+{}", diff.lines_added),
            Style::default().fg(palette.success),
        ),
        Span::raw(" "),
        Span::styled(
            format!("-{}", diff.lines_removed),
            Style::default().fg(palette.danger),
        ),
        Span::raw(" "),
    ]);
    let block = Block::bordered()
        .title(title)
        .border_style(Style::default().fg(palette.border));

    // Calculate inner area (content area minus borders)
    let inner_height = content_area.height.saturating_sub(2) as usize;

    // Virtualize: slice only the visible lines from cached parsed_lines
    let max_start = diff.parsed_lines.len().saturating_sub(1);
    let start = diff.scroll.min(max_start);
    let end = (start + inner_height).min(diff.parsed_lines.len());
    let visible_lines: Vec<Line> = diff.parsed_lines[start..end].to_vec();
    let text = Text::from(visible_lines);

    // Render without scroll offset (already sliced to visible portion)
    let paragraph = Paragraph::new(text).block(block);

    f.render_widget(paragraph, content_area);

    let footer = Paragraph::new(Line::from(diff_footer_spans(diff, palette)));
    f.render_widget(footer, footer_area);
}

/// The key hints of the diff footer in its current mode.
fn diff_footer_spans(diff: &DiffView, palette: &ThemePalette) -> Vec<Span<'static>> {
    let dimmed = Style::default().fg(palette.dimmed);
    let bold_text = Style::default()
        .fg(palette.text)
        .add_modifier(Modifier::BOLD);
    let items = diff_footer_hints(diff).into_iter().map(|hint| {
        let mut spans = hint.spans(dimmed, bold_text, bold_text);
        if hint.action == Some(Action::ToggleDiffType) {
            // Highlight the shown diff type within the hint's label.
            let shown = Style::default().fg(palette.success);
            let (wip, review) = if diff.is_branch_diff {
                (dimmed, shown)
            } else {
                (shown, dimmed)
            };
            spans.truncate(1);
            spans.extend([
                Span::raw(" "),
                Span::styled("WIP", wip),
                Span::styled(" | ", dimmed),
                Span::styled("review", review),
            ]);
        }
        spans
    });
    footer_line(items, Style::default().fg(palette.border))
}

/// Render patch mode (hunk-by-hunk staging like git add -p).
fn render_patch_mode(
    f: &mut Frame,
    diff: &DiffView,
    content_area: Rect,
    footer_area: Rect,
    palette: &ThemePalette,
) {
    let hunk = &diff.hunks[diff.current_hunk];

    // Title shows filename and hunk progress
    let title = Line::from(vec![
        Span::styled(
            " PATCH ",
            Style::default()
                .fg(palette.current_row_bg)
                .bg(palette.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            &hunk.filename,
            Style::default()
                .fg(palette.header)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            format!(
                "[{}/{}]",
                diff.hunks_processed + diff.current_hunk + 1,
                diff.hunks_total
            ),
            Style::default().fg(palette.keycap),
        ),
        Span::raw(" "),
        Span::styled(
            format!("+{}", hunk.lines_added),
            Style::default().fg(palette.success),
        ),
        Span::raw(" "),
        Span::styled(
            format!("-{}", hunk.lines_removed),
            Style::default().fg(palette.danger),
        ),
        Span::raw(" "),
    ]);

    let block = Block::bordered()
        .title(title)
        .border_style(Style::default().fg(palette.accent));

    // Calculate inner area (content area minus borders)
    let inner_height = content_area.height.saturating_sub(2) as usize;

    // Virtualize: slice only the visible lines from cached parsed_lines
    let max_start = hunk.parsed_lines.len().saturating_sub(1);
    let start = diff.scroll.min(max_start);
    let end = (start + inner_height).min(hunk.parsed_lines.len());
    let visible_lines: Vec<Line> = hunk.parsed_lines[start..end].to_vec();
    let text = Text::from(visible_lines);

    // Render without scroll offset (already sliced to visible portion)
    let paragraph = Paragraph::new(text).block(block);

    f.render_widget(paragraph, content_area);

    // Comment hints stay fixed on the left, with the input to their right.
    let mut spans = diff_footer_spans(diff, palette);
    if let Some(ref input) = diff.comment_input {
        let cursor = Span::styled("|", Style::default().fg(palette.text));
        spans.push(Span::raw("  "));
        spans.push(Span::styled(
            "\u{2502} ",
            Style::default().fg(palette.border),
        ));
        if input.is_empty() {
            spans.push(cursor);
            spans.push(Span::styled(
                "Type your comment...",
                Style::default().fg(palette.dimmed),
            ));
        } else {
            spans.push(Span::raw(input));
            spans.push(cursor);
        }
    }
    f.render_widget(Paragraph::new(Line::from(spans)), footer_area);
}
