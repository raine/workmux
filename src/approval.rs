//! Detect agents that end a turn by asking the human for approval.
//!
//! The Stop hook records `done` when a turn ends. With `approval.patterns`
//! configured, a last message whose closing lines match one of them is
//! recorded as `waiting` instead, with the matched line as the reason.

use regex::Regex;
use std::sync::OnceLock;
use tracing::warn;

/// Closing lines of a message that are checked, counted from the bottom.
const SCAN_LINES: usize = 12;

/// Longest stored reason, in characters.
const MAX_REASON_CHARS: usize = 200;

/// Leading glyphs that agents put before a message.
const MESSAGE_MARKERS: [char; 3] = ['⏺', '●', '✦'];

/// Compile `patterns`, skipping any that is not a valid regex.
pub fn compile(patterns: &[String]) -> Vec<Regex> {
    patterns
        .iter()
        .filter_map(|pattern| match Regex::new(pattern) {
            Ok(regex) => Some(regex),
            Err(error) => {
                warn!(%pattern, %error, "ignoring invalid approval pattern");
                None
            }
        })
        .collect()
}

/// The reason to record when a turn ends, or `None` for a plain `done`.
///
/// `hook_message` is the last assistant message from the hook payload. When it
/// is missing or blank, `capture` supplies the pane's text instead. Nothing is
/// captured when no pattern is configured.
pub fn decide_turn_end(
    patterns: &[String],
    hook_message: Option<&str>,
    capture: impl FnOnce() -> Option<String>,
) -> Option<String> {
    let regexes = compile(patterns);
    if regexes.is_empty() {
        return None;
    }
    match hook_message.filter(|message| !message.trim().is_empty()) {
        Some(message) => find_reason(message, &regexes),
        None => find_reason(&strip_input_box(&capture()?), &regexes),
    }
}

/// The first matching line among the last non-empty lines of `text`, from the
/// bottom up, normalised for display.
pub fn find_reason(text: &str, regexes: &[Regex]) -> Option<String> {
    text.lines()
        .map(|line| clean_line(&strip_ansi(line)))
        .filter(|line| !line.is_empty())
        .rev()
        .take(SCAN_LINES)
        .find(|line| regexes.iter().any(|regex| regex.is_match(line)))
        .map(|line| truncate(&line))
}

fn clean_line(line: &str) -> String {
    let line: String = line.chars().filter(|c| !c.is_control()).collect();
    let line = line.trim();
    let line = line.strip_prefix(MESSAGE_MARKERS).unwrap_or(line);
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_ansi(text: &str) -> String {
    static OSC_SEQUENCE: OnceLock<Regex> = OnceLock::new();
    let osc_sequence = OSC_SEQUENCE.get_or_init(|| {
        Regex::new(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)")
            .expect("static OSC sequence regex is valid")
    });
    let without_osc = osc_sequence.replace_all(text, "");
    console::strip_ansi_codes(&without_osc).into_owned()
}

fn truncate(line: &str) -> String {
    if line.chars().count() <= MAX_REASON_CHARS {
        return line.to_string();
    }
    let mut cut: String = line.chars().take(MAX_REASON_CHARS - 1).collect();
    cut.push('…');
    cut
}

/// Drop the agent's input box and everything below it: the last horizontal
/// rule that is followed by a prompt line.
pub fn strip_input_box(capture: &str) -> String {
    let capture = strip_ansi(capture);
    let lines: Vec<&str> = capture.lines().collect();
    let cut = (0..lines.len())
        .rev()
        .find(|&i| is_rule(lines[i]) && next_is_prompt(&lines[i + 1..]))
        .or_else(|| opencode_box_start(&lines))
        .unwrap_or(lines.len());
    lines[..cut].join("\n")
}

fn opencode_box_start(lines: &[&str]) -> Option<usize> {
    let rule_index = (0..lines.len())
        .rev()
        .find(|&i| lines[i].trim().starts_with("╹▀▀▀"))?;
    lines[..rule_index]
        .iter()
        .position(|line| line.trim().starts_with('┃'))
}

fn is_rule(line: &str) -> bool {
    let line = line.trim();
    line.chars().count() >= 3 && line.chars().all(|c| matches!(c, '─' | '━' | '═' | '-'))
}

fn next_is_prompt(rest: &[&str]) -> bool {
    rest.iter()
        .map(|line| line.trim())
        .find(|line| !line.is_empty())
        .is_some_and(|line| line.starts_with(['❯', '>', '›']))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marker() -> Vec<String> {
        vec!["^⏸ Approval needed:".to_string()]
    }

    #[test]
    fn no_patterns_never_captures() {
        let reason = decide_turn_end(&[], Some("⏸ Approval needed: ok?"), || {
            panic!("must not capture")
        });
        assert_eq!(reason, None);
    }

    #[test]
    fn invalid_patterns_are_skipped() {
        let patterns = vec!["(".to_string(), "^ok$".to_string()];
        assert_eq!(compile(&patterns).len(), 1);
        assert_eq!(
            decide_turn_end(&["(".to_string()], Some("x"), || None),
            None
        );
    }

    #[test]
    fn hook_message_marker_matches() {
        let message = "Plan below.\n\n⏸ Approval needed:   ship it?\n";
        let reason = decide_turn_end(&marker(), Some(message), || None);
        assert_eq!(reason.as_deref(), Some("⏸ Approval needed: ship it?"));
    }

    #[test]
    fn plain_message_stays_done() {
        assert_eq!(decide_turn_end(&marker(), Some("All done."), || None), None);
    }

    #[test]
    fn marker_far_above_the_end_is_ignored() {
        let mut message = String::from("⏸ Approval needed: old?\n");
        for i in 0..20 {
            message.push_str(&format!("line {i}\n"));
        }
        assert_eq!(decide_turn_end(&marker(), Some(&message), || None), None);
    }

    #[test]
    fn free_form_pattern_matches() {
        let patterns = vec!["(?i)shall I proceed\\?$".to_string()];
        let reason = decide_turn_end(&patterns, Some("Done.\nShall I proceed?"), || None);
        assert_eq!(reason.as_deref(), Some("Shall I proceed?"));
    }

    #[test]
    fn osc_sequences_do_not_break_approval_matching() {
        let patterns = vec![r"\?\s*$".to_string()];
        let message = "\x1b]0;title\x07Shall I proceed?\x1b]0;\x07";
        assert_eq!(
            decide_turn_end(&patterns, Some(message), || None),
            Some("Shall I proceed?".to_string())
        );
    }

    #[test]
    fn blank_hook_message_falls_back_to_capture() {
        let capture = "⏺ ⏸ Approval needed: test?\n\n────────\n❯ \n────────\n  ? for shortcuts\n";
        let reason = decide_turn_end(&marker(), Some("  "), || Some(capture.to_string()));
        assert_eq!(reason.as_deref(), Some("⏸ Approval needed: test?"));
    }

    #[test]
    fn opencode_capture_matches_colored_question_before_input_box() {
        let question = "\x1b[38;2;238;238;238mbranch, ... after re-review?\x1b[38;2;255;255;255m";
        let capture = format!(
            "{question}\n\n▣  Build · GLM-5.4 · 6m 15s\n\
             ┃ Type a message\n┃\n┃\n┃\n┃\n┃\n┃\n┃\n┃\n┃\n┃\n\
             ╹▀▀▀▀▀▀▀▀▀▀▀\n~/repo/path\n"
        );
        let patterns = vec![r"\?\s*$".to_string()];

        assert_eq!(
            decide_turn_end(&patterns, None, || Some(capture)),
            Some("branch, ... after re-review?".to_string())
        );
    }

    #[test]
    fn capture_failure_is_done() {
        assert_eq!(decide_turn_end(&marker(), None, || None), None);
    }

    #[test]
    fn input_box_text_is_not_scanned() {
        let capture = "answer\n────────\n❯ ⏸ Approval needed: typed by human\n────────\n  footer";
        assert_eq!(strip_input_box(capture), "answer");
        assert_eq!(
            decide_turn_end(&marker(), None, || Some(capture.to_string())),
            None
        );
    }

    #[test]
    fn rules_without_a_prompt_are_kept() {
        let capture = "a\n────────\nb";
        assert_eq!(strip_input_box(capture), capture);
    }

    #[test]
    fn long_reason_is_truncated() {
        let message = format!("⏸ Approval needed: {}", "x".repeat(400));
        let reason = decide_turn_end(&marker(), Some(&message), || None).unwrap();
        assert_eq!(reason.chars().count(), MAX_REASON_CHARS);
        assert!(reason.ends_with('…'));
    }
}
