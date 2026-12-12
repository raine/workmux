use std::io::Read;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ratatui::text::Line;

use super::App;
use super::types::AppEvent;
use crate::command::dashboard::ansi::{parse_ansi_to_lines, strip_ansi_escapes};

const MAX_OUTPUT_BYTES: u64 = 256 * 1024;
const MAX_STDERR_BYTES: u64 = 4 * 1024;
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Default)]
pub struct UsageState {
    pub parsed_lines: Vec<Line<'static>>,
    pub has_output: bool,
    pub last_updated: Option<(String, Instant)>,
    pub last_error: Option<String>,
    pub scroll: usize,
    pub viewport_height: u16,
    last_run: Option<Instant>,
    is_running: Arc<AtomicBool>,
}

impl UsageState {
    pub fn is_running(&self) -> bool {
        self.is_running.load(Ordering::Relaxed)
    }

    pub fn apply_result(&mut self, result: Result<String, String>) {
        match result {
            Ok(output) => {
                self.parsed_lines = parse_ansi_to_lines(&output);
                self.has_output = true;
                self.last_updated = Some((format_local_hhmmss(SystemTime::now()), Instant::now()));
                self.last_error = None;
                self.scroll = self.scroll.min(self.max_scroll());
            }
            Err(err) => {
                self.last_error = Some(err);
            }
        }
    }

    pub fn max_scroll(&self) -> usize {
        self.parsed_lines
            .len()
            .saturating_sub(self.viewport_height as usize)
    }

    pub fn scroll_up(&mut self, lines: usize) {
        self.scroll = self.scroll.saturating_sub(lines);
    }

    pub fn scroll_down(&mut self, lines: usize) {
        self.scroll = self.scroll.saturating_add(lines).min(self.max_scroll());
    }

    pub fn scroll_by(&mut self, down: bool, lines: usize) {
        if down {
            self.scroll_down(lines);
        } else {
            self.scroll_up(lines);
        }
    }

    pub fn scroll_page_up(&mut self) {
        let page = (self.viewport_height as usize).max(1);
        self.scroll_up(page);
    }

    pub fn scroll_page_down(&mut self) {
        let page = (self.viewport_height as usize).max(1);
        self.scroll_down(page);
    }

    fn is_due(&self, interval: Duration) -> bool {
        self.last_run.is_none_or(|t| t.elapsed() >= interval)
    }
}

pub(in crate::command::dashboard) fn format_elapsed_since(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 5 {
        "just now".to_string()
    } else if secs < 60 {
        format!("{secs}s ago")
    } else {
        format!("{} ago", crate::util::format_compact_age(secs))
    }
}

fn format_local_hhmmss(now: SystemTime) -> String {
    let secs = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ptr = unsafe { libc::localtime_r(&secs, &mut tm) };
    if ptr.is_null() {
        return String::new();
    }
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

fn spawn_capped_reader<R: Read + Send + 'static>(reader: R, limit: u64) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = reader.take(limit).read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    rx
}

fn format_timeout_error(timeout: Duration) -> String {
    if timeout.as_secs() > 0 {
        format!("timed out after {}s", timeout.as_secs())
    } else {
        format!("timed out after {}ms", timeout.as_millis())
    }
}

fn first_non_empty_line(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    strip_ansi_escapes(&text)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

fn format_exit_error(status: ExitStatus, stderr_line: Option<String>) -> String {
    let base = match status.code() {
        Some(code) => format!("exited with status {code}"),
        None => "terminated by signal".to_string(),
    };
    match stderr_line {
        Some(line) => format!("{base}: {line}"),
        None => base,
    }
}

fn wait_with_deadline(
    child: &mut std::process::Child,
    deadline: Instant,
    timeout: Duration,
) -> Result<ExitStatus, String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    let poll_ms = WAIT_POLL_INTERVAL.as_millis().max(1);
    let max_polls = ((remaining.as_millis() / poll_ms).max(1) as usize) + 1;
    for _ in 0..max_polls {
        if let Some(status) = child
            .try_wait()
            .map_err(|err| format!("failed waiting for command: {err}"))?
        {
            return Ok(status);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(WAIT_POLL_INTERVAL));
    }
    if let Some(status) = child
        .try_wait()
        .map_err(|err| format!("failed waiting for command: {err}"))?
    {
        return Ok(status);
    }
    let _ = child.kill();
    let _ = child.wait();
    Err(format_timeout_error(timeout))
}

pub(super) fn run_usage_command(command: &str, timeout: Duration) -> Result<String, String> {
    let deadline = Instant::now() + timeout;
    let mut child = Command::new("sh")
        .args(["-c", command])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to start command: {err}"))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "failed to capture stdout".to_string())?;
    let stdout_rx = spawn_capped_reader(stdout, MAX_OUTPUT_BYTES);
    let stderr_rx = child
        .stderr
        .take()
        .map(|stderr| spawn_capped_reader(stderr, MAX_STDERR_BYTES));

    let Ok(buf) = stdout_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format_timeout_error(timeout));
    };

    let status = wait_with_deadline(&mut child, deadline, timeout)?;
    if !status.success() {
        let stderr_line = stderr_rx
            .and_then(|rx| rx.recv_timeout(Duration::from_millis(50)).ok())
            .and_then(|bytes| first_non_empty_line(&bytes));
        return Err(format_exit_error(status, stderr_line));
    }

    let raw = String::from_utf8_lossy(&buf).replace("\r\n", "\n");
    let trimmed = raw.trim_end_matches('\n');
    if strip_ansi_escapes(trimmed).trim().is_empty() {
        return Err("command produced no output".to_string());
    }
    Ok(trimmed.to_string())
}

impl App {
    pub fn has_usage_tab(&self) -> bool {
        self.config.dashboard.usage_command().is_some()
    }

    pub(super) fn maybe_spawn_usage_command(&mut self) {
        let interval = Duration::from_secs(self.config.dashboard.usage_interval());
        if self.usage.is_due(interval) {
            self.spawn_usage_command();
        }
    }

    pub fn refresh_usage_now(&mut self) {
        self.spawn_usage_command();
    }

    fn spawn_usage_command(&mut self) {
        let Some(command) = self.config.dashboard.usage_command() else {
            return;
        };
        if self
            .usage
            .is_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        self.usage.last_run = Some(Instant::now());

        let command = command.to_string();
        let timeout = Duration::from_secs(self.config.dashboard.usage_timeout());
        let tx = self.event_tx.clone();
        let running = self.usage.is_running.clone();
        std::thread::spawn(move || {
            struct ResetFlag(Arc<AtomicBool>);
            impl Drop for ResetFlag {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::SeqCst);
                }
            }
            let _reset = ResetFlag(running);
            let result = run_usage_command(&command, timeout);
            let _ = tx.send(AppEvent::UsageOutput(result));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_captures_multiline_output_and_preserves_ansi() {
        let out = run_usage_command(
            "printf '\\033[32mClaude Code\\033[0m\\n  5h  0%% used\\n  weekly 73%% used\\n'",
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(
            out,
            "\x1b[32mClaude Code\x1b[0m\n  5h  0% used\n  weekly 73% used"
        );
    }

    #[test]
    fn run_reports_failure_empty_output_and_kills_on_timeout() {
        let err = run_usage_command("echo 'boom' >&2; exit 2", Duration::from_secs(5)).unwrap_err();
        assert!(err.contains("2"), "{err}");
        assert!(err.contains("boom"), "{err}");

        let empty_err = run_usage_command("printf '  \\n\\n'", Duration::from_secs(5)).unwrap_err();
        assert!(empty_err.contains("no output"), "{empty_err}");

        let start = Instant::now();
        let timeout_err = run_usage_command("sleep 5", Duration::from_millis(200)).unwrap_err();
        assert!(timeout_err.contains("timed out"), "{timeout_err}");
        assert!(start.elapsed() < Duration::from_secs(3));

        let start = Instant::now();
        let early_eof_err =
            run_usage_command("echo ok; exec 1>&-; sleep 5", Duration::from_millis(200))
                .unwrap_err();
        assert!(early_eof_err.contains("timed out"), "{early_eof_err}");
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn state_keeps_last_good_output_on_error_and_clears_error_on_recovery() {
        let mut state = UsageState::default();
        state.apply_result(Ok("line 1\nline 2\nline 3".to_string()));
        assert!(state.has_output);
        assert_eq!(state.parsed_lines.len(), 3);
        assert!(state.last_updated.is_some());
        assert_eq!(state.last_error, None);

        let updated_before = state.last_updated.clone();
        state.apply_result(Err("exited with status 1".to_string()));
        assert!(state.has_output);
        assert_eq!(state.parsed_lines.len(), 3);
        assert_eq!(state.last_updated, updated_before);
        assert_eq!(state.last_error.as_deref(), Some("exited with status 1"));

        state.apply_result(Ok("recovered".to_string()));
        assert_eq!(state.parsed_lines.len(), 1);
        assert_eq!(state.last_error, None);
    }

    #[test]
    fn state_scroll_clamps_to_content_bounds() {
        let mut state = UsageState {
            viewport_height: 4,
            ..Default::default()
        };
        let lines = (1..=10)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        state.apply_result(Ok(lines));
        assert_eq!(state.max_scroll(), 6);

        state.scroll_down(2);
        assert_eq!(state.scroll, 2);
        state.scroll_page_down();
        assert_eq!(state.scroll, 6);
        state.scroll_down(5);
        assert_eq!(state.scroll, 6);

        state.scroll_page_up();
        assert_eq!(state.scroll, 2);
        state.scroll_up(10);
        assert_eq!(state.scroll, 0);

        state.scroll_down(6);
        state.apply_result(Ok("short".to_string()));
        assert_eq!(state.scroll, 0);
    }

    #[test]
    fn format_elapsed_since_uses_human_readable_units() {
        assert_eq!(format_elapsed_since(Duration::from_secs(0)), "just now");
        assert_eq!(format_elapsed_since(Duration::from_secs(4)), "just now");
        assert_eq!(format_elapsed_since(Duration::from_secs(12)), "12s ago");
        assert_eq!(format_elapsed_since(Duration::from_secs(120)), "2m ago");
    }
}
