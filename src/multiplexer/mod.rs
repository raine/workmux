//! Multiplexer abstraction layer for terminal multiplexer backends.
//!
//! This module provides a trait-based abstraction that allows workmux to work
//! with different terminal multiplexers (tmux, WezTerm) interchangeably.

pub mod agent;
pub mod conversation;
pub mod handle;
pub mod handshake;
pub mod kitty;
pub mod rex;
pub mod tmux;
pub mod types;
pub mod util;
pub mod wezterm;
pub mod zellij;

use anyhow::{Context, Result, anyhow};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

pub use handle::MuxHandle;
pub use handshake::PaneHandshake;
pub use tmux::TmuxBackend;
pub use types::*;

use crate::config::{Config, PaneConfig, SplitDirection, WindowPlacement};

pub const STATUS_TARGET_BACKEND_ENV: &str = "WORKMUX_STATUS_BACKEND";
pub const STATUS_TARGET_INSTANCE_ENV: &str = "WORKMUX_STATUS_INSTANCE";
pub const STATUS_TARGET_PANE_ENV: &str = "WORKMUX_STATUS_PANE_ID";

/// A shell statement that puts `dir` first on the pane shell's `PATH`.
fn export_path_prefix(dir: &Path) -> String {
    format!(
        "export PATH={}:\"$PATH\"",
        agent::shell_quote(&dir.to_string_lossy())
    )
}

fn command_with_status_target(
    command: &str,
    backend: &str,
    instance: &str,
    pane_id: &str,
) -> String {
    format!(
        "env {}={} {}={} {}={} {}",
        STATUS_TARGET_BACKEND_ENV,
        agent::shell_quote(backend),
        STATUS_TARGET_INSTANCE_ENV,
        agent::shell_quote(instance),
        STATUS_TARGET_PANE_ENV,
        agent::shell_quote(pane_id),
        command
    )
}

fn adoption_targets(
    records: Vec<WindowOwnershipRecord>,
    expected_full_name: &str,
    parent_session: Option<&str>,
    worktree_path: &Path,
) -> Vec<OwnedWindowTarget> {
    let canonical_worktree = crate::util::canon_or_self(worktree_path);
    let duplicate_prefix = format!("{expected_full_name}-");
    let mut candidates: HashMap<String, OwnedWindowTarget> = HashMap::new();

    for record in records {
        if record.token.is_some()
            || parent_session.is_some_and(|parent| record.session_name != parent)
        {
            continue;
        }

        let name_matches = record.window_name == expected_full_name
            || record
                .window_name
                .strip_prefix(&duplicate_prefix)
                .is_some_and(|suffix| {
                    !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
                });
        if !name_matches {
            continue;
        }

        let pane_path = crate::util::canon_or_self(&record.pane_path);
        if pane_path != canonical_worktree && !pane_path.starts_with(&canonical_worktree) {
            continue;
        }

        let is_primary = record.window_name == expected_full_name;
        candidates
            .entry(record.window_id.clone())
            .or_insert_with(|| OwnedWindowTarget {
                target: WindowTarget::with_id(
                    record.window_name,
                    Some(record.session_name),
                    record.window_id,
                ),
                is_primary,
            });
    }

    let mut names = HashMap::<String, String>::new();
    for (window_id, candidate) in &candidates {
        if names
            .insert(candidate.target.full_name.clone(), window_id.clone())
            .is_some_and(|existing_id| existing_id != *window_id)
        {
            return Vec::new();
        }
    }

    let mut candidates: Vec<_> = candidates.into_values().collect();
    candidates.sort_by(|a, b| {
        a.target
            .full_name
            .cmp(&b.target.full_name)
            .then_with(|| a.target.window_id.cmp(&b.target.window_id))
    });
    candidates
}

/// Main trait for terminal multiplexer backends.
///
/// Implementations must be Send + Sync to allow sharing via Arc<dyn Multiplexer>.
pub trait Multiplexer: Send + Sync {
    /// Returns the name of this backend (e.g., "tmux", "wezterm")
    fn name(&self) -> &'static str;

    // === Server/Session ===

    /// Check if the multiplexer server is running
    fn is_running(&self) -> Result<bool>;

    fn current_window_id(&self) -> Result<Option<String>> {
        Ok(None)
    }

    fn rightmost_window_id(&self) -> Result<Option<String>> {
        Ok(None)
    }

    fn resolve_window_placement_target(
        &self,
        placement: WindowPlacement,
    ) -> Result<Option<String>> {
        match placement {
            WindowPlacement::AfterCurrent => self.current_window_id(),
            WindowPlacement::Rightmost => self.rightmost_window_id(),
            WindowPlacement::AfterIndex(_) => Ok(None),
        }
    }

    fn current_session_id(&self) -> Result<Option<String>> {
        Ok(None)
    }

    fn shell_close_window_by_id_guard_cmd(&self, id: &str) -> Result<String> {
        let _ = id;
        Err(anyhow!(
            "Closing windows by stable ID is not supported by the {} backend",
            self.name()
        ))
    }

    fn shell_close_session_by_id_guard_cmd(
        &self,
        id: &str,
        preferred_session: Option<&str>,
    ) -> Result<String> {
        let _ = (id, preferred_session);
        Err(anyhow!(
            "Closing sessions by stable ID is not supported by the {} backend",
            self.name()
        ))
    }

    /// Get the current pane ID from environment (TMUX_PANE or WEZTERM_PANE)
    fn current_pane_id(&self) -> Option<String>;

    /// Query the active pane ID directly from the multiplexer.
    /// More reliable than current_pane_id() in run-shell contexts (keybindings)
    /// where the env var may be stale or missing.
    fn active_pane_id(&self) -> Option<String>;

    /// Get the working directory of the active pane in the current client's session
    fn get_client_active_pane_path(&self) -> Result<PathBuf>;

    /// Like [`Self::get_client_active_pane_path`], reusing an existing live pane
    /// snapshot when the backend can resolve the active pane from it.
    fn client_active_pane_path_from(
        &self,
        _live_panes: &std::collections::HashMap<String, LivePaneInfo>,
    ) -> Result<PathBuf> {
        self.get_client_active_pane_path()
    }

    // === Window/Tab Management ===

    /// Create a new window/tab with the given parameters.
    /// Returns: Window identifier (pane ID for tmux/WezTerm, tab name for Zellij)
    fn create_window(&self, params: CreateWindowParams) -> Result<String>;

    /// Create a new session with the given parameters.
    /// Returns the initial pane ID of the new session.
    /// For backends that don't support sessions (e.g., WezTerm), this may create a workspace.
    fn create_session(&self, params: CreateSessionParams) -> Result<String>;

    /// Create a new window within an existing session.
    /// Returns the pane ID of the new window's initial pane.
    /// Only supported by backends with session support (tmux).
    fn create_window_in_session(&self, params: CreateWindowInSessionParams) -> Result<String> {
        let _ = params;
        Err(anyhow!(
            "Multi-window sessions are not supported by the {} backend",
            self.name()
        ))
    }

    fn supports_window_ownership(&self) -> bool {
        false
    }

    fn set_window_ownership(&self, pane_id: &str, token: &str, is_primary: bool) -> Result<()> {
        let _ = (pane_id, token, is_primary);
        Ok(())
    }

    fn owned_window_targets(&self, token: &str) -> Result<Vec<OwnedWindowTarget>> {
        let _ = token;
        Ok(Vec::new())
    }

    fn owned_window_tokens(&self) -> Result<HashSet<String>> {
        Ok(HashSet::new())
    }

    fn window_ownership_records(&self) -> Result<Vec<WindowOwnershipRecord>> {
        Ok(Vec::new())
    }

    fn resolve_owned_window_targets(
        &self,
        token: &str,
        expected_full_name: &str,
        parent_session: Option<&str>,
        worktree_path: &Path,
    ) -> Result<Vec<OwnedWindowTarget>> {
        let owned = self.owned_window_targets(token)?;
        if !owned.is_empty() {
            return Ok(owned);
        }

        let adopted = adoption_targets(
            self.window_ownership_records()?,
            expected_full_name,
            parent_session,
            worktree_path,
        );
        for window in &adopted {
            let window_id = window
                .target
                .window_id
                .as_deref()
                .expect("adopted windows have stable IDs");
            self.set_window_ownership(window_id, token, window.is_primary)?;
        }
        Ok(adopted)
    }

    /// Switch to a session by prefix and name.
    /// For tmux, this switches the client to the session.
    /// For WezTerm, this may switch to a workspace.
    fn switch_to_session(&self, prefix: &str, name: &str) -> Result<()>;

    /// Check if a session exists by its full name.
    fn session_exists(&self, _full_name: &str) -> Result<bool> {
        Ok(false)
    }

    /// Kill a session by its full name (including prefix).
    fn kill_session(&self, _full_name: &str) -> Result<()> {
        Ok(())
    }

    /// Kill a session, preferring a destination for clients being relocated.
    fn kill_session_to(&self, full_name: &str, destination: Option<&str>) -> Result<()> {
        let _ = destination;
        self.kill_session(full_name)
    }

    /// Kill a window by its full name (including prefix)
    fn kill_window(&self, full_name: &str) -> Result<()>;

    fn kill_window_target(&self, target: &WindowTarget) -> Result<()> {
        self.kill_window(&target.full_name)
    }

    /// Rename a window from its full name to a new full name.
    ///
    /// Default implementation returns an error. Backends that support
    /// rename (tmux) override this.
    fn rename_window(&self, old_full_name: &str, new_full_name: &str) -> Result<()> {
        let _ = (old_full_name, new_full_name);
        Err(anyhow!(
            "Renaming windows is not supported by the {} backend",
            self.name()
        ))
    }

    fn rename_window_at_pane(&self, pane_id: &str, new_name: &str) -> Result<()> {
        let _ = (pane_id, new_name);
        Err(anyhow!(
            "Renaming windows by pane is not supported by the {} backend",
            self.name()
        ))
    }

    /// Rename a session from its full name to a new full name.
    ///
    /// Default implementation returns an error. Backends that support
    /// rename (tmux) override this.
    fn rename_session(&self, old_full_name: &str, new_full_name: &str) -> Result<()> {
        let _ = (old_full_name, new_full_name);
        Err(anyhow!(
            "Renaming sessions is not supported by the {} backend",
            self.name()
        ))
    }

    /// Schedule a window to close after a delay
    fn schedule_window_close(&self, full_name: &str, delay: Duration) -> Result<()>;

    fn schedule_window_target_close(&self, target: &WindowTarget, delay: Duration) -> Result<()> {
        self.schedule_window_close(&target.full_name, delay)
    }

    /// Whether the backend supports session mode (`--mode session`), where
    /// each worktree gets its own session.
    fn supports_session_mode(&self) -> bool {
        false
    }

    /// Whether the backend handles client navigation as part of session closure.
    fn session_close_handles_navigation(&self) -> bool {
        false
    }

    /// Schedule a session to close after a delay
    fn schedule_session_close(&self, full_name: &str, delay: Duration) -> Result<()>;

    /// Schedule a session to close after a delay, preferring `destination` for
    /// clients that must be relocated. Backends whose session closure does not
    /// move clients ignore the preference.
    fn schedule_session_close_to(
        &self,
        full_name: &str,
        destination: Option<&str>,
        delay: Duration,
    ) -> Result<()> {
        let _ = destination;
        self.schedule_session_close(full_name, delay)
    }

    /// Run a deferred script in the background (for cleanup operations).
    /// For tmux, this uses `run-shell`. For other backends, may use different mechanisms.
    fn run_deferred_script(&self, script: &str) -> Result<()>;

    /// Generate a shell command string to select/focus a window by full name.
    /// Used in deferred scripts that run asynchronously via `run_deferred_script`.
    fn shell_select_window_cmd(&self, full_name: &str) -> Result<String>;

    /// Generate a shell command string to close/kill a window by full name.
    /// Used in deferred scripts that run asynchronously via `run_deferred_script`.
    fn shell_kill_window_cmd(&self, full_name: &str) -> Result<String>;

    fn shell_kill_window_target_cmd(&self, target: &WindowTarget) -> Result<String> {
        self.shell_kill_window_cmd(&target.full_name)
    }

    /// Generate a shell command string to switch to a session by full name.
    /// Used in deferred scripts that run asynchronously via `run_deferred_script`.
    fn shell_switch_session_cmd(&self, full_name: &str) -> Result<String>;

    /// Generate a shell command string to kill a session by full name.
    /// Used in deferred scripts that run asynchronously via `run_deferred_script`.
    fn shell_kill_session_cmd(&self, full_name: &str) -> Result<String>;

    /// Generate a shell command string to switch to the last/previous session.
    /// Used in deferred scripts before killing the current session so the client
    /// returns to the session the user was on previously.
    fn shell_switch_to_last_session_cmd(&self) -> Result<String> {
        Err(anyhow!(
            "shell_switch_to_last_session_cmd not supported by {} backend",
            self.name()
        ))
    }

    /// Select (focus) a window by prefix and name
    fn select_window(&self, prefix: &str, name: &str) -> Result<()>;

    fn select_window_target(&self, target: &WindowTarget) -> Result<()> {
        let _ = target;
        Err(anyhow!(
            "Selecting parent-qualified windows is not supported by the {} backend",
            self.name()
        ))
    }

    /// Check if a window exists by prefix and name
    fn window_exists(&self, prefix: &str, name: &str) -> Result<bool> {
        let full_name = util::prefixed(prefix, name);
        self.window_exists_by_full_name(&full_name)
    }

    /// Check if a window exists by its full name
    fn window_exists_by_full_name(&self, full_name: &str) -> Result<bool> {
        let names = self.get_all_window_names()?;
        Ok(names.contains(full_name))
    }

    fn window_target_exists(&self, target: &WindowTarget) -> Result<bool> {
        self.window_exists_by_full_name(&target.full_name)
    }

    /// Get the current window name, if running inside the multiplexer
    fn current_window_name(&self) -> Result<Option<String>>;

    /// Get all window names in the current session
    fn get_all_window_names(&self) -> Result<HashSet<String>>;

    fn get_window_names_in_session(&self, session_name: &str) -> Result<HashSet<String>> {
        let _ = session_name;
        self.get_all_window_names()
    }

    fn get_all_windows_with_sessions(&self) -> Result<HashSet<(String, String)>> {
        let session = self.current_session().unwrap_or_default();
        Ok(self
            .get_all_window_names()?
            .into_iter()
            .map(|window| (window, session.clone()))
            .collect())
    }

    /// Get all session names
    fn get_all_session_names(&self) -> Result<HashSet<String>> {
        Ok(HashSet::new())
    }

    /// Filter a list of window names, returning only those that still exist
    fn filter_active_windows(&self, windows: &[String]) -> Result<Vec<String>> {
        let all_current = self.get_all_window_names()?;

        Ok(windows
            .iter()
            .filter(|w| all_current.contains(*w))
            .cloned()
            .collect())
    }

    /// Wait until all specified windows are closed
    fn wait_until_windows_closed(&self, full_window_names: &[String]) -> Result<()> {
        if full_window_names.is_empty() {
            return Ok(());
        }

        let targets: HashSet<String> = full_window_names.iter().cloned().collect();

        if targets.len() == 1 {
            println!("Waiting for window '{}' to close...", full_window_names[0]);
        } else {
            println!("Waiting for {} windows to close...", targets.len());
        }

        loop {
            if !self.is_running()? {
                return Ok(());
            }

            let current_windows = self.get_all_window_names()?;

            let any_exists = targets
                .iter()
                .any(|target| current_windows.contains(target));

            if !any_exists {
                return Ok(());
            }

            thread::sleep(Duration::from_millis(500));
        }
    }

    /// Wait until the specified session is closed
    fn wait_until_session_closed(&self, full_session_name: &str) -> Result<()>;

    // === Pane Management ===

    /// Select (focus) a pane by ID
    fn select_pane(&self, pane_id: &str) -> Result<()>;

    /// Zoom (fullscreen) a pane by ID.
    /// Only supported by tmux. Other backends silently ignore this.
    fn zoom_pane(&self, _pane_id: &str) -> Result<()> {
        Ok(())
    }

    /// Switch to a pane (may also switch windows/tabs as needed).
    ///
    /// `window_hint` provides the window/tab name for backends that need it
    /// (e.g., Zellij can't look up a pane by ID alone). Backends that can
    /// switch by pane ID directly (tmux, WezTerm) ignore this parameter.
    fn switch_to_pane(&self, pane_id: &str, window_hint: Option<&str>) -> Result<()>;

    /// Whether jumping to a pane should exit the dashboard.
    /// Defaults to true. Override to return false to keep the dashboard open after jumping.
    fn should_exit_on_jump(&self) -> bool {
        true
    }

    /// Kill a pane by its ID. If this is the last pane in a window/tab,
    /// the window closes automatically.
    fn kill_pane(&self, pane_id: &str) -> Result<()>;

    /// Respawn a pane with optional command. Returns the (possibly new) pane ID.
    fn respawn_pane(&self, pane_id: &str, cwd: &Path, cmd: Option<&str>) -> Result<String>;

    /// Set a user-facing display name for a pane.
    ///
    /// Backends that do not support stable pane names can ignore this.
    fn set_pane_name(&self, _pane_id: &str, _name: &str) -> Result<()> {
        Ok(())
    }

    /// Capture the content of a pane
    fn capture_pane(&self, pane_id: &str, lines: u16) -> Option<String>;

    /// Capture a pane whose live info the caller already observed, which
    /// spares backends that would otherwise look the pane up first.
    fn capture_pane_at(&self, pane_id: &str, _info: &LivePaneInfo, lines: u16) -> Option<String> {
        self.capture_pane(pane_id, lines)
    }

    /// Whether this backend supports preview capture efficiently.
    /// Defaults to true. Override to return false for backends where preview capture
    /// requires expensive operations (process spawning, temp files).
    fn supports_preview(&self) -> bool {
        true
    }

    // === Text I/O ===

    /// Send a text fragment to a pane without submitting it.
    fn send_text_fragment(&self, pane_id: &str, text: &str) -> Result<()>;

    /// Submit the current pane input (Enter).
    fn send_enter(&self, pane_id: &str) -> Result<()>;

    /// Send keys (command + Enter) to a pane
    fn send_keys(&self, pane_id: &str, command: &str) -> Result<()> {
        self.send_text_fragment(pane_id, command)?;
        self.send_enter(pane_id)
    }

    /// Whether this backend requires focusing a pane before sending input to it.
    /// Defaults to false. Backends like Zellij that can't target unfocused panes
    /// override this to return true.
    fn requires_focus_for_input(&self) -> bool {
        false
    }

    /// Send keys to an agent pane, with agent-specific input handling.
    fn send_keys_to_agent(&self, pane_id: &str, command: &str, agent: Option<&str>) -> Result<()> {
        let profile = agent::resolve_profile(agent);
        if profile.needs_bang_delay() && command.starts_with('!') {
            self.send_text_fragment(pane_id, "!")?;
            thread::sleep(Duration::from_millis(50));
            self.send_text_fragment(pane_id, &command[1..])?;
            self.send_enter(pane_id)
        } else if profile.uses_bracketed_paste_for_input() {
            self.paste_and_submit(pane_id, command)
        } else {
            self.send_keys(pane_id, command)
        }
    }

    /// Deliver a prompt using the target agent's input protocol.
    fn send_prompt_to_agent(&self, pane_id: &str, prompt: &str, agent: Option<&str>) -> Result<()> {
        let profile = agent::resolve_profile(agent);
        if profile.uses_bracketed_paste_for_input() {
            self.paste_and_submit(pane_id, prompt)
        } else if prompt.contains('\n') {
            self.paste_multiline(pane_id, prompt)
        } else {
            self.send_keys_to_agent(pane_id, prompt, agent)
        }
    }

    /// Send a single key to a pane
    fn send_key(&self, pane_id: &str, key: &str) -> Result<()>;

    /// Paste text to a pane.
    fn paste_text(&self, pane_id: &str, content: &str) -> Result<()>;

    /// Paste text and submit it without a timing delay.
    fn paste_and_submit(&self, pane_id: &str, content: &str) -> Result<()> {
        self.paste_text(pane_id, content)?;
        self.send_enter(pane_id)
    }

    /// Paste multiline content to a pane (using bracketed paste)
    fn paste_multiline(&self, pane_id: &str, content: &str) -> Result<()> {
        self.paste_text(pane_id, content)?;
        thread::sleep(Duration::from_millis(100));
        self.send_enter(pane_id)
    }

    /// Clear the pane screen. Default is no-op; backends override if needed.
    fn clear_pane(&self, _pane_id: &str) -> Result<()> {
        Ok(())
    }

    // === Shell ===

    /// Fallback shell when `$SHELL` is unset.
    fn default_shell_fallback(&self) -> &'static str {
        "/bin/bash"
    }

    /// Get the default shell for new panes
    fn get_default_shell(&self) -> Result<String> {
        util::default_shell(self.default_shell_fallback())
    }

    /// Create a handshake mechanism for synchronizing shell startup
    fn create_handshake(&self) -> Result<Box<dyn PaneHandshake>> {
        util::unix_pipe_handshake()
    }

    // === Status ===

    /// Set status icon for a pane.
    ///
    /// If `auto_clear_on_focus` is true, the status will be automatically cleared
    /// when the window receives focus (used for "waiting" and "done" statuses).
    fn set_status(&self, pane_id: &str, icon: &str, auto_clear_on_focus: bool) -> Result<()>;

    /// Clear status from a pane
    fn clear_status(&self, pane_id: &str) -> Result<()>;

    /// Ensure the status format is configured (for backends that need it)
    fn ensure_status_format(&self, pane_id: &str) -> Result<()>;

    // === Pane Setup ===

    /// Split a pane, returning the new pane ID.
    /// Returns: Pane identifier (accurate for tmux/WezTerm, tab name for Zellij)
    fn split_pane(
        &self,
        target_pane_id: &str,
        direction: &SplitDirection,
        cwd: &Path,
        size: Option<u16>,
        percentage: Option<u8>,
        command: Option<&str>,
    ) -> Result<String>;

    /// Setup panes in a window according to configuration.
    ///
    /// Default implementation handles the full orchestration: command resolution,
    /// handshake-based shell synchronization, command injection, and auto-status.
    /// Backends only need to implement `respawn_pane`, `split_pane`, and other
    /// primitive trait methods.
    fn setup_panes(
        &self,
        initial_pane_id: &str,
        panes: &[PaneConfig],
        working_dir: &Path,
        options: PaneSetupOptions<'_>,
        config: &Config,
        task_agent: Option<&str>,
    ) -> Result<PaneSetupResult> {
        if panes.is_empty() {
            return Ok(PaneSetupResult {
                focus_pane_id: initial_pane_id.to_string(),
                zoom_pane_id: None,
            });
        }

        let mut focus_pane_id: Option<String> = None;
        let mut zoom_pane_id: Option<String> = None;
        let mut pane_ids: Vec<String> = vec![initial_pane_id.to_string()];
        let shell = self.get_default_shell()?;
        // One recorded conversation resumes in at most one pane.
        let mut session_resumed = false;

        for (i, pane_config) in panes.iter().enumerate() {
            let is_first = i == 0;

            // Skip non-first panes that have no split direction
            if !is_first && pane_config.split.is_none() {
                continue;
            }

            // Resolve command: handle <agent> placeholders and prompt injection
            let adjusted_command = util::resolve_pane_command_with_config(
                pane_config.command.as_deref(),
                options.run_commands,
                options.prompt_file_path,
                working_dir,
                config,
                task_agent,
                &shell,
            );

            let has_command = adjusted_command.is_some();
            let pane_id = if let Some(mut resolved) = adjusted_command {
                let is_agent_pane = resolved.selected_agent.is_some();

                // Spawn with handshake so we can send the command after shell is ready
                let handshake = self.create_handshake()?;
                let script = handshake.script_content(&shell);

                let spawned_id = if is_first {
                    self.respawn_pane(&pane_ids[0], working_dir, Some(&script))?
                } else {
                    let direction = pane_config.split.as_ref().unwrap();
                    let target_idx = pane_config.target.unwrap_or(pane_ids.len() - 1);
                    let target = pane_ids
                        .get(target_idx)
                        .ok_or_else(|| anyhow!("Invalid target pane index: {}", target_idx))?;
                    self.split_pane(
                        target,
                        direction,
                        working_dir,
                        pane_config.size,
                        pane_config.percentage,
                        Some(&script),
                    )?
                };

                handshake.wait_for_shell(&spawned_id)?;

                // Inject resume/continue arguments for agent panes when requested
                if let Some(selected_agent) = resolved.selected_agent.as_mut() {
                    match &options.resume_mode {
                        crate::multiplexer::types::ResumeMode::Continue => {
                            append_continue_flag(selected_agent);
                        }
                        crate::multiplexer::types::ResumeMode::Session { agent, id } => {
                            let resume_args = (!session_resumed && selected_agent.kind() == agent)
                                .then(|| {
                                    crate::multiplexer::conversation::recorded_session_resume_args(
                                        agent,
                                        id,
                                        working_dir,
                                    )
                                })
                                .flatten();
                            if let Some(resume_args) = resume_args {
                                session_resumed = true;
                                selected_agent.command.args.extend(resume_args);
                            } else {
                                tracing::info!(
                                    agent = selected_agent.kind(),
                                    recorded_agent = agent.as_str(),
                                    session_id = id.as_str(),
                                    "recorded conversation not resumable here, continuing latest"
                                );
                                append_continue_flag(selected_agent);
                            }
                        }
                        crate::multiplexer::types::ResumeMode::ForkSession(session_id) => {
                            let agent_name = selected_agent.kind();
                            if let Some(forker) =
                                crate::multiplexer::conversation::resolve_forker(agent_name)
                            {
                                let resume_args = forker.resume_args(session_id, working_dir);
                                selected_agent.command.args.extend(resume_args);
                            } else {
                                tracing::warn!(
                                    agent = agent_name,
                                    "agent does not support forking, resume flag ignored"
                                );
                            }
                        }
                        crate::multiplexer::types::ResumeMode::None => {}
                    }
                }

                if let Some(selected_agent) = resolved.selected_agent.as_mut() {
                    selected_agent.add_launch_flags();
                }

                // Apply sandbox wrapping if enabled for this pane type
                let final_command = if config.sandbox.is_enabled() {
                    let should_wrap = match config.sandbox.target() {
                        crate::config::SandboxTarget::All => true,
                        crate::config::SandboxTarget::Agent => is_agent_pane,
                    };
                    if should_wrap {
                        crate::sandbox::notice::show_once();

                        // Use worktree_root for mounting, working_dir for cwd
                        let wt_root = options.worktree_root.unwrap_or(working_dir);

                        // Inject skip-permissions flag for agent panes only
                        // (sandbox provides the security boundary, so permission
                        // prompts are unnecessary and break autonomous workflow),
                        // plus any other flags sandboxed launches need.
                        let command_to_wrap =
                            if let Some(selected_agent) = resolved.selected_agent.as_mut() {
                                selected_agent.add_sandbox_flags();
                                resolved.render_command()
                            } else {
                                resolved.command.clone()
                            };

                        // Choose backend based on config
                        let wrap_result = match config.sandbox.backend() {
                            crate::config::SandboxBackend::Container => {
                                crate::sandbox::wrap_for_container(
                                    &command_to_wrap,
                                    options.sandbox_supervisor,
                                    wt_root,
                                    working_dir,
                                )
                            }
                            crate::config::SandboxBackend::Lima => {
                                let vm_name = options.lima_vm_name.ok_or_else(|| {
                                    anyhow!(
                                        "Lima VM name missing despite sandbox wrap request. \
                                         This is a bug in workmux."
                                    )
                                })?;
                                crate::sandbox::wrap_for_lima(
                                    &command_to_wrap,
                                    config,
                                    vm_name,
                                    working_dir,
                                )
                            }
                        };

                        // Fail closed: if sandbox is enabled but wrapping fails, don't fall back to unsandboxed
                        match wrap_result {
                            Ok(wrapped) => wrapped,
                            Err(e) => {
                                return Err(anyhow!(
                                    "Sandbox is enabled but failed to wrap command: {}. \
                                     To disable sandbox, set 'sandbox.enabled: false' in config.",
                                    e
                                ));
                            }
                        }
                    } else {
                        resolved.render_command()
                    }
                } else {
                    resolved.render_command()
                };

                let final_command = match options.path_prefix {
                    Some(dir) => format!("{}; {final_command}", export_path_prefix(dir)),
                    None => final_command,
                };

                // Only a node passes a supervisor. Its command lines name
                // pinned binaries and supervisor arguments; clear the screen
                // and scrollback they were typed into so the pane starts
                // clean. The leading space keeps the line out of shell
                // history where the shell honors that.
                let final_command = if options.sandbox_supervisor.is_some() {
                    format!(" printf '\\033[H\\033[2J\\033[3J'; {final_command}")
                } else {
                    final_command
                };

                let final_command = if is_agent_pane && self.name() == "zellij" {
                    command_with_status_target(
                        &final_command,
                        self.name(),
                        &self.instance_id(),
                        &spawned_id,
                    )
                } else {
                    final_command
                };

                let _ = self.clear_pane(&spawned_id);
                self.send_keys(&spawned_id, &final_command)?;

                // Set working status for agent panes with injected prompts
                if resolved.prompt_injected
                    && resolved
                        .selected_agent
                        .as_ref()
                        .is_some_and(|agent| agent.profile.needs_auto_status())
                {
                    let icon = config.status_icons.working();
                    if config.status_format.unwrap_or(true) {
                        let _ = self.ensure_status_format(&spawned_id);
                    }
                    let _ = self.set_status(&spawned_id, icon, false);
                }

                spawned_id
            } else if is_first {
                // No command for first pane - keep as-is
                pane_ids[0].clone()
            } else {
                // No command - just split
                let direction = pane_config.split.as_ref().unwrap();
                let target_idx = pane_config.target.unwrap_or(pane_ids.len() - 1);
                let target = pane_ids
                    .get(target_idx)
                    .ok_or_else(|| anyhow!("Invalid target pane index: {}", target_idx))?;
                self.split_pane(
                    target,
                    direction,
                    working_dir,
                    pane_config.size,
                    pane_config.percentage,
                    None,
                )?
            };

            if let Some(dir) = options.path_prefix
                && !has_command
            {
                // The keys reach the shell once it starts reading input.
                self.send_keys(
                    &pane_id,
                    &format!(
                        " {}; printf '\\033[H\\033[2J\\033[3J'",
                        export_path_prefix(dir)
                    ),
                )?;
            }

            if is_first {
                pane_ids[0] = pane_id.clone();
            } else {
                pane_ids.push(pane_id.clone());
            }

            if let Some(name) = pane_config.name.as_deref() {
                self.set_pane_name(&pane_id, name)
                    .with_context(|| format!("Failed to set pane name '{}'", name))?;
            }

            if pane_config.zoom || pane_config.focus {
                focus_pane_id = Some(pane_id.clone());
            }

            if pane_config.zoom {
                zoom_pane_id = Some(pane_id);
            }
        }

        Ok(PaneSetupResult {
            focus_pane_id: focus_pane_id.unwrap_or_else(|| pane_ids[0].clone()),
            zoom_pane_id,
        })
    }

    // === Multi-Session/Workspace Support ===

    /// Get the current session/workspace name, if determinable.
    ///
    /// Returns None if not running inside the multiplexer.
    /// For tmux, this is the session name. For WezTerm, this is the workspace name.
    #[allow(dead_code)] // Reserved for future multi-session features
    fn current_session(&self) -> Option<String> {
        None // Default: can't determine
    }

    /// Get the session/workspace displayed by the active client.
    ///
    /// Backends without distinct client context use the current session.
    fn client_session(&self) -> Option<String> {
        self.current_session()
    }

    /// Like [`Self::client_session`], reusing an existing live pane snapshot
    /// when the backend can resolve the session from it.
    fn client_session_from(
        &self,
        _live_panes: &std::collections::HashMap<String, LivePaneInfo>,
    ) -> Option<String> {
        self.client_session()
    }

    /// Get all window names across ALL sessions/workspaces.
    ///
    /// Default implementation returns same as get_all_window_names() (single session).
    /// WezTerm overrides this to return windows from all workspaces.
    #[allow(dead_code)] // Reserved for future multi-session features
    fn get_all_window_names_all_sessions(&self) -> Result<HashSet<String>> {
        self.get_all_window_names()
    }

    // === State Reconciliation ===

    /// Get the backend instance identifier (socket path, mux ID, etc.).
    ///
    /// This is used to create unique state file paths when multiple instances
    /// of the same backend are running (e.g., multiple tmux servers).
    ///
    /// For tmux: socket path or "default" for standard socket
    /// For WezTerm: mux domain ID or workspace name
    fn instance_id(&self) -> String;

    /// Resolve the backend instance identifier without a fallback identity.
    ///
    /// Observation commands use this to avoid treating an unresolved instance
    /// as an empty agent set. Backends with infallible identities may use the
    /// default implementation.
    fn resolve_instance_id(&self) -> Result<String> {
        Ok(self.instance_id())
    }

    /// Get live pane info including PID and current command.
    ///
    /// Returns None only when the backend can establish that the pane does not
    /// exist. Query failures and unparseable responses return an error.
    fn get_live_pane_info(&self, pane_id: &str) -> Result<Option<LivePaneInfo>>;

    /// Observe a pane and its server lifecycle for state persistence.
    ///
    /// Backends without reliable lifecycle identity use best-effort boot data.
    /// Backends that require it can override this to collect both in one query
    /// and reject incomplete observations.
    fn get_live_pane_snapshot(&self, pane_id: &str) -> Result<Option<LivePaneSnapshot>> {
        let Some(pane) = self.get_live_pane_info(pane_id)? else {
            return Ok(None);
        };
        Ok(Some(LivePaneSnapshot {
            pane,
            boot_id: self.server_boot_id().unwrap_or(None),
        }))
    }

    /// Get live pane info for all panes at once (batched query).
    ///
    /// Returns a HashMap from pane_id to LivePaneInfo. This is more efficient
    /// than calling get_live_pane_info repeatedly when validating many panes.
    fn get_all_live_pane_info(&self) -> Result<std::collections::HashMap<String, LivePaneInfo>>;

    /// Get a live pane snapshot without dropping malformed backend output.
    fn get_all_live_pane_info_strict(
        &self,
    ) -> Result<std::collections::HashMap<String, LivePaneInfo>> {
        self.get_all_live_pane_info()
    }

    /// Get live pane info for all panes together with the server's boot ID.
    ///
    /// Backends that receive both from a single query can override this to
    /// avoid a second round-trip.
    fn get_all_live_pane_info_with_boot_id(
        &self,
        strict_server_identity: bool,
    ) -> Result<(
        std::collections::HashMap<String, LivePaneInfo>,
        Option<String>,
    )> {
        let live_panes = if strict_server_identity {
            self.get_all_live_pane_info_strict()?
        } else {
            self.get_all_live_pane_info()?
        };
        let boot_id = if strict_server_identity {
            self.server_boot_id()?
        } else {
            self.server_boot_id().unwrap_or(None)
        };
        Ok((live_panes, boot_id))
    }

    /// Get the server's boot identifier for crash detection.
    ///
    /// Returns a stable identifier that changes when the multiplexer server restarts.
    /// Used to distinguish intentional pane closes from server crashes: if a pane's
    /// stored boot_id differs from the current one, the server restarted.
    ///
    /// Default returns None (no crash detection for this backend).
    fn server_boot_id(&self) -> Result<Option<String>> {
        Ok(None)
    }

    /// Validate if an agent is still alive and should be kept in the dashboard.
    ///
    /// Called when a pane is not found in the batched `get_all_live_pane_info()` result.
    /// Backends can implement custom validation logic (e.g., Zellij checks pane existence
    /// and command matching). Default implementation queries the pane individually.
    fn validate_agent_alive(&self, state: &crate::state::AgentState) -> Result<bool> {
        let live_pane = self.get_live_pane_info(&state.pane_key.pane_id)?;

        match live_pane {
            None => Ok(false), // Pane no longer exists
            Some(ref live) if live.pid.is_some_and(|pid| pid != state.pane_pid) => Ok(false), // PID mismatch
            Some(ref live)
                if live
                    .current_command
                    .as_ref()
                    .is_some_and(|cmd| *cmd != state.command) =>
            {
                Ok(false) // Command changed
            }
            Some(_) => Ok(true), // Valid
        }
    }
}

/// Detect which backend to use based on environment.
///
/// Checks `$WORKMUX_BACKEND` first for an explicit override, then auto-detects
/// from multiplexer environment variables. Session-specific variables (set only
/// when inside the multiplexer) are checked before ambient variables (inherited
/// from the parent terminal):
///
/// 1. `$WORKMUX_BACKEND` set → use that backend
/// 2. `$TMUX` set → tmux
/// 3. `$WEZTERM_PANE` set → WezTerm
/// 4. `$ZELLIJ`, `$ZELLIJ_PANE_ID`, or `$ZELLIJ_SESSION_NAME` set → Zellij
/// 5. `$KITTY_WINDOW_ID` set → Kitty
/// 6. `$REX_BLOCK` set (and not empty) → Rex
/// 7. None → defaults to tmux (for backward compatibility)
///
/// This ordering ensures that running tmux inside kitty (or wezterm) correctly
/// selects the innermost multiplexer.
pub fn detect_backend() -> BackendType {
    if let Ok(val) = std::env::var("WORKMUX_BACKEND") {
        match val.parse() {
            Ok(bt) => return bt,
            Err(_) => {
                eprintln!(
                    "workmux: invalid WORKMUX_BACKEND={val:?}, expected {}",
                    BackendType::expected_names()
                );
            }
        }
    }

    detect_backend_from_environment()
}

/// Detect the backend while rejecting an invalid explicit override.
pub fn detect_backend_strict() -> Result<BackendType> {
    if let Ok(value) = std::env::var("WORKMUX_BACKEND")
        && !value.trim().is_empty()
    {
        return value.parse().map_err(|_| {
            anyhow!(
                "invalid WORKMUX_BACKEND={value:?}, expected {}",
                BackendType::expected_names()
            )
        });
    }

    Ok(detect_backend_from_environment())
}

/// Which multiplexers the environment says we are running inside.
#[derive(Debug, Default, Clone, Copy)]
struct BackendSignals {
    tmux: bool,
    wezterm: bool,
    zellij: bool,
    kitty: bool,
    rex: bool,
}

fn detect_backend_from_environment() -> BackendType {
    resolve_backend(BackendSignals {
        tmux: std::env::var("TMUX").is_ok(),
        wezterm: std::env::var("WEZTERM_PANE").is_ok(),
        zellij: std::env::var("ZELLIJ").is_ok()
            || std::env::var("ZELLIJ_PANE_ID").is_ok()
            || std::env::var("ZELLIJ_SESSION_NAME").is_ok(),
        kitty: std::env::var("KITTY_WINDOW_ID").is_ok(),
        rex: rex::in_rex_terminal(),
    })
}

/// Pure auto-detection logic, separated for testability.
fn resolve_backend(signals: BackendSignals) -> BackendType {
    if signals.tmux {
        return BackendType::Tmux;
    }

    if signals.wezterm {
        return BackendType::WezTerm;
    }

    if signals.zellij {
        return BackendType::Zellij;
    }

    if signals.kitty {
        return BackendType::Kitty;
    }

    // Last, because every terminal started from a Rex pane inherits
    // REX_BLOCK: any other multiplexer seen here is nested inside Rex
    if signals.rex {
        return BackendType::Rex;
    }

    BackendType::Tmux
}

/// Create a backend instance based on the backend type.
pub fn create_backend(backend_type: BackendType) -> Arc<dyn Multiplexer> {
    match backend_type {
        BackendType::Tmux => Arc::new(TmuxBackend::new()),
        BackendType::WezTerm => Arc::new(wezterm::WezTermBackend::new()),
        BackendType::Kitty => Arc::new(kitty::KittyBackend::new()),
        BackendType::Zellij => Arc::new(zellij::ZellijBackend::new()),
        BackendType::Rex => Arc::new(rex::RexBackend::new()),
    }
}

pub fn create_backend_for_instance(
    backend_type: BackendType,
    instance: &str,
) -> Arc<dyn Multiplexer> {
    match backend_type {
        BackendType::Tmux => Arc::new(TmuxBackend::for_socket(instance)),
        BackendType::Zellij => Arc::new(zellij::ZellijBackend::for_session(instance)),
        _ => create_backend(backend_type),
    }
}

/// Append the agent's flag for resuming its latest conversation.
fn append_continue_flag(selected_agent: &mut agent::SelectedAgent) {
    let profile = selected_agent.profile;
    if let Some(flag) = profile.continue_flag() {
        selected_agent.command.append_args_fragment(flag);
    } else {
        tracing::warn!(
            agent = profile.name(),
            "agent does not support --continue, flag ignored"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ownership_record(
        window_id: &str,
        window_name: &str,
        session_name: &str,
        token: Option<&str>,
        pane_path: &Path,
    ) -> WindowOwnershipRecord {
        WindowOwnershipRecord {
            window_id: window_id.to_string(),
            window_name: window_name.to_string(),
            session_name: session_name.to_string(),
            token: token.map(str::to_string),
            pane_path: pane_path.to_path_buf(),
        }
    }

    #[test]
    fn adoption_requires_an_untagged_name_and_worktree_path_match() {
        let temp = tempfile::tempdir().unwrap();
        let worktree = temp.path().join("worktree");
        let subdir = worktree.join("src");
        let other = temp.path().join("other");
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let records = vec![
            ownership_record("@1", "wm-work", "main", None, &subdir),
            ownership_record("@2", "wm-work-2", "main", None, &worktree),
            ownership_record("@3", "wm-work", "other", None, &worktree),
            ownership_record("@4", "wm-work", "main", None, &other),
            ownership_record("@5", "wm-work-3", "main", Some("another"), &worktree),
        ];

        let targets = adoption_targets(records, "wm-work", Some("main"), &worktree);

        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].target.window_id.as_deref(), Some("@1"));
        assert!(targets[0].is_primary);
        assert_eq!(targets[1].target.window_id.as_deref(), Some("@2"));
        assert!(!targets[1].is_primary);
    }

    #[test]
    fn adoption_rejects_indistinguishable_windows() {
        let temp = tempfile::tempdir().unwrap();
        let worktree = temp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let records = vec![
            ownership_record("@1", "wm-work", "one", None, &worktree),
            ownership_record("@2", "wm-work", "two", None, &worktree),
        ];

        assert!(adoption_targets(records, "wm-work", None, &worktree).is_empty());
    }

    #[test]
    fn status_target_command_quotes_identity_values() {
        assert_eq!(
            command_with_status_target(
                "claude --continue",
                "zellij",
                "session with spaces",
                "terminal_7",
            ),
            "env WORKMUX_STATUS_BACKEND=zellij WORKMUX_STATUS_INSTANCE='session with spaces' \
             WORKMUX_STATUS_PANE_ID=terminal_7 claude --continue"
        );
    }

    #[test]
    fn no_env_defaults_to_tmux() {
        assert_eq!(
            resolve_backend(BackendSignals::default()),
            BackendType::Tmux
        );
    }

    #[test]
    fn tmux_only() {
        assert_eq!(
            resolve_backend(BackendSignals {
                tmux: true,
                ..Default::default()
            }),
            BackendType::Tmux
        );
    }

    #[test]
    fn wezterm_only() {
        assert_eq!(
            resolve_backend(BackendSignals {
                wezterm: true,
                ..Default::default()
            }),
            BackendType::WezTerm
        );
    }

    #[test]
    fn zellij_only() {
        assert_eq!(
            resolve_backend(BackendSignals {
                zellij: true,
                ..Default::default()
            }),
            BackendType::Zellij
        );
    }

    #[test]
    fn kitty_only() {
        assert_eq!(
            resolve_backend(BackendSignals {
                kitty: true,
                ..Default::default()
            }),
            BackendType::Kitty
        );
    }

    #[test]
    fn tmux_inside_kitty() {
        assert_eq!(
            resolve_backend(BackendSignals {
                tmux: true,
                kitty: true,
                ..Default::default()
            }),
            BackendType::Tmux
        );
    }

    #[test]
    fn tmux_inside_wezterm() {
        assert_eq!(
            resolve_backend(BackendSignals {
                tmux: true,
                wezterm: true,
                ..Default::default()
            }),
            BackendType::Tmux
        );
    }

    #[test]
    fn tmux_inside_zellij() {
        assert_eq!(
            resolve_backend(BackendSignals {
                tmux: true,
                zellij: true,
                ..Default::default()
            }),
            BackendType::Tmux
        );
    }

    #[test]
    fn wezterm_inside_kitty() {
        assert_eq!(
            resolve_backend(BackendSignals {
                wezterm: true,
                kitty: true,
                ..Default::default()
            }),
            BackendType::WezTerm
        );
    }

    #[test]
    fn zellij_inside_kitty() {
        assert_eq!(
            resolve_backend(BackendSignals {
                zellij: true,
                kitty: true,
                ..Default::default()
            }),
            BackendType::Zellij
        );
    }

    #[test]
    fn all_env_vars_set() {
        assert_eq!(
            resolve_backend(BackendSignals {
                tmux: true,
                wezterm: true,
                zellij: true,
                kitty: true,
                ..Default::default()
            }),
            BackendType::Tmux
        );
    }

    #[test]
    fn wezterm_inside_rex() {
        assert_eq!(
            resolve_backend(BackendSignals {
                wezterm: true,
                rex: true,
                ..Default::default()
            }),
            BackendType::WezTerm
        );
    }

    #[test]
    fn kitty_inside_rex() {
        assert_eq!(
            resolve_backend(BackendSignals {
                kitty: true,
                rex: true,
                ..Default::default()
            }),
            BackendType::Kitty
        );
    }

    #[test]
    fn rex_only() {
        assert_eq!(
            resolve_backend(BackendSignals {
                rex: true,
                ..Default::default()
            }),
            BackendType::Rex
        );
    }

    #[test]
    fn tmux_inside_rex() {
        assert_eq!(
            resolve_backend(BackendSignals {
                tmux: true,
                rex: true,
                ..Default::default()
            }),
            BackendType::Tmux
        );
    }

    #[test]
    fn zellij_inside_rex() {
        assert_eq!(
            resolve_backend(BackendSignals {
                zellij: true,
                rex: true,
                ..Default::default()
            }),
            BackendType::Zellij
        );
    }
}
