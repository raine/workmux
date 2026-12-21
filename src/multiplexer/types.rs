//! Shared types for multiplexer backends.
//!
//! These types are used by both the tmux and WezTerm backends.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WindowTarget {
    pub full_name: String,
    pub parent_session: Option<String>,
    pub window_id: Option<String>,
}

impl WindowTarget {
    pub fn new(full_name: String, parent_session: Option<String>) -> Self {
        Self {
            full_name,
            parent_session,
            window_id: None,
        }
    }

    pub fn with_id(full_name: String, parent_session: Option<String>, window_id: String) -> Self {
        Self {
            full_name,
            parent_session,
            window_id: Some(window_id),
        }
    }

    pub fn parent_session(&self) -> Option<&str> {
        self.parent_session.as_deref()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedWindowTarget {
    pub target: WindowTarget,
    pub is_primary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowOwnershipRecord {
    pub window_id: String,
    pub window_name: String,
    pub session_name: String,
    pub token: Option<String>,
    pub pane_path: PathBuf,
}

/// How (if at all) to resume an existing agent conversation when launching.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ResumeMode {
    /// Don't resume any conversation
    #[default]
    None,
    /// Resume the most recent conversation (agent's --continue flag)
    Continue,
    /// Resume a specific forked session by UUID
    ForkSession(String),
    /// Resume the recorded conversation `id` of `agent` in the first pane
    /// running that agent. Other agent panes, and that pane when the agent
    /// cannot resume by ID or no longer has the conversation for the launch
    /// directory, resume as with `Continue`.
    Session { agent: String, id: String },
}

/// Agent status representing the current state of an agent.
///
/// Stored as lowercase strings in JSON (e.g., "working", "waiting", "done").
/// Icons are resolved at display time from config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentStatus {
    /// Agent is actively processing
    Working,
    /// Agent needs user input
    Waiting,
    /// Agent has finished
    Done,
}

impl AgentStatus {
    /// The status as commands take and print it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Done => "done",
        }
    }
}

/// Information about a specific pane running a workmux agent
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPane {
    /// Session name (tmux session or WezTerm workspace)
    pub session: String,
    /// Window name (e.g., wm-feature-auth)
    pub window_name: String,
    /// Pane ID (e.g., %0 for tmux, numeric for WezTerm)
    pub pane_id: String,
    /// Stable window ID (e.g., @42 in tmux). Empty when not yet resolved.
    #[serde(default)]
    pub window_id: String,
    /// Window index as shown in the multiplexer's window list (e.g., 3 for
    /// tmux window `3:wm-feature-auth`). Refreshed from the live tmux poll
    /// because indexes change on renumber/move. `None` on backends without
    /// window indexes.
    #[serde(default)]
    pub window_index: Option<u32>,
    /// Working directory path of the pane
    pub path: PathBuf,
    /// Pane title (set by Claude Code to show session summary)
    pub pane_title: Option<String>,
    /// Current agent status
    pub status: Option<AgentStatus>,
    /// Unix timestamp when status was last set
    pub status_ts: Option<u64>,
    /// Unix timestamp when the agent entered its sidebar activity state.
    #[serde(default)]
    pub activity_ts: Option<u64>,
    /// Unix timestamp of last state update (any RPC call, not just status change).
    /// Used by the inactivity tracker to detect when an agent resumes working.
    #[serde(default)]
    pub updated_ts: Option<u64>,
    /// Foreground command of the agent's pane (e.g., "node", "zsh").
    /// Only populated for the tmux backend; other backends pass `None` because
    /// no equivalent signal exists for distinguishing auto-tracked window names
    /// from user-set ones. Used by the sidebar identity resolver.
    #[serde(default)]
    pub window_cmd: Option<String>,
    /// The agent command that launched this pane (e.g., "claude --verbose").
    /// Used for agent identity classification in the sidebar.
    #[serde(default)]
    pub agent_command: Option<String>,
    /// Cached agent identity (canonical profile name) classified at status-hook time.
    /// See `crate::agent_identity::classify_agent_kind`. The sidebar consults this
    /// before falling back to stem-based profile resolution.
    #[serde(default)]
    pub agent_kind: Option<String>,
    /// Latest user prompt captured from the agent's hooks.
    #[serde(default)]
    pub prompt: Option<String>,
    /// Set when the agent runs in a remote workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteAgent>,
}

/// The pane of a remote workspace a local attach pane relays.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RemoteRef {
    /// Remote name from `remotes:`.
    pub remote: String,
    pub ws_id: String,
    pub ex_id: String,
    /// Index of the configured pane.
    pub pane: usize,
}

/// A remote agent as views show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAgent {
    #[serde(flatten)]
    pub at: RemoteRef,
    #[serde(default)]
    pub handle: String,
    /// Main worktree of the local repository the workspace belongs to.
    #[serde(default)]
    pub project_root: PathBuf,
    /// ssh destination of the remote, for display.
    #[serde(default)]
    pub host: String,
    /// Whether a local pane relays this agent; detached rows have no pane.
    #[serde(default)]
    pub attached: bool,
    /// Whether the remote answered within the heartbeat deadline.
    #[serde(default)]
    pub connected: bool,
    /// When the remote last answered (laptop clock).
    #[serde(default)]
    pub last_seen: Option<u64>,
    /// Git status of the workspace on the node, as last observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<crate::git::GitStatus>,
    /// Why the execution ended under the agent, as the remote last said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<EndReason>,
}

/// Why a remote execution ended without anyone stopping it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    /// The remote host rebooted.
    HostReboot,
}

impl EndReason {
    /// How `list` and `status` show the agent of an ended execution.
    pub fn label(self) -> &'static str {
        match self {
            Self::HostReboot => "exited (host rebooted)",
        }
    }
}

impl RemoteAgent {
    pub fn new(at: RemoteRef) -> Self {
        Self {
            at,
            handle: String::new(),
            project_root: PathBuf::new(),
            host: String::new(),
            attached: true,
            connected: false,
            last_seen: None,
            git: None,
            ended: None,
        }
    }
}

impl AgentPane {
    /// Timestamp used for recency ordering and age-based staleness.
    pub fn activity_ts(&self) -> Option<u64> {
        self.activity_ts
            .or(self.status_ts)
            .or_else(|| self.status.is_none().then_some(self.updated_ts).flatten())
    }
}

/// Parameters for creating a new window/tab
#[derive(Debug, Clone)]
pub struct CreateWindowParams<'a> {
    /// Prefix for the window name (e.g., "wm-")
    pub prefix: &'a str,
    /// Base window name
    pub name: &'a str,
    /// Working directory for the window
    pub cwd: &'a std::path::Path,
    /// Optional tmux window target (ID or `session:index`) to insert after
    pub after_window: Option<&'a str>,
    /// Whether the new window will be focused. `false` asks backends that can
    /// to create it without stealing focus (currently only Zellij).
    pub focus: bool,
}

/// Parameters for creating a new session
#[derive(Debug, Clone)]
pub struct CreateSessionParams<'a> {
    /// Prefix for the session name (e.g., "wm-")
    pub prefix: &'a str,
    /// Base session name
    pub name: &'a str,
    /// Working directory for the session's initial window
    pub cwd: &'a std::path::Path,
    /// Optional name for the initial window. If None, tmux auto-names it.
    pub initial_window_name: Option<&'a str>,
}

/// Parameters for creating a new window within an existing session
#[derive(Debug, Clone)]
pub struct CreateWindowInSessionParams<'a> {
    /// Full session name (already prefixed, e.g., "wm-feature-auth")
    pub session_name: &'a str,
    /// Optional window name. If None, tmux auto-names based on running command.
    pub name: Option<&'a str>,
    /// Working directory for the window
    pub cwd: &'a std::path::Path,
}

/// Result of setting up panes in a window
#[derive(Debug, Clone)]
pub struct PaneSetupResult {
    /// The ID of the pane that should receive focus
    pub focus_pane_id: String,
    /// The ID of the pane that should be zoomed, if any
    pub zoom_pane_id: Option<String>,
}

/// Options for pane setup
#[derive(Debug, Clone)]
pub struct PaneSetupOptions<'a> {
    /// Whether to run commands in the panes
    pub run_commands: bool,
    /// Path to the prompt file for agent panes
    pub prompt_file_path: Option<&'a std::path::Path>,
    /// Root of the worktree (for sandbox mounting). May differ from working_dir in monorepos.
    pub worktree_root: Option<&'a std::path::Path>,
    /// Pre-booted Lima VM name (if sandbox backend is Lima and VM was booted before window creation)
    pub lima_vm_name: Option<&'a str>,
    /// How to resume a conversation (continue last, fork specific session, or none).
    pub resume_mode: ResumeMode,
    /// Shell-quoted words that replace `workmux sandbox run` in wrapped panes.
    pub sandbox_supervisor: Option<&'a str>,
    /// Directory put first on every pane shell's `PATH`, so commands typed
    /// in the pane find it too.
    pub path_prefix: Option<&'a std::path::Path>,
}

/// Backend type for multiplexer selection
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendType {
    /// tmux backend (default)
    #[default]
    Tmux,
    /// WezTerm backend
    WezTerm,
    /// Kitty backend
    Kitty,
    /// Zellij backend
    Zellij,
    /// Rex backend
    Rex,
}

impl std::fmt::Display for BackendType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BackendType::Tmux => write!(f, "tmux"),
            BackendType::WezTerm => write!(f, "wezterm"),
            BackendType::Kitty => write!(f, "kitty"),
            BackendType::Zellij => write!(f, "zellij"),
            BackendType::Rex => write!(f, "rex"),
        }
    }
}

impl BackendType {
    /// Every backend, in the order they are listed to users.
    pub const ALL: [BackendType; 5] = [
        BackendType::Tmux,
        BackendType::WezTerm,
        BackendType::Kitty,
        BackendType::Zellij,
        BackendType::Rex,
    ];

    /// The accepted `WORKMUX_BACKEND` values, as "tmux|wezterm|...".
    pub fn expected_names() -> String {
        Self::ALL
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("|")
    }
}

impl std::str::FromStr for BackendType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let wanted = s.to_lowercase();
        Self::ALL
            .into_iter()
            .find(|backend| backend.to_string() == wanted)
            .ok_or_else(|| format!("unknown backend: {}", wanted))
    }
}

/// Pane information and the server lifecycle observed for state persistence.
#[derive(Debug)]
pub struct LivePaneSnapshot {
    pub pane: LivePaneInfo,
    pub boot_id: Option<String>,
}

/// Live pane information from the multiplexer (used for reconciliation).
///
/// Contains current state of a pane as queried from the multiplexer,
/// used to validate stored state against actual pane state.
#[derive(Debug, Clone)]
pub struct LivePaneInfo {
    /// PID of the pane's shell process (None if backend doesn't expose PIDs)
    pub pid: Option<u32>,

    /// Current foreground command (e.g., "node", "zsh"). None if backend doesn't expose it.
    pub current_command: Option<String>,

    /// Working directory
    pub working_dir: PathBuf,

    /// Pane title (if set)
    pub title: Option<String>,

    /// Session name (tmux session or WezTerm workspace)
    pub session: Option<String>,

    /// Window name
    pub window: Option<String>,

    /// Stable session ID for backends that expose one.
    pub session_id: Option<String>,

    /// Stable window ID for backends that expose one.
    pub window_id: Option<String>,

    /// Window index as shown in the tmux status bar. None for backends that
    /// do not number their windows.
    pub window_index: Option<u32>,
}
