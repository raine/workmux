//! Zellij multiplexer backend.
//!
//! Limitations:
//! - No percentage-based pane size control (can resize with +/- but not set exact %)

use anyhow::{Context, Result, anyhow, bail};
use serde::de::DeserializeOwned;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;
use tracing::{debug, warn};

use crate::cmd::Cmd;
use crate::config::{SplitDirection, WindowPlacement};

use super::types::{CreateWindowParams, LivePaneInfo};
use super::{Multiplexer, util};

// Zero-width markers let workmux replace or remove only the status suffix it
// owns, without mistaking user-provided title text or custom icons for status.
const STATUS_MARKER_OPEN: char = '\u{2063}';
const STATUS_MARKER_CLOSE: char = '\u{2064}';

/// Zellij multiplexer backend.
pub struct ZellijBackend {
    session_name: Option<String>,
    /// Lazily probed CLI capabilities (depends on the installed zellij).
    caps: OnceLock<ZellijCaps>,
}

/// Zellij CLI flags that are missing on older supported versions (0.44.1).
#[derive(Debug, Clone, Copy)]
struct ZellijCaps {
    /// `new-tab --no-focus`
    new_tab_no_focus: bool,
    /// With --no-focus, Zellij splits relative to ZELLIJ_PANE_ID.
    new_pane_no_focus: bool,
}

/// Info about a pane from `zellij action list-panes --json --all`
#[derive(Debug, serde::Deserialize)]
struct PaneInfo {
    id: u32,
    is_plugin: bool,
    is_focused: bool,
    #[serde(default)]
    is_floating: bool,
    terminal_command: Option<String>,
    /// Running command (more reliable than terminal_command, available with --command flag)
    #[serde(default)]
    pane_command: Option<String>,
    /// Pane's current working directory (available with --command flag)
    #[serde(default)]
    pane_cwd: Option<String>,
    /// Stable tab ID (available with --tab flag)
    #[serde(default)]
    tab_id: Option<u32>,
    #[serde(default)]
    tab_name: String,
    #[serde(default)]
    tab_position: Option<u32>,
    #[serde(default)]
    pane_x: Option<u16>,
    #[serde(default)]
    pane_y: Option<u16>,
    #[serde(default)]
    pane_columns: Option<u16>,
    #[serde(default)]
    pane_rows: Option<u16>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    plugin_url: Option<String>,
}

impl From<&PaneInfo> for ZellijSidebarPane {
    fn from(pane: &PaneInfo) -> Self {
        Self {
            pane_id: format!("terminal_{}", pane.id),
            title: pane.title.clone(),
            command: pane
                .pane_command
                .clone()
                .or_else(|| pane.terminal_command.clone()),
            is_focused: pane.is_focused,
            is_floating: pane.is_floating,
            pane_x: pane.pane_x,
            pane_y: pane.pane_y,
            pane_columns: pane.pane_columns,
            pane_rows: pane.pane_rows,
        }
    }
}

/// Info about a tab from `zellij action list-tabs --json`
#[derive(Debug, serde::Deserialize)]
struct TabInfo {
    tab_id: u32,   // Stable tab ID (available in zellij 0.44.0+)
    position: u32, // Tab position (can change when tabs are reordered)
    name: String,
    active: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct ZellijSidebarPane {
    pub pane_id: String,
    pub title: String,
    pub command: Option<String>,
    pub is_focused: bool,
    pub is_floating: bool,
    pub pane_x: Option<u16>,
    pub pane_y: Option<u16>,
    pub pane_columns: Option<u16>,
    pub pane_rows: Option<u16>,
}

#[derive(Debug, Clone)]
pub(crate) struct ZellijSidebarTab {
    pub tab_id: u32,
    pub position: u32,
    pub active: bool,
    pub panes: Vec<ZellijSidebarPane>,
    pub ui_plugin_aliases: HashSet<String>,
}

#[derive(Debug)]
pub(crate) struct ZellijSidebarSnapshot {
    pub live_panes: std::collections::HashMap<String, LivePaneInfo>,
    pub active_windows: std::collections::HashSet<(String, String)>,
    pub pane_window_ids: std::collections::HashMap<String, String>,
    pub pane_window_indexes: std::collections::HashMap<String, u32>,
    pub active_pane_ids: std::collections::HashSet<String>,
    pub window_pane_counts: std::collections::HashMap<String, usize>,
}

#[derive(Debug)]
pub(crate) struct ZellijSidebarObservation {
    pub tabs: Vec<ZellijSidebarTab>,
    pub snapshot: ZellijSidebarSnapshot,
}

impl TabInfo {
    /// Get stable tab ID
    fn tab_id(&self) -> u32 {
        self.tab_id
    }
}

/// Number of `move-tab left` steps needed to put a tab at `new_pos` directly
/// after the tab at `prev_pos`.
fn tab_moves_needed(prev_pos: u32, new_pos: u32) -> u32 {
    new_pos.saturating_sub(prev_pos + 1)
}

/// `$ZELLIJ_PANE_ID` only identifies a pane in `$ZELLIJ_SESSION_NAME`; trust it
/// only when the backend targets that session (or no explicit session).
fn env_pane_belongs_to(backend_session: Option<&str>, env_session: Option<&str>) -> bool {
    backend_session.is_none_or(|s| env_session == Some(s))
}

/// Parse a numeric pane ID from a "terminal_X" string.
fn parse_pane_id(pane_id: &str) -> Option<u32> {
    pane_id
        .strip_prefix("terminal_")
        .and_then(|s| s.parse().ok())
}

fn normalize_terminal_pane_id(raw: &str) -> Option<String> {
    raw.split_whitespace().find_map(|token| {
        if let Some(id) = parse_pane_id(token) {
            Some(format!("terminal_{}", id))
        } else {
            token
                .parse::<u32>()
                .ok()
                .map(|id| format!("terminal_{}", id))
        }
    })
}

fn is_terminal_pane_in_tab(pane: &PaneInfo, tab_id: Option<u32>) -> bool {
    !pane.is_plugin && tab_id.map(|id| pane.tab_id == Some(id)).unwrap_or(true)
}

fn terminal_pane_ids_in_tab(panes: &[PaneInfo], tab_id: Option<u32>) -> HashSet<u32> {
    panes
        .iter()
        .filter(|pane| is_terminal_pane_in_tab(pane, tab_id))
        .map(|pane| pane.id)
        .collect()
}

fn find_created_terminal_pane_id(
    before_ids: &HashSet<u32>,
    panes: &[PaneInfo],
    tab_id: Option<u32>,
    expected_command: Option<&str>,
) -> Option<String> {
    let candidates: Vec<_> = panes
        .iter()
        .filter(|pane| is_terminal_pane_in_tab(pane, tab_id))
        .filter(|pane| !before_ids.contains(&pane.id))
        .collect();

    if let Some(expected_command) = expected_command {
        let matching: Vec<_> = candidates
            .iter()
            .filter(|pane| {
                pane.terminal_command
                    .as_deref()
                    .into_iter()
                    .chain(pane.pane_command.as_deref())
                    .any(|command| command.contains(expected_command))
            })
            .collect();
        if let [pane] = matching.as_slice() {
            return Some(format!("terminal_{}", pane.id));
        }
    }

    match candidates.as_slice() {
        [pane] => Some(format!("terminal_{}", pane.id)),
        _ => None,
    }
}

fn pane_navigation(panes: &[PaneInfo], target_id: u32) -> Result<(u32, isize)> {
    let target = panes
        .iter()
        .find(|pane| pane.id == target_id && !pane.is_plugin)
        .ok_or_else(|| anyhow!("Target pane terminal_{} not found", target_id))?;
    let tab_id = target
        .tab_id
        .ok_or_else(|| anyhow!("Target pane terminal_{} has no tab ID", target_id))?;
    let tab_panes: Vec<_> = panes
        .iter()
        .filter(|pane| !pane.is_plugin && pane.tab_id == Some(tab_id))
        .collect();
    let current_idx = tab_panes
        .iter()
        .position(|pane| pane.is_focused)
        .ok_or_else(|| anyhow!("No focused pane found in tab {}", tab_id))?;
    let target_idx = tab_panes
        .iter()
        .position(|pane| pane.id == target_id)
        .expect("target pane is included in its tab");

    Ok((tab_id, target_idx as isize - current_idx as isize))
}

const PANE_TABLE_HEADER: [&str; 13] = [
    "TAB_ID", "TAB_POS", "TAB_NAME", "PANE_ID", "TYPE", "TITLE", "FOCUSED", "FLOATING", "EXITED",
    "X", "Y", "ROWS", "COLS",
];

/// Parse `list-panes --geometry --state --tab` table output. Returns `None` for any
/// unexpected shape so callers can fall back to the JSON query.
fn parse_pane_table(output: &str, tabs: &[TabInfo]) -> Option<Vec<(u32, ZellijSidebarPane)>> {
    let mut lines = output.lines();
    let header: Vec<_> = lines.next()?.split_whitespace().collect();
    if header != PANE_TABLE_HEADER {
        return None;
    }
    let mut panes = Vec::new();
    for line in lines.filter(|line| !line.trim().is_empty()) {
        let mut spans = Vec::new();
        let mut start = None;
        for (index, character) in line.char_indices() {
            match (character.is_whitespace(), start) {
                (false, None) => start = Some(index),
                (true, Some(begin)) => {
                    spans.push((begin, index));
                    start = None;
                }
                _ => {}
            }
        }
        if let Some(begin) = start {
            spans.push((begin, line.len()));
        }
        let token = |index: usize| &line[spans[index].0..spans[index].1];
        let tab_id: u32 = token(0).parse().ok()?;
        // Tab names may contain spaces; list-tabs tells us how many tokens to skip.
        let pane_index = 2 + tabs
            .iter()
            .find(|tab| tab.tab_id == tab_id)?
            .name
            .split_whitespace()
            .count();
        let count = spans.len();
        if count < pane_index + 2 + 7 {
            return None;
        }
        match token(pane_index + 1) {
            "plugin" => continue,
            "terminal" => {}
            _ => return None,
        }
        let pane_id = token(pane_index);
        parse_pane_id(pane_id)?;
        let title = if count > pane_index + 9 {
            &line[spans[pane_index + 2].0..spans[count - 8].1]
        } else {
            ""
        };
        let flag = |index: usize| match token(index) {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        };
        let number = |index: usize| token(index).parse::<u16>().ok();
        panes.push((
            tab_id,
            ZellijSidebarPane {
                pane_id: pane_id.to_string(),
                title: title.to_string(),
                command: None,
                is_focused: flag(count - 7)?,
                is_floating: flag(count - 6)?,
                pane_x: Some(number(count - 4)?),
                pane_y: Some(number(count - 3)?),
                pane_rows: Some(number(count - 2)?),
                pane_columns: Some(number(count - 1)?),
            },
        ));
    }
    Some(panes)
}

fn query_json_with_retry<T, F>(mut query: F, parse_context: &str, delay: Duration) -> Result<T>
where
    T: DeserializeOwned,
    F: FnMut() -> Result<String>,
{
    const ATTEMPTS: usize = 5;

    let mut last_error = None;
    for attempt in 0..ATTEMPTS {
        let output = query()?;
        match serde_json::from_str(&output) {
            Ok(value) => return Ok(value),
            Err(error) => last_error = Some(error),
        }
        if attempt + 1 < ATTEMPTS {
            std::thread::sleep(delay);
        }
    }

    Err(last_error.expect("at least one JSON parse attempt"))
        .with_context(|| parse_context.to_string())
}

/// Run a query whose successful output is never empty, retrying empty output.
///
/// Zellij can end a CLI action with an empty reply when another client's
/// pane closes while the action is in flight, so empty output is transient.
/// Returns the last output, which is empty only if every attempt was empty.
fn query_text_with_retry<F>(mut query: F, delay: Duration) -> Result<String>
where
    F: FnMut() -> Result<String>,
{
    const ATTEMPTS: usize = 5;

    let mut output = String::new();
    for attempt in 0..ATTEMPTS {
        output = query()?;
        if !output.is_empty() {
            break;
        }
        if attempt + 1 < ATTEMPTS {
            std::thread::sleep(delay);
        }
    }
    Ok(output)
}

/// Extract the base command name from a full command path/string.
///
/// Takes an optional command string (e.g., "/usr/bin/bash --login"),
/// extracts the first word, then returns only the basename.
fn extract_base_command(pane_command: Option<&str>, terminal_command: Option<&str>) -> String {
    pane_command
        .or(terminal_command)
        .and_then(|cmd| cmd.split_whitespace().next())
        .unwrap_or("")
        .split('/')
        .next_back()
        .unwrap_or("")
        .to_string()
}

/// Parse the focused tab name from `zellij action current-tab-info` output.
///
/// Output format: "name: Tab #1\nid: 0\nposition: 0\n..."
fn parse_tab_name_from_output(output: &str) -> Option<String> {
    output
        .lines()
        .find(|l| l.starts_with("name: "))
        .map(|l| l["name: ".len()..].to_string())
}

fn tab_name_without_status(name: &str) -> Option<&str> {
    if !name.ends_with(STATUS_MARKER_CLOSE) {
        return None;
    }

    let marker_start = name.rfind(STATUS_MARKER_OPEN)?;
    name[..marker_start].strip_suffix(' ')
}

fn canonical_tab_name(name: &str) -> &str {
    tab_name_without_status(name).unwrap_or(name)
}

fn tab_name_with_status(name: &str, icon: &str) -> String {
    let base = canonical_tab_name(name);
    let icon = crate::tmux_style::strip_tmux_styles(icon)
        .replace([STATUS_MARKER_OPEN, STATUS_MARKER_CLOSE], "");
    format!("{base} {STATUS_MARKER_OPEN}{icon}{STATUS_MARKER_CLOSE}")
}

fn zellij_new_pane_direction_args(direction: &SplitDirection) -> &'static [&'static str] {
    match direction {
        SplitDirection::Horizontal => &["--direction", "right"],
        SplitDirection::Vertical => &["--direction", "down"],
        SplitDirection::Stacked => &["--stacked"],
    }
}

/// Whether workmux left `touched` active and should return to `previous`.
fn should_restore_tab(active: Option<u32>, previous: u32, touched: u32) -> bool {
    touched != previous && active == Some(touched)
}

/// Whether `--help` output of a zellij action lists `flag`.
fn help_lists_flag(help: &str, flag: &str) -> bool {
    help.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .any(|word| word == flag)
}

fn as_strs(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

/// A focus-relative split is ambiguous when attached clients disagree.
fn client_pane(clients: &str) -> Result<&str> {
    let mut rows = clients
        .lines()
        .skip(1)
        .filter(|line| !line.trim().is_empty());
    let pane = rows
        .next()
        .and_then(|row| row.split_whitespace().nth(1))
        .context("No connected Zellij client to split a pane for")?;
    if rows.any(|row| row.split_whitespace().nth(1) != Some(pane)) {
        bail!("Cannot target a Zellij split while clients focus different panes");
    }
    Ok(pane)
}

fn new_tab_args(name: &str, cwd: &str, no_focus: bool) -> Vec<String> {
    let mut args: Vec<String> = ["action", "new-tab"].map(String::from).into();
    if no_focus {
        args.push("--no-focus".into());
    }
    args.extend(["--name", name, "--cwd", cwd].map(String::from));
    args
}

/// Arguments for `new-pane` up to (not including) the `-- command` part.
fn new_pane_args(direction: &SplitDirection, cwd: &str, no_focus: bool) -> Vec<String> {
    let mut args: Vec<String> = ["action", "new-pane"].map(String::from).into();
    if no_focus {
        args.push("--no-focus".into());
    }
    args.extend(
        zellij_new_pane_direction_args(direction)
            .iter()
            .map(|a| a.to_string()),
    );
    args.extend(["--cwd", cwd].map(String::from));
    args
}

impl Default for ZellijBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl ZellijBackend {
    pub fn new() -> Self {
        Self {
            session_name: std::env::var("ZELLIJ_SESSION_NAME").ok(),
            caps: OnceLock::new(),
        }
    }

    pub fn for_session(session_name: impl Into<String>) -> Self {
        Self {
            session_name: Some(session_name.into()),
            caps: OnceLock::new(),
        }
    }

    fn caps(&self) -> ZellijCaps {
        *self.caps.get_or_init(|| {
            let help = |action: &str| {
                self.command()
                    .args(&["action", action, "--help"])
                    .run()
                    .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
                    .unwrap_or_default()
            };
            ZellijCaps {
                new_tab_no_focus: help_lists_flag(&help("new-tab"), "--no-focus"),
                new_pane_no_focus: help_lists_flag(&help("new-pane"), "--no-focus"),
            }
        })
    }

    fn active_tab_id(&self) -> Result<u32> {
        self.list_tabs()?
            .into_iter()
            .find(|t| t.active)
            .map(|t| t.tab_id)
            .context("No active Zellij tab")
    }

    /// Best-effort: return focus to `previous` if a step left `touched` (the
    /// tab workmux just created or split in) active. A tab the user switched
    /// to meanwhile is left alone.
    fn restore_active_tab(&self, previous: Option<u32>, touched: u32) {
        let Some(previous) = previous else { return };
        if should_restore_tab(self.active_tab_id().ok(), previous, touched)
            && let Err(e) = self.go_to_tab_by_id(previous)
        {
            warn!("Zellij: failed to restore focus to tab {previous}: {e:#}");
        }
    }

    /// focus-pane-id can focus a CLI client while new-pane splits the
    /// attached client's pane. Check the latter directly before splitting.
    fn focus_for_split(&self, tab: u32, target: &str, pane_count: usize) -> Result<()> {
        for step in 0..pane_count {
            let clients = self
                .command()
                .args(&["action", "list-clients"])
                .run_and_capture_stdout()?;
            if self.active_tab_id()? != tab {
                bail!("Zellij tab changed before splitting {target}");
            }
            if client_pane(&clients)? == target {
                return Ok(());
            }
            if step + 1 < pane_count {
                self.command().args(&["action", "focus-next-pane"]).run()?;
            }
        }
        bail!("Could not focus Zellij pane {target} before splitting")
    }

    fn command(&self) -> Cmd<'_> {
        let command = Cmd::new("zellij");
        match self.session_name.as_deref() {
            Some(session_name) => command.args(&["--session", session_name]),
            None => command,
        }
    }

    fn shell_command(&self) -> String {
        match self.session_name.as_deref() {
            Some(session_name) => format!(
                "zellij --session {}",
                super::agent::shell_quote(session_name)
            ),
            None => "zellij".to_string(),
        }
    }

    /// Check if this backend identifies a zellij session
    fn is_inside_session(&self) -> bool {
        self.session_name.is_some() || std::env::var("ZELLIJ").is_ok()
    }

    /// Get session name from the bound backend or environment
    fn session_name(&self) -> Option<String> {
        self.session_name
            .clone()
            .or_else(|| std::env::var("ZELLIJ_SESSION_NAME").ok())
    }

    /// Get current pane ID from environment (format: terminal_1, plugin_2, etc.)
    fn pane_id_from_env() -> Option<String> {
        std::env::var("ZELLIJ_PANE_ID")
            .ok()
            .map(|id| format!("terminal_{}", id))
    }

    /// Get the name of the currently focused tab using `current-tab-info`.
    fn focused_tab_name(&self) -> Option<String> {
        let output = query_text_with_retry(
            || {
                self.command()
                    .args(&["action", "current-tab-info"])
                    .run_and_capture_stdout()
            },
            Duration::from_millis(50),
        )
        .ok()?;

        parse_tab_name_from_output(&output)
    }

    /// Include non-selectable UI plugins as well as tab, command, and geometry fields.
    fn list_panes(&self) -> Result<Vec<PaneInfo>> {
        query_json_with_retry(
            || {
                self.command()
                    .args(&["action", "list-panes", "--json", "--all"])
                    .run_and_capture_stdout()
                    .context("Failed to list panes")
            },
            "Failed to parse list-panes JSON output",
            Duration::from_millis(50),
        )
    }

    /// Query all tabs using `zellij action list-tabs --json`
    fn list_tabs(&self) -> Result<Vec<TabInfo>> {
        let mut tabs: Vec<TabInfo> = query_json_with_retry(
            || {
                self.command()
                    .args(&["action", "list-tabs", "--json"])
                    .run_and_capture_stdout()
                    .context("Failed to list tabs")
            },
            "Failed to parse list-tabs JSON output",
            Duration::from_millis(50),
        )?;
        for tab in &mut tabs {
            tab.name = canonical_tab_name(&tab.name).to_string();
        }
        Ok(tabs)
    }

    /// Tab the command was run from: the tab holding `$ZELLIJ_PANE_ID`,
    /// falling back to the active tab.
    fn calling_tab_id(&self) -> Option<u32> {
        let env_session = std::env::var("ZELLIJ_SESSION_NAME").ok();
        let own_pane = std::env::var("ZELLIJ_PANE_ID")
            .ok()
            .filter(|_| env_pane_belongs_to(self.session_name.as_deref(), env_session.as_deref()))
            .and_then(|id| id.parse::<u32>().ok());
        if let Some(pane_id) = own_pane
            && let Some(tab_id) = self.list_panes().ok().and_then(|panes| {
                panes
                    .iter()
                    .find(|p| p.id == pane_id && !p.is_plugin)
                    .and_then(|p| p.tab_id)
            })
        {
            return Some(tab_id);
        }
        self.list_tabs()
            .ok()?
            .into_iter()
            .find(|t| t.active)
            .map(|t| t.tab_id)
    }

    /// Best-effort: move tab `tab_id` left until it sits right after tab
    /// `anchor_id`. Failures are logged and ignored.
    ///
    /// Zellij has no positional `new-tab`, so inserting after an early tab
    /// costs N `zellij action move-tab` calls. Accepted: N is small in practice.
    fn move_tab_after(&self, tab_id: u32, anchor_id: u32) {
        let tabs = match self.list_tabs() {
            Ok(tabs) => tabs,
            Err(e) => {
                warn!("Zellij tab ordering: list-tabs failed: {e:#}");
                return;
            }
        };
        let pos = |id: u32| tabs.iter().find(|t| t.tab_id == id).map(|t| t.position);
        let (Some(anchor_pos), Some(new_pos)) = (pos(anchor_id), pos(tab_id)) else {
            debug!("Zellij tab ordering: tab {tab_id} or anchor {anchor_id} not found");
            return;
        };
        let id = tab_id.to_string();
        for _ in 0..tab_moves_needed(anchor_pos, new_pos) {
            if let Err(e) = self
                .command()
                .args(&["action", "move-tab", "--tab-id", &id, "left"])
                .run()
            {
                warn!("Zellij tab ordering: move-tab failed: {e:#}");
                return;
            }
        }
    }

    /// Get focused pane ID from list-panes output
    ///
    /// Returns the focused pane in the currently active tab.
    fn focused_pane_id(&self) -> Result<u32> {
        let panes = self.list_panes()?;
        let focused_tab = self.focused_tab_name();

        // Filter by focused tab if we know which tab is focused
        if let Some(tab_name) = focused_tab {
            panes
                .iter()
                .find(|p| p.is_focused && !p.is_plugin && p.tab_name == tab_name)
                .map(|p| p.id)
                .ok_or_else(|| anyhow!("No focused terminal pane found in tab '{}'", tab_name))
        } else {
            // Fallback: just find any focused terminal pane
            panes
                .iter()
                .find(|p| p.is_focused && !p.is_plugin)
                .map(|p| p.id)
                .ok_or_else(|| anyhow!("No focused terminal pane found"))
        }
    }

    fn find_tab_by_name(&self, full_name: &str) -> Result<TabInfo> {
        self.list_tabs()?
            .into_iter()
            .find(|t| t.name == full_name)
            .ok_or_else(|| anyhow!("Window '{}' not found", full_name))
    }

    pub(crate) fn go_to_tab_by_id(&self, tab_id: u32) -> Result<()> {
        self.command()
            .args(&["action", "go-to-tab-by-id", &tab_id.to_string()])
            .run()
            .with_context(|| format!("Failed to switch to zellij tab {}", tab_id))?;
        Ok(())
    }

    pub(crate) fn dump_layout(&self) -> Result<String> {
        let layout = query_text_with_retry(
            || {
                self.command()
                    .args(&["action", "dump-layout"])
                    .run_and_capture_stdout()
                    .context("Failed to dump Zellij layout")
            },
            Duration::from_millis(50),
        )?;
        if layout.is_empty() {
            bail!("Zellij returned an empty layout dump");
        }
        Ok(layout)
    }

    pub(crate) fn override_active_tab_layout(&self, layout: &str) -> Result<()> {
        self.command()
            .args(&[
                "action",
                "override-layout",
                "--apply-only-to-active-tab",
                "--retain-existing-terminal-panes",
                "--layout-string",
                layout,
            ])
            .run()
            .context("Failed to override active Zellij tab layout")?;
        Ok(())
    }

    pub(crate) fn reapply_active_tab_layout(&self) -> Result<()> {
        // Sidebar overrides install only a base layout, so cycling reapplies it without spawning.
        self.command()
            .args(&["action", "next-swap-layout"])
            .run()
            .context("Failed to reapply active Zellij tab layout")?;
        Ok(())
    }

    fn tab_for_pane(&self, pane_id: &str) -> Result<Option<(u32, String)>> {
        let numeric_id =
            parse_pane_id(pane_id).ok_or_else(|| anyhow!("Invalid pane_id: {}", pane_id))?;
        Ok(self
            .list_panes()?
            .into_iter()
            .find(|pane| pane.id == numeric_id && !pane.is_plugin)
            .and_then(|pane| pane.tab_id.map(|tab_id| (tab_id, pane.tab_name))))
    }

    fn rename_tab_by_id(&self, tab_id: u32, name: &str) -> Result<()> {
        self.command()
            .args(&["action", "rename-tab-by-id", &tab_id.to_string(), name])
            .run()
            .with_context(|| format!("Failed to rename zellij tab {}", tab_id))?;
        Ok(())
    }

    fn build_live_pane_info(&self, pane: &PaneInfo) -> LivePaneInfo {
        let current_command = extract_base_command(
            pane.pane_command.as_deref(),
            pane.terminal_command.as_deref(),
        );
        let current_command = if current_command.is_empty() {
            None
        } else {
            Some(current_command)
        };

        let working_dir = pane
            .pane_cwd
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());

        LivePaneInfo {
            pid: None,
            current_command,
            working_dir,
            title: Some(pane.title.clone()).filter(|t| !t.is_empty()),
            session: self.session_name(),
            window: Some(canonical_tab_name(&pane.tab_name).to_string()).filter(|t| !t.is_empty()),
            session_id: None,
            window_id: pane.tab_id.map(|id| id.to_string()),
            window_index: pane.tab_position,
        }
    }

    fn build_sidebar_tabs(&self, panes: &[PaneInfo], tabs: &[TabInfo]) -> Vec<ZellijSidebarTab> {
        tabs.iter()
            .map(|tab| ZellijSidebarTab {
                tab_id: tab.tab_id,
                position: tab.position,
                active: tab.active,
                ui_plugin_aliases: panes
                    .iter()
                    .filter(|pane| pane.is_plugin && pane.tab_id == Some(tab.tab_id))
                    .filter_map(|pane| pane.plugin_url.as_deref())
                    .filter(|url| matches!(*url, "tab-bar" | "status-bar" | "compact-bar"))
                    .map(str::to_owned)
                    .collect(),
                panes: panes
                    .iter()
                    .filter(|pane| !pane.is_plugin && pane.tab_id == Some(tab.tab_id))
                    .map(ZellijSidebarPane::from)
                    .collect(),
            })
            .collect()
    }

    fn build_sidebar_snapshot(
        &self,
        panes: &[PaneInfo],
        tabs: &[TabInfo],
    ) -> ZellijSidebarSnapshot {
        let session = self.session_name().unwrap_or_else(|| "default".to_string());
        let mut snapshot = ZellijSidebarSnapshot {
            live_panes: std::collections::HashMap::new(),
            active_windows: std::collections::HashSet::new(),
            pane_window_ids: std::collections::HashMap::new(),
            pane_window_indexes: std::collections::HashMap::new(),
            active_pane_ids: std::collections::HashSet::new(),
            window_pane_counts: std::collections::HashMap::new(),
        };

        for tab in tabs {
            let window_id = tab.tab_id.to_string();
            if tab.active {
                snapshot
                    .active_windows
                    .insert((session.clone(), window_id.clone()));
            }
            let tab_panes: Vec<_> = panes
                .iter()
                .filter(|pane| !pane.is_plugin && pane.tab_id == Some(tab.tab_id))
                .collect();
            snapshot
                .window_pane_counts
                .insert(window_id.clone(), tab_panes.len());

            for pane in tab_panes {
                let pane_id = format!("terminal_{}", pane.id);
                snapshot
                    .pane_window_ids
                    .insert(pane_id.clone(), window_id.clone());
                snapshot
                    .pane_window_indexes
                    .insert(pane_id.clone(), pane.tab_position.unwrap_or(tab.position));
                if pane.is_focused {
                    snapshot.active_pane_ids.insert(pane_id.clone());
                }
                snapshot
                    .live_panes
                    .insert(pane_id, self.build_live_pane_info(pane));
            }
        }

        snapshot
    }

    pub(crate) fn sidebar_observation(&self) -> Result<ZellijSidebarObservation> {
        let panes = self.list_panes()?;
        let tabs = self.list_tabs()?;
        Ok(ZellijSidebarObservation {
            tabs: self.build_sidebar_tabs(&panes, &tabs),
            snapshot: self.build_sidebar_snapshot(&panes, &tabs),
        })
    }

    pub(crate) fn sidebar_tabs(&self) -> Result<Vec<ZellijSidebarTab>> {
        Ok(self.sidebar_observation()?.tabs)
    }

    /// Pane titles, state, and geometry without commands or plugin aliases.
    ///
    /// JSON output makes Zellij resolve every pane's command and cwd, which costs
    /// hundreds of milliseconds per call. The table form skips that work.
    pub(crate) fn sidebar_layout_tabs(&self) -> Result<Vec<ZellijSidebarTab>> {
        let output = self
            .command()
            .args(&["action", "list-panes", "--geometry", "--state", "--tab"])
            .run_and_capture_stdout();
        let tabs = self.list_tabs()?;
        let Some(panes) = output
            .ok()
            .and_then(|output| parse_pane_table(&output, &tabs))
        else {
            return self.sidebar_tabs();
        };
        Ok(tabs
            .iter()
            .map(|tab| ZellijSidebarTab {
                tab_id: tab.tab_id,
                position: tab.position,
                active: tab.active,
                ui_plugin_aliases: HashSet::new(),
                panes: panes
                    .iter()
                    .filter(|(tab_id, _)| *tab_id == tab.tab_id)
                    .map(|(_, pane)| pane.clone())
                    .collect(),
            })
            .collect())
    }

    pub(crate) fn sidebar_tab_panes(&self, tab_id: u32) -> Result<Vec<ZellijSidebarPane>> {
        Ok(self
            .sidebar_layout_tabs()?
            .into_iter()
            .find(|tab| tab.tab_id == tab_id)
            .map(|tab| tab.panes)
            .unwrap_or_default())
    }

    pub(crate) fn close_pane_by_id(&self, pane_id: &str) -> Result<()> {
        self.command()
            .args(&["action", "close-pane", "--pane-id", pane_id])
            .run()
            .with_context(|| format!("Failed to close zellij pane '{}'", pane_id))
            .map(|_| ())
    }

    pub(crate) fn focus_pane_by_id(&self, pane_id: &str) -> Result<()> {
        if let Err(error) = self
            .command()
            .args(&["action", "focus-pane-id", pane_id])
            .run()
        {
            // Zellij reports an error for an already-focused pane; navigation is idempotent.
            if let Some(id) = parse_pane_id(pane_id)
                && error.to_string().lines().last()
                    == Some(format!("Pane Terminal({id}) is already focused").as_str())
            {
                return Ok(());
            }
            return Err(error).with_context(|| format!("Failed to focus zellij pane '{pane_id}'"));
        }
        Ok(())
    }

    /// Stack the panes onto the first pane, in the given order.
    pub(crate) fn stack_panes(&self, pane_ids: &[String]) -> Result<()> {
        let mut args = vec!["action", "stack-panes", "--"];
        args.extend(pane_ids.iter().map(String::as_str));
        self.command()
            .args(&args)
            .run()
            .with_context(|| format!("Failed to stack zellij panes {pane_ids:?}"))?;
        Ok(())
    }

    pub(crate) fn move_pane_by_id(&self, pane_id: &str, direction: &str) -> Result<()> {
        self.command()
            .args(&["action", "move-pane", "--pane-id", pane_id, direction])
            .run()
            .with_context(|| format!("Failed to move zellij pane '{pane_id}' {direction}"))?;
        Ok(())
    }

    pub(crate) fn set_floating_pane_coordinates(
        &self,
        pane_id: &str,
        x: u16,
        y: u16,
        width: u16,
        height: u16,
    ) -> Result<()> {
        self.command()
            .args(&[
                "action",
                "change-floating-pane-coordinates",
                "--pane-id",
                pane_id,
                "--x",
                &x.to_string(),
                "--y",
                &y.to_string(),
                "--width",
                &width.to_string(),
                "--height",
                &height.to_string(),
            ])
            .run()
            .with_context(|| format!("Failed to restore floating Zellij pane '{pane_id}'"))?;
        Ok(())
    }
}

impl ZellijBackend {
    fn create_split(
        &self,
        direction: &SplitDirection,
        cwd: &Path,
        command: Option<&str>,
        target_tab_id: u32,
        target: Option<u32>,
        panes_before: &[PaneInfo],
    ) -> Result<String> {
        let before_ids = terminal_pane_ids_in_tab(panes_before, Some(target_tab_id));
        let cwd_str = cwd.to_str().context("Path contains non-UTF8 characters")?;
        let pane_args = new_pane_args(direction, cwd_str, target.is_some());
        let mut cmd = self.command().args(&as_strs(&pane_args));
        // With --no-focus, Zellij uses the calling pane as the split
        // origin. --tab-id overrides it and can split a different pane.
        let origin;
        if let Some(id) = target {
            origin = id.to_string();
            cmd = cmd.env("ZELLIJ_PANE_ID", &origin);
        }

        // Pass command inline via -- syntax (runs as `sh -c 'script'`)
        if let Some(script) = command {
            cmd = cmd.args(&["--", "sh", "-c", script]);
        }

        // new-pane normally returns pane ID on stdout (e.g., "terminal_5").
        // Zellij 0.44.3 can return empty stdout when a command is supplied
        // after `--`, so fall back to detecting the new terminal pane.
        let pane_stdout = cmd
            .run_and_capture_stdout()
            .context("Failed to split pane")?;

        if let Some(pane_id) = normalize_terminal_pane_id(&pane_stdout) {
            return Ok(pane_id);
        }

        debug!(
            stdout = %pane_stdout,
            "split_pane: new-pane did not return a terminal pane id; checking list-panes"
        );

        for _ in 0..5 {
            let panes_after = self
                .list_panes()
                .context("Failed to list zellij panes after split")?;
            if let Some(pane_id) = find_created_terminal_pane_id(
                &before_ids,
                &panes_after,
                Some(target_tab_id),
                command,
            ) {
                return Ok(pane_id);
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        Err(anyhow!(
            "Zellij new-pane did not return a pane ID and no new terminal pane appeared"
        ))
    }
}

impl Multiplexer for ZellijBackend {
    fn name(&self) -> &'static str {
        "zellij"
    }

    /// Only `after_current` is supported; other placements append the tab.
    fn resolve_window_placement_target(
        &self,
        placement: WindowPlacement,
    ) -> Result<Option<String>> {
        Ok(match placement {
            WindowPlacement::AfterCurrent => self.calling_tab_id().map(|id| id.to_string()),
            WindowPlacement::Rightmost | WindowPlacement::AfterIndex(_) => None,
        })
    }

    fn supports_preview(&self) -> bool {
        false // Preview requires expensive process spawning
    }

    fn requires_focus_for_input(&self) -> bool {
        true // Dashboard also jumps to the agent; write-chars --pane-id itself works on inactive tabs
    }

    fn should_exit_on_jump(&self) -> bool {
        false // Dashboard runs in a persistent tab; keep it alive when switching to agent tabs
    }

    // === Server/Session ===

    fn is_running(&self) -> Result<bool> {
        if self.is_inside_session() {
            return Ok(true);
        }
        // Try a simple command to check if zellij is accessible
        self.command()
            .args(&["action", "list-panes", "--json"])
            .run_as_check()
    }

    fn current_pane_id(&self) -> Option<String> {
        // Fast path: Try environment variable first
        Self::pane_id_from_env()
    }

    fn active_pane_id(&self) -> Option<String> {
        // Reliable path: Query focused pane ID
        self.focused_pane_id()
            .ok()
            .map(|id| format!("terminal_{}", id))
    }

    fn get_client_active_pane_path(&self) -> Result<PathBuf> {
        // Zellij doesn't expose this via CLI
        // Fall back to current directory
        std::env::current_dir().context("Failed to get current directory")
    }

    fn instance_id(&self) -> String {
        self.session_name().unwrap_or_else(|| "default".to_string())
    }

    fn resolve_instance_id(&self) -> Result<String> {
        self.session_name()
            .filter(|instance| !instance.trim().is_empty())
            .ok_or_else(|| anyhow!("Zellij session name is required to resolve the instance"))
    }

    // === Session Management (not supported in Zellij) ===

    fn create_session(&self, _params: super::types::CreateSessionParams) -> Result<String> {
        Err(anyhow!(
            "Session mode (--session) is not supported in Zellij. Use window mode instead."
        ))
    }

    fn switch_to_session(&self, _prefix: &str, _name: &str) -> Result<()> {
        Err(anyhow!(
            "Session mode is not supported in Zellij. Use window mode instead."
        ))
    }

    fn schedule_session_close(&self, _full_name: &str, _delay: Duration) -> Result<()> {
        Err(anyhow!(
            "Session mode is not supported in Zellij. Use window mode instead."
        ))
    }

    fn wait_until_session_closed(&self, _full_session_name: &str) -> Result<()> {
        Err(anyhow!(
            "Session mode is not supported in Zellij. Use window mode instead."
        ))
    }

    fn shell_select_window_cmd(&self, full_name: &str) -> Result<String> {
        let tab = self.find_tab_by_name(full_name)?;
        Ok(format!(
            "{} action go-to-tab-by-id {} >/dev/null 2>&1",
            self.shell_command(),
            tab.tab_id()
        ))
    }

    fn shell_kill_window_cmd(&self, full_name: &str) -> Result<String> {
        let tab = self.find_tab_by_name(full_name)?;
        Ok(format!(
            "{} action close-tab-by-id {} >/dev/null 2>&1",
            self.shell_command(),
            tab.tab_id()
        ))
    }

    fn shell_switch_session_cmd(&self, _full_name: &str) -> Result<String> {
        Err(anyhow!(
            "Session mode is not supported in Zellij. Use window mode instead."
        ))
    }

    fn shell_kill_session_cmd(&self, _full_name: &str) -> Result<String> {
        Err(anyhow!(
            "Session mode is not supported in Zellij. Use window mode instead."
        ))
    }

    // === Window/Tab Management ===

    /// Create a new tab in Zellij.
    /// Returns: Pane ID of the initial pane (e.g., "terminal_5")
    fn create_window(&self, params: CreateWindowParams) -> Result<String> {
        let full_name = format!("{}{}", params.prefix, params.name);
        let cwd_str = params
            .cwd
            .to_str()
            .ok_or_else(|| anyhow!("Path contains non-UTF8 characters"))?;

        // after_window is a zellij tab id (see resolve_window_placement_target)
        let anchor_id = params.after_window.and_then(|w| w.parse::<u32>().ok());

        let no_focus = !params.focus && self.caps().new_tab_no_focus;
        let previous_tab = if !params.focus && !no_focus {
            Some(self.active_tab_id()?)
        } else {
            None
        };

        // new-tab returns tab_id on stdout; it auto-focuses unless --no-focus
        let tab_id_str = self
            .command()
            .args(&as_strs(&new_tab_args(&full_name, cwd_str, no_focus)))
            .run_and_capture_stdout()
            .with_context(|| format!("Failed to create zellij tab '{}'", full_name))?;

        let tab_id: u32 = tab_id_str
            .trim()
            .parse()
            .with_context(|| format!("Invalid tab ID from new-tab: '{}'", tab_id_str.trim()))?;

        if params.focus {
            self.go_to_tab_by_id(tab_id)?;
        }

        if let Some(anchor_id) = anchor_id {
            self.move_tab_after(tab_id, anchor_id);
        }

        self.restore_active_tab(previous_tab, tab_id);
        let panes = self.list_panes()?;
        let pane = panes
            .iter()
            .find(|p| !p.is_plugin && p.tab_id == Some(tab_id))
            .ok_or_else(|| anyhow!("No terminal pane found in new tab {}", tab_id))?;

        Ok(format!("terminal_{}", pane.id))
    }

    fn kill_window(&self, full_name: &str) -> Result<()> {
        // Try to find the tab by name and close it by ID (zellij PR #4695)
        let tabs = self.list_tabs()?;
        if let Some(tab) = tabs.iter().find(|t| t.name == full_name) {
            let tab_id = tab.tab_id().to_string();
            self.command()
                .args(&["action", "close-tab-by-id", &tab_id])
                .run()
                .context("Failed to close zellij tab by ID")?;
        } else {
            // The tab has no known ID, so close it by name
            warn!("Tab '{}' not found, using fallback close method", full_name);
            self.command()
                .args(&["action", "go-to-tab-name", full_name])
                .run()
                .context("Failed to switch to tab for closing")?;

            self.command()
                .args(&["action", "close-tab"])
                .run()
                .context("Failed to close zellij tab")?;
        }
        Ok(())
    }

    fn schedule_window_close(&self, full_name: &str, delay: Duration) -> Result<()> {
        // Try to find the tab ID for more reliable closing (zellij PR #4695)
        let tabs = self.list_tabs()?;
        let tab_id = tabs
            .iter()
            .find(|t| t.name == full_name)
            .map(|t| t.tab_id().to_string());

        // The calling pane can exit before the delay ends, and its hangup would
        // kill a script still attached to its terminal.
        util::run_detached_sh_c(&delayed_close_script(
            &self.shell_command(),
            tab_id.as_deref(),
            full_name,
            delay,
        ))
        .context("Failed to spawn delayed close")
    }

    fn select_window(&self, prefix: &str, name: &str) -> Result<()> {
        let full_name = format!("{}{}", prefix, name);

        // Try to find the tab by name and switch by ID (zellij PR #4695)
        let tabs = self.list_tabs()?;
        if let Some(tab) = tabs.iter().find(|t| t.name == full_name) {
            let tab_id = tab.tab_id().to_string();
            self.command()
                .args(&["action", "go-to-tab-by-id", &tab_id])
                .run()
                .context("Failed to select zellij tab by ID")?;
        } else {
            // The tab has no known ID, so select it by name
            warn!(
                "Tab '{}' not found, using fallback select method",
                full_name
            );
            self.command()
                .args(&["action", "go-to-tab-name", &full_name])
                .run()
                .context("Failed to select zellij tab")?;
        }
        Ok(())
    }

    fn window_exists(&self, prefix: &str, name: &str) -> Result<bool> {
        let full_name = format!("{}{}", prefix, name);
        self.window_exists_by_full_name(&full_name)
    }

    fn window_exists_by_full_name(&self, full_name: &str) -> Result<bool> {
        if !self.is_inside_session() {
            return Ok(false);
        }

        let tabs = self.list_tabs()?;
        Ok(tabs.iter().any(|t| t.name == full_name))
    }

    fn current_window_name(&self) -> Result<Option<String>> {
        Ok(self
            .focused_tab_name()
            .map(|name| canonical_tab_name(&name).to_string()))
    }

    fn get_all_window_names(&self) -> Result<HashSet<String>> {
        if !self.is_inside_session() {
            return Ok(HashSet::new());
        }

        // Use list_tabs() for richer metadata and better efficiency
        let tabs = self.list_tabs()?;
        Ok(tabs.into_iter().map(|t| t.name).collect())
    }

    fn wait_until_windows_closed(&self, full_window_names: &[String]) -> Result<()> {
        use std::thread;

        loop {
            let active = self.get_all_window_names()?;
            if full_window_names.iter().all(|w| !active.contains(w)) {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    // === Pane Management ===

    fn select_pane(&self, pane_id: &str) -> Result<()> {
        if self.focus_pane_by_id(pane_id).is_ok() {
            return Ok(());
        }

        let target_id =
            parse_pane_id(pane_id).ok_or_else(|| anyhow!("Invalid pane_id: {}", pane_id))?;
        let panes = self.list_panes()?;
        let (tab_id, steps) = pane_navigation(&panes, target_id)?;
        self.go_to_tab_by_id(tab_id)?;

        let (action, count) = if steps < 0 {
            ("focus-previous-pane", steps.unsigned_abs())
        } else {
            ("focus-next-pane", steps as usize)
        };
        debug!(pane_id, tab_id, steps, "Navigating to focused pane");
        for _ in 0..count {
            self.command()
                .args(&["action", action])
                .run()
                .with_context(|| format!("Failed to navigate to pane {}", pane_id))?;
        }

        Ok(())
    }

    fn switch_to_pane(&self, pane_id: &str, _window_hint: Option<&str>) -> Result<()> {
        self.focus_pane_by_id(pane_id)
    }

    fn kill_pane(&self, pane_id: &str) -> Result<()> {
        let numeric_id =
            parse_pane_id(pane_id).ok_or_else(|| anyhow!("Invalid pane_id format: {}", pane_id))?;
        let panes = self
            .list_panes()
            .context("Failed to list panes in kill_pane")?;
        let tab_id = panes
            .iter()
            .find(|p| p.id == numeric_id && !p.is_plugin)
            .and_then(|p| p.tab_id)
            .ok_or_else(|| anyhow!("Pane {} not found or tab_id unavailable", pane_id))?;
        self.command()
            .args(&["action", "close-tab-by-id", &tab_id.to_string()])
            .run()?;
        Ok(())
    }

    fn respawn_pane(&self, pane_id: &str, cwd: &Path, cmd: Option<&str>) -> Result<String> {
        debug!(pane_id, "respawn_pane: starting");

        // Verify the pane exists - if list-panes returns it, it's ready for --pane-id targeting
        let panes = self
            .list_panes()
            .context("Failed to list panes in respawn_pane")?;
        let numeric_id: u32 =
            parse_pane_id(pane_id).ok_or_else(|| anyhow!("Invalid pane_id format: {}", pane_id))?;

        if !panes.iter().any(|p| p.id == numeric_id && !p.is_plugin) {
            return Err(anyhow!(
                "Pane {} not found. Available panes: {:?}",
                pane_id,
                panes
                    .iter()
                    .map(|p| format!("terminal_{}", p.id))
                    .collect::<Vec<_>>()
            ));
        }

        // Zellij doesn't have respawn-pane; send cd + command to the target pane
        let cwd_str = cwd
            .to_str()
            .ok_or_else(|| anyhow!("Path contains non-UTF8 characters"))?;

        // Combine cd + command into a single write-chars call to reduce subprocess spawns
        let combined = if let Some(command) = cmd {
            debug!(
                pane_id,
                command = command.chars().take(100).collect::<String>(),
                "respawn_pane: sending cd + command"
            );
            format!("cd '{}' && {}", cwd_str.replace('\'', "'\\''"), command)
        } else {
            debug!(pane_id, "respawn_pane: sending cd command");
            format!("cd '{}'", cwd_str.replace('\'', "'\\''"))
        };

        self.command()
            .args(&["action", "write-chars", "--pane-id", pane_id, &combined])
            .run()?;
        self.command()
            .args(&["action", "write", "--pane-id", pane_id, "13"])
            .run()?;

        debug!(pane_id, "respawn_pane: completed");
        Ok(pane_id.to_string())
    }

    fn set_pane_name(&self, pane_id: &str, name: &str) -> Result<()> {
        self.command()
            .args(&["action", "rename-pane", "--pane-id", pane_id, name])
            .run()
            .with_context(|| format!("Failed to rename zellij pane '{}'", pane_id))?;
        Ok(())
    }

    fn capture_pane(&self, pane_id: &str, lines: u16) -> Option<String> {
        // Validate the id so a malformed one can't fall back to the focused pane.
        let id = parse_pane_id(pane_id)?;

        let dump = |full: bool| {
            let args = ["action", "dump-screen", "--pane-id", pane_id, "--full"];
            let args = if full { &args[..] } else { &args[..4] };
            self.command()
                .args(args)
                .run()
                .ok()
                .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        };

        // The sidebar polls this for every working agent, so dump only the
        // visible screen unless it is shorter than requested.
        let screen = dump(false)?;
        let content = if screen.lines().count() < usize::from(lines) {
            dump(true)?
        } else {
            screen
        };

        // dump-screen exits 0 with blank output for a pane that no longer exists.
        if content.trim().is_empty()
            && !self
                .list_panes()
                .ok()?
                .iter()
                .any(|pane| pane.id == id && !pane.is_plugin)
        {
            return None;
        }
        Some(content)
    }

    // === Text I/O ===

    fn send_text_fragment(&self, pane_id: &str, text: &str) -> Result<()> {
        self.command()
            .args(&["action", "write-chars", "--pane-id", pane_id, text])
            .run()
            .context("Failed to send text to pane")
            .map(|_| ())
    }

    fn send_enter(&self, pane_id: &str) -> Result<()> {
        self.command()
            .args(&["action", "write", "--pane-id", pane_id, "13"])
            .run()
            .context("Failed to send Enter")
            .map(|_| ())
    }

    fn send_key(&self, pane_id: &str, key: &str) -> Result<()> {
        // Map common key names to ASCII codes
        let code = match key {
            "Enter" => "13",
            "Escape" => "27",
            "Tab" => "9",
            _ => {
                // For single chars, use write-chars with pane targeting
                self.command()
                    .args(&["action", "write-chars", "--pane-id", pane_id, key])
                    .run()
                    .context("Failed to send key")?;
                return Ok(());
            }
        };

        self.command()
            .args(&["action", "write", "--pane-id", pane_id, code])
            .run()
            .context("Failed to send key")?;
        Ok(())
    }

    fn paste_text(&self, pane_id: &str, content: &str) -> Result<()> {
        self.command()
            .args(&["action", "write-chars", "--pane-id", pane_id, content])
            .run()?;
        Ok(())
    }

    fn paste_multiline(&self, pane_id: &str, content: &str) -> Result<()> {
        // Send line by line with pane targeting
        for line in content.lines() {
            self.command()
                .args(&["action", "write-chars", "--pane-id", pane_id, line])
                .run()?;
            self.command()
                .args(&["action", "write", "--pane-id", pane_id, "13"])
                .run()?;
        }
        Ok(())
    }

    fn clear_pane(&self, pane_id: &str) -> Result<()> {
        // Clear the pane to hide handshake setup commands
        // Try with --pane-id first, fall back to focused pane if not supported
        let result = self
            .command()
            .args(&["action", "clear", "--pane-id", pane_id])
            .run();

        if result.is_err() {
            // Fallback for older zellij versions without --pane-id support for clear
            self.command()
                .args(&["action", "clear"])
                .run()
                .context("Failed to clear pane")?;
        }
        Ok(())
    }

    // === Shell ===

    fn default_shell_fallback(&self) -> &'static str {
        "/bin/sh"
    }

    // === Status ===

    fn set_status(&self, pane_id: &str, icon: &str, _auto_clear_on_focus: bool) -> Result<()> {
        let Some((tab_id, current_name)) = self.tab_for_pane(pane_id)? else {
            warn!(pane_id, "Cannot display status: zellij pane has no tab");
            return Ok(());
        };
        let status_name = tab_name_with_status(&current_name, icon);
        self.rename_tab_by_id(tab_id, &status_name)?;
        Ok(())
    }

    fn clear_status(&self, pane_id: &str) -> Result<()> {
        let Some((tab_id, current_name)) = self.tab_for_pane(pane_id)? else {
            return Ok(());
        };
        if let Some(base_name) = tab_name_without_status(&current_name) {
            self.rename_tab_by_id(tab_id, base_name)?;
        }
        Ok(())
    }

    // === Pane Setup ===

    /// Split a pane in Zellij.
    ///
    /// **Zellij CLI Limitations:**
    /// - `size`/`percentage` are ignored - all splits are 50/50.
    ///
    /// **Returns:** The pane ID from `new-pane` stdout (e.g., "terminal_5").
    fn split_pane(
        &self,
        target_pane_id: &str,
        direction: &SplitDirection,
        cwd: &Path,
        _size: Option<u16>,
        _percentage: Option<u8>,
        command: Option<&str>,
    ) -> Result<String> {
        let target = parse_pane_id(target_pane_id)
            .ok_or_else(|| anyhow!("Invalid pane_id: {}", target_pane_id))?;
        let panes = self.list_panes()?;
        let tab = panes
            .iter()
            .find(|p| p.id == target && !p.is_plugin)
            .and_then(|p| p.tab_id)
            .with_context(|| format!("No Zellij tab for pane {target_pane_id}"))?;
        let active = self.active_tab_id()?;
        if active != tab && self.caps().new_pane_no_focus {
            return self.create_split(direction, cwd, command, tab, Some(target), &panes);
        }

        let result = (|| {
            if active != tab {
                self.go_to_tab_by_id(tab)?;
            }
            let count = panes.iter().filter(|p| p.tab_id == Some(tab)).count();
            self.focus_for_split(tab, target_pane_id, count)?;
            self.create_split(direction, cwd, command, tab, None, &panes)
        })();
        if active != tab {
            self.restore_active_tab(Some(active), tab);
        }
        result
    }

    // === State Reconciliation ===

    fn get_live_pane_info(&self, pane_id: &str) -> Result<Option<LivePaneInfo>> {
        let panes = self.list_panes()?;

        // Extract numeric ID from "terminal_X"
        let numeric_id: u32 =
            parse_pane_id(pane_id).ok_or_else(|| anyhow!("Invalid pane_id: {}", pane_id))?;

        // Find pane by ID
        let pane = match panes.iter().find(|p| p.id == numeric_id && !p.is_plugin) {
            Some(p) => p,
            None => return Ok(None), // Pane doesn't exist
        };

        Ok(Some(self.build_live_pane_info(pane)))
    }

    fn validate_agent_alive(&self, state: &crate::state::AgentState) -> Result<bool> {
        // Check if pane exists
        let pane_info = self.get_live_pane_info(&state.pane_key.pane_id)?;
        let pane_info = match pane_info {
            Some(info) => info,
            None => return Ok(false), // Pane doesn't exist
        };

        // Secondary validation: Check if command matches stored command
        // This detects if the agent process was killed and replaced with something else
        if let Some(ref live_command) = pane_info.current_command
            && !state.command.is_empty()
            && !live_command.is_empty()
        {
            // Extract base command name for comparison
            let expected_base = state
                .command
                .split('/')
                .next_back()
                .unwrap_or(&state.command);
            let actual_base = live_command.split('/').next_back().unwrap_or(live_command);

            if expected_base != actual_base {
                debug!(
                    "Agent validation: command mismatch - expected '{}', got '{}'",
                    expected_base, actual_base
                );
                return Ok(false); // Different command running
            }
        }

        Ok(true) // Agent is valid
    }

    fn get_all_live_pane_info(&self) -> Result<std::collections::HashMap<String, LivePaneInfo>> {
        use std::collections::HashMap;

        let mut result = HashMap::new();

        // Use list-panes to get all panes (not just focused ones)
        let panes = self.list_panes()?;

        for pane in panes {
            // Skip plugin panes, only include terminal panes
            if pane.is_plugin {
                continue;
            }

            let pane_id = format!("terminal_{}", pane.id);
            result.insert(pane_id, self.build_live_pane_info(&pane));
        }

        Ok(result)
    }
}

/// Build the script that closes a tab after `delay`. Closing by ID leaves focus
/// alone; without an ID the tab is focused by name first.
fn delayed_close_script(
    zellij: &str,
    tab_id: Option<&str>,
    full_name: &str,
    delay: Duration,
) -> String {
    let delay_secs = delay.as_secs_f64();
    match tab_id {
        Some(id) => format!("sleep {delay_secs} && {zellij} action close-tab-by-id {id}"),
        None => format!(
            "sleep {delay_secs} && {zellij} action go-to-tab-name '{}' && {zellij} action close-tab",
            full_name.replace('\'', "'\\''"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_close_script_keeps_subsecond_delay() {
        assert_eq!(
            delayed_close_script("zellij", Some("7"), "wm-x", Duration::from_millis(100)),
            "sleep 0.1 && zellij action close-tab-by-id 7"
        );
        assert_eq!(
            delayed_close_script(
                "zellij --session s",
                None,
                "wm-it's",
                Duration::from_millis(1300)
            ),
            "sleep 1.3 && zellij --session s action go-to-tab-name 'wm-it'\\''s' \
             && zellij --session s action close-tab"
        );
    }

    #[test]
    fn split_uses_attached_client_pane_even_with_spaces_in_command() {
        let clients = "CLIENT_ID ZELLIJ_PANE_ID RUNNING_COMMAND\n1 terminal_4 bash -l";
        assert_eq!(client_pane(clients).unwrap(), "terminal_4");
        assert_eq!(
            client_pane(&format!("{clients}\n2 terminal_4 sh")).unwrap(),
            "terminal_4"
        );
        assert!(client_pane(&format!("{clients}\n2 terminal_5 sh")).is_err());
        assert!(client_pane("CLIENT_ID ZELLIJ_PANE_ID RUNNING_COMMAND").is_err());
    }

    #[test]
    fn should_restore_tab_only_when_touched_tab_is_active() {
        assert!(should_restore_tab(Some(5), 1, 5));
        assert!(!should_restore_tab(Some(7), 1, 5));
        assert!(!should_restore_tab(None, 1, 5));
        assert!(!should_restore_tab(Some(1), 1, 1));
    }

    #[test]
    fn help_lists_flag_matches_whole_flags() {
        let help = "      --no-focus   if set\n      --tab-id <TAB_ID>  Target";
        assert!(help_lists_flag(help, "--no-focus"));
        assert!(help_lists_flag(help, "--tab-id"));
        assert!(!help_lists_flag(help, "--tab"));
        assert!(!help_lists_flag("      --no-focus-ever", "--no-focus"));
    }

    #[test]
    fn new_tab_args_respect_focus() {
        assert_eq!(
            new_tab_args("wm-x", "/w", true),
            [
                "action",
                "new-tab",
                "--no-focus",
                "--name",
                "wm-x",
                "--cwd",
                "/w"
            ]
        );
        assert_eq!(
            new_tab_args("wm-x", "/w", false),
            ["action", "new-tab", "--name", "wm-x", "--cwd", "/w"]
        );
    }

    #[test]
    fn new_pane_args_preserve_calling_pane_without_focus() {
        assert_eq!(
            new_pane_args(&SplitDirection::Horizontal, "/w", true),
            [
                "action",
                "new-pane",
                "--no-focus",
                "--direction",
                "right",
                "--cwd",
                "/w"
            ]
        );
        assert_eq!(
            new_pane_args(&SplitDirection::Stacked, "/w", false),
            ["action", "new-pane", "--stacked", "--cwd", "/w"]
        );
    }

    #[test]
    fn placement_other_than_after_current_appends() {
        // Pure: these arms must not query zellij.
        let backend = ZellijBackend::for_session("unused");
        for placement in [WindowPlacement::Rightmost, WindowPlacement::AfterIndex(3)] {
            assert_eq!(
                backend.resolve_window_placement_target(placement).unwrap(),
                None
            );
        }
    }

    fn test_pane(id: u32, is_plugin: bool, tab_id: Option<u32>) -> PaneInfo {
        PaneInfo {
            id,
            is_plugin,
            is_focused: false,
            is_floating: false,
            terminal_command: None,
            pane_command: None,
            pane_cwd: None,
            tab_id,
            tab_name: String::new(),
            tab_position: None,
            pane_x: None,
            pane_y: None,
            pane_columns: None,
            pane_rows: None,
            title: String::new(),
            plugin_url: None,
        }
    }

    // === parse_pane_id ===

    #[test]
    fn parse_pane_id_valid() {
        assert_eq!(parse_pane_id("terminal_0"), Some(0));
        assert_eq!(parse_pane_id("terminal_1"), Some(1));
        assert_eq!(parse_pane_id("terminal_42"), Some(42));
        assert_eq!(parse_pane_id("terminal_999"), Some(999));
    }

    #[test]
    fn parse_pane_id_invalid_prefix() {
        assert_eq!(parse_pane_id("plugin_1"), None);
        assert_eq!(parse_pane_id("pane_1"), None);
        assert_eq!(parse_pane_id("1"), None);
        assert_eq!(parse_pane_id(""), None);
    }

    #[test]
    fn parse_pane_id_non_numeric() {
        assert_eq!(parse_pane_id("terminal_abc"), None);
        assert_eq!(parse_pane_id("terminal_"), None);
        assert_eq!(parse_pane_id("terminal_1.5"), None);
        assert_eq!(parse_pane_id("terminal_-1"), None);
    }

    #[test]
    fn bound_session_is_the_backend_instance() {
        let backend = ZellijBackend::for_session("dev session");
        assert_eq!(backend.instance_id(), "dev session");
        assert_eq!(backend.shell_command(), "zellij --session 'dev session'");
        assert!(backend.is_inside_session());
    }

    #[test]
    fn live_pane_info_uses_stable_tab_identity() {
        let backend = ZellijBackend::for_session("dev");
        let mut pane = test_pane(7, false, Some(42));
        pane.tab_position = Some(3);
        pane.tab_name = "feature".to_string();

        let info = backend.build_live_pane_info(&pane);

        assert_eq!(info.session.as_deref(), Some("dev"));
        assert_eq!(info.window.as_deref(), Some("feature"));
        assert_eq!(info.window_id.as_deref(), Some("42"));
        assert_eq!(info.window_index, Some(3));
    }

    // === normalize_terminal_pane_id ===

    #[test]
    fn normalize_terminal_pane_id_accepts_terminal_id() {
        assert_eq!(
            normalize_terminal_pane_id("terminal_42\n"),
            Some("terminal_42".to_string())
        );
    }

    #[test]
    fn normalize_terminal_pane_id_accepts_bare_numeric_id() {
        assert_eq!(
            normalize_terminal_pane_id("42"),
            Some("terminal_42".to_string())
        );
    }

    #[test]
    fn normalize_terminal_pane_id_rejects_empty_or_plugin_ids() {
        assert_eq!(normalize_terminal_pane_id(""), None);
        assert_eq!(normalize_terminal_pane_id("plugin_42"), None);
    }

    #[test]
    fn pane_navigation_uses_target_tab_focus() {
        let mut other_tab_focus = test_pane(1, false, Some(3));
        other_tab_focus.is_focused = true;
        let mut target_tab_focus = test_pane(10, false, Some(7));
        target_tab_focus.is_focused = true;
        let target = test_pane(11, false, Some(7));

        assert_eq!(
            pane_navigation(&[other_tab_focus, target_tab_focus, target], 11).unwrap(),
            (7, 1)
        );
    }

    // === find_created_terminal_pane_id ===

    #[test]
    fn find_created_terminal_pane_id_finds_new_terminal_in_target_tab() {
        let before_ids = HashSet::from([1, 2]);
        let panes = vec![
            test_pane(1, false, Some(7)),
            test_pane(2, false, Some(7)),
            test_pane(3, false, Some(7)),
            test_pane(4, false, Some(8)),
            test_pane(5, true, Some(7)),
        ];

        assert_eq!(
            find_created_terminal_pane_id(&before_ids, &panes, Some(7), None),
            Some("terminal_3".to_string())
        );
    }

    #[test]
    fn find_created_terminal_pane_id_matches_command_with_higher_id_intruder() {
        let before_ids = HashSet::from([1]);
        let mut created = test_pane(2, false, Some(7));
        created.terminal_command =
            Some("sh -c echo ready > /tmp/workmux_pipe_1; exec '/bin/sh' -l".to_string());
        let mut intruder = test_pane(3, false, Some(7));
        intruder.terminal_command = Some("sh -c exec unrelated-command".to_string());

        assert_eq!(
            find_created_terminal_pane_id(
                &before_ids,
                &[created, intruder],
                Some(7),
                Some("echo ready > /tmp/workmux_pipe_1; exec '/bin/sh' -l"),
            ),
            Some("terminal_2".to_string())
        );
    }

    #[test]
    fn find_created_terminal_pane_id_rejects_ambiguous_new_panes() {
        let before_ids = HashSet::from([1]);
        let panes = vec![test_pane(2, false, Some(7)), test_pane(3, false, Some(7))];

        assert_eq!(
            find_created_terminal_pane_id(&before_ids, &panes, Some(7), None),
            None
        );
    }

    #[test]
    fn find_created_terminal_pane_id_returns_none_without_new_terminal() {
        let before_ids = HashSet::from([1, 2]);
        let panes = vec![
            test_pane(1, false, Some(7)),
            test_pane(2, false, Some(7)),
            test_pane(3, true, Some(7)),
        ];

        assert_eq!(
            find_created_terminal_pane_id(&before_ids, &panes, Some(7), None),
            None
        );
    }

    #[test]
    fn pane_table_keeps_spaced_names_and_rejects_unknown_shapes() {
        let tabs = [TabInfo {
            tab_id: 4,
            position: 1,
            name: "wm feature one".to_string(),
            active: true,
        }];
        let output = "TAB_ID  TAB_POS  TAB_NAME  PANE_ID  TYPE  TITLE  FOCUSED  FLOATING  EXITED  X  Y  ROWS  COLS\n\
            4  1  wm feature one  plugin_0  plugin  tab-bar  false  false  false  0  0  1  80\n\
            4  1  wm feature one  terminal_7  terminal  sleep  300  true  false  false  24  1  43  56\n";

        let panes = parse_pane_table(output, &tabs).unwrap();
        assert_eq!(panes.len(), 1);
        let (tab_id, pane) = &panes[0];
        assert_eq!(*tab_id, 4);
        assert_eq!(pane.pane_id, "terminal_7");
        assert_eq!(pane.title, "sleep  300");
        assert!(pane.is_focused && !pane.is_floating);
        assert_eq!(
            (pane.pane_x, pane.pane_y, pane.pane_rows, pane.pane_columns),
            (Some(24), Some(1), Some(43), Some(56))
        );

        assert!(parse_pane_table("[]", &tabs).is_none());
        let unknown_tab = output.replace("\n4  1", "\n5  1");
        assert!(parse_pane_table(&unknown_tab, &tabs).is_none());
    }

    #[test]
    fn query_json_with_retry_accepts_eventual_json() {
        let mut outputs = ["", "[]"].into_iter();
        let parsed: Vec<PaneInfo> = query_json_with_retry(
            || Ok(outputs.next().unwrap().to_string()),
            "parse panes",
            Duration::ZERO,
        )
        .unwrap();

        assert!(parsed.is_empty());
    }

    #[test]
    fn query_json_with_retry_reports_final_parse_error() {
        let error = query_json_with_retry::<Vec<PaneInfo>, _>(
            || Ok(String::new()),
            "parse panes",
            Duration::ZERO,
        )
        .unwrap_err();

        assert!(error.to_string().contains("parse panes"));
    }

    #[test]
    fn query_text_with_retry_retries_empty_output() {
        let mut outputs = ["", "", "layout {}"].into_iter();
        let output =
            query_text_with_retry(|| Ok(outputs.next().unwrap().to_string()), Duration::ZERO)
                .unwrap();

        assert_eq!(output, "layout {}");
    }

    #[test]
    fn query_text_with_retry_returns_empty_after_all_attempts() {
        let mut calls = 0;
        let output = query_text_with_retry(
            || {
                calls += 1;
                Ok(String::new())
            },
            Duration::ZERO,
        )
        .unwrap();

        assert!(output.is_empty());
        assert_eq!(calls, 5);
    }

    // === extract_base_command ===

    #[test]
    fn extract_base_command_full_path() {
        assert_eq!(extract_base_command(Some("/usr/bin/bash"), None), "bash");
    }

    #[test]
    fn extract_base_command_with_args() {
        assert_eq!(
            extract_base_command(Some("/usr/bin/bash --login -i"), None),
            "bash"
        );
    }

    #[test]
    fn extract_base_command_bare_name() {
        assert_eq!(extract_base_command(Some("zsh"), None), "zsh");
    }

    #[test]
    fn extract_base_command_prefers_pane_command() {
        assert_eq!(extract_base_command(Some("fish"), Some("bash")), "fish");
    }

    #[test]
    fn extract_base_command_falls_back_to_terminal_command() {
        assert_eq!(extract_base_command(None, Some("/bin/zsh")), "zsh");
    }

    #[test]
    fn extract_base_command_both_none() {
        assert_eq!(extract_base_command(None, None), "");
    }

    #[test]
    fn extract_base_command_empty_strings() {
        assert_eq!(extract_base_command(Some(""), None), "");
    }

    // === parse_tab_name_from_output ===

    #[test]
    fn parse_tab_name_standard() {
        let output = "name: Tab #1\nid: 0\nposition: 0\n";
        assert_eq!(
            parse_tab_name_from_output(output),
            Some("Tab #1".to_string())
        );
    }

    #[test]
    fn parse_tab_name_custom_name() {
        let output = "name: my-worktree\nid: 3\nposition: 2\n";
        assert_eq!(
            parse_tab_name_from_output(output),
            Some("my-worktree".to_string())
        );
    }

    #[test]
    fn parse_tab_name_with_spaces() {
        let output = "name: My Project Tab\nid: 1\nposition: 0\n";
        assert_eq!(
            parse_tab_name_from_output(output),
            Some("My Project Tab".to_string())
        );
    }

    #[test]
    fn parse_tab_name_empty_output() {
        assert_eq!(parse_tab_name_from_output(""), None);
    }

    #[test]
    fn parse_tab_name_no_name_field() {
        let output = "id: 0\nposition: 0\n";
        assert_eq!(parse_tab_name_from_output(output), None);
    }

    #[test]
    fn parse_tab_name_name_field_in_middle() {
        let output = "id: 5\nname: middle-tab\nposition: 3\nactive: true\n";
        assert_eq!(
            parse_tab_name_from_output(output),
            Some("middle-tab".to_string())
        );
    }

    #[test]
    fn status_tab_name_is_replaced_without_accumulating_icons() {
        let working = tab_name_with_status("wm-feature", "🤖");
        let waiting = tab_name_with_status(&working, "💬");

        assert_eq!(tab_name_without_status(&waiting), Some("wm-feature"));
        assert!(waiting.contains("💬"));
        assert!(!waiting.contains("🤖"));
    }

    #[test]
    fn status_tab_name_is_hidden_from_canonical_identity() {
        let status_name = tab_name_with_status("wm-feature", "🤖");

        assert_eq!(canonical_tab_name(&status_name), "wm-feature");
        assert_eq!(canonical_tab_name("wm-feature ✅"), "wm-feature ✅");
    }

    #[test]
    fn status_tab_name_strips_tmux_styles() {
        let name = tab_name_with_status("wm-feature", "#[fg=#a6e3a1]✅#[fg=default]");

        assert!(name.contains("✅"));
        assert!(!name.contains("#["));
        assert_eq!(tab_name_without_status(&name), Some("wm-feature"));
    }

    #[test]
    fn unmarked_tab_name_is_not_owned_by_workmux_status() {
        assert_eq!(tab_name_without_status("wm-feature ✅"), None);
    }

    // === zellij_new_pane_direction_args ===

    #[test]
    fn new_pane_direction_args_horizontal() {
        assert_eq!(
            zellij_new_pane_direction_args(&SplitDirection::Horizontal),
            &["--direction", "right"]
        );
    }

    #[test]
    fn new_pane_direction_args_vertical() {
        assert_eq!(
            zellij_new_pane_direction_args(&SplitDirection::Vertical),
            &["--direction", "down"]
        );
    }

    #[test]
    fn new_pane_direction_args_stacked() {
        assert_eq!(
            zellij_new_pane_direction_args(&SplitDirection::Stacked),
            &["--stacked"]
        );
    }

    // === PaneInfo deserialization ===

    #[test]
    fn pane_info_deserialize_full() {
        let json = r#"{
            "id": 5,
            "is_plugin": false,
            "is_focused": true,
            "terminal_command": "/bin/bash",
            "pane_command": "/usr/bin/fish",
            "pane_cwd": "/home/user/project",
            "tab_id": 2,
            "tab_name": "my-tab",
            "title": "fish"
        }"#;

        let pane: PaneInfo = serde_json::from_str(json).unwrap();
        assert_eq!(pane.id, 5);
        assert!(!pane.is_plugin);
        assert!(pane.is_focused);
        assert_eq!(pane.terminal_command.as_deref(), Some("/bin/bash"));
        assert_eq!(pane.pane_command.as_deref(), Some("/usr/bin/fish"));
        assert_eq!(pane.pane_cwd.as_deref(), Some("/home/user/project"));
        assert_eq!(pane.tab_id, Some(2));
        assert_eq!(pane.tab_name, "my-tab");
        assert_eq!(pane.title, "fish");
    }

    #[test]
    fn pane_info_deserialize_minimal() {
        // Only required fields; optional fields use serde defaults
        let json = r#"{
            "id": 0,
            "is_plugin": true,
            "is_focused": false,
            "terminal_command": null
        }"#;

        let pane: PaneInfo = serde_json::from_str(json).unwrap();
        assert_eq!(pane.id, 0);
        assert!(pane.is_plugin);
        assert!(!pane.is_focused);
        assert!(pane.terminal_command.is_none());
        assert!(pane.pane_command.is_none());
        assert!(pane.pane_cwd.is_none());
        assert!(pane.tab_id.is_none());
        assert_eq!(pane.tab_name, "");
        assert_eq!(pane.title, "");
    }

    #[test]
    fn pane_info_deserialize_list() {
        let json = r#"[
            {"id": 1, "is_plugin": false, "is_focused": true, "terminal_command": "bash", "tab_name": "tab1"},
            {"id": 2, "is_plugin": true, "is_focused": false, "terminal_command": null, "tab_name": "tab1"}
        ]"#;

        let panes: Vec<PaneInfo> = serde_json::from_str(json).unwrap();
        assert_eq!(panes.len(), 2);
        assert_eq!(panes[0].id, 1);
        assert!(!panes[0].is_plugin);
        assert_eq!(panes[1].id, 2);
        assert!(panes[1].is_plugin);
    }

    #[test]
    fn env_pane_belongs_to_cases() {
        assert!(env_pane_belongs_to(Some("a"), Some("a")));
        assert!(!env_pane_belongs_to(Some("a"), Some("b")));
        assert!(!env_pane_belongs_to(Some("a"), None));
        assert!(env_pane_belongs_to(None, None));
        assert!(env_pane_belongs_to(None, Some("a")));
    }

    #[test]
    fn tab_moves_needed_cases() {
        assert_eq!(tab_moves_needed(0, 3), 2);
        assert_eq!(tab_moves_needed(2, 3), 0);
        assert_eq!(tab_moves_needed(3, 1), 0);
        assert_eq!(tab_moves_needed(0, 0), 0);
    }

    // === TabInfo deserialization ===

    #[test]
    fn tab_info_deserialize() {
        let json = r#"{
            "tab_id": 3,
            "position": 1,
            "name": "workmux-feature",
            "active": true
        }"#;

        let tab: TabInfo = serde_json::from_str(json).unwrap();
        assert_eq!(tab.tab_id(), 3);
        assert_eq!(tab.position, 1);
        assert_eq!(tab.name, "workmux-feature");
        assert!(tab.active);
    }

    #[test]
    fn tab_info_deserialize_list() {
        let json = r#"[
            {"tab_id": 0, "position": 0, "name": "Tab #1", "active": true},
            {"tab_id": 1, "position": 1, "name": "my-feature", "active": false}
        ]"#;

        let tabs: Vec<TabInfo> = serde_json::from_str(json).unwrap();
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[0].tab_id(), 0);
        assert_eq!(tabs[0].name, "Tab #1");
        assert!(tabs[0].active);
        assert_eq!(tabs[1].tab_id(), 1);
        assert_eq!(tabs[1].name, "my-feature");
        assert!(!tabs[1].active);
    }
}
