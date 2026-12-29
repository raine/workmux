use anyhow::Result;
use clap::ValueEnum;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{IsTerminal, Read, Seek, SeekFrom};
use std::path::Path;
use tracing::{debug, warn};

use crate::agent_owner::{AgentOwner, Caller};
use crate::config::Config;
use crate::multiplexer::{
    AgentStatus, BackendType, LivePaneInfo, Multiplexer, STATUS_TARGET_BACKEND_ENV,
    STATUS_TARGET_INSTANCE_ENV, STATUS_TARGET_PANE_ENV, create_backend,
    create_backend_for_instance, detect_backend,
};
use crate::state::{AgentState, PromptUpdate, RemoteUpdate, StateStore};

#[derive(ValueEnum, Debug, Clone)]
pub enum SetWindowStatusCommand {
    /// Set status to "working" (agent is processing)
    Working,
    /// Set status to "waiting" (agent needs user input) - auto-clears on window focus
    Waiting,
    /// Set status to "done" (agent finished) - auto-clears on window focus
    Done,
    /// Clear the status
    Clear,
}

#[derive(Debug, PartialEq, Eq)]
struct StatusTarget {
    backend: BackendType,
    instance: String,
    pane_id: String,
}

impl StatusTarget {
    fn from_env() -> Result<Option<Self>> {
        Self::from_values(
            std::env::var(STATUS_TARGET_BACKEND_ENV).ok(),
            std::env::var(STATUS_TARGET_INSTANCE_ENV).ok(),
            std::env::var(STATUS_TARGET_PANE_ENV).ok(),
        )
    }

    fn from_values(
        backend: Option<String>,
        instance: Option<String>,
        pane_id: Option<String>,
    ) -> Result<Option<Self>> {
        if backend.is_none() && instance.is_none() && pane_id.is_none() {
            return Ok(None);
        }

        let backend = backend
            .ok_or_else(|| anyhow::anyhow!("{} is missing", STATUS_TARGET_BACKEND_ENV))?
            .parse::<BackendType>()
            .map_err(anyhow::Error::msg)?;
        if !matches!(backend, BackendType::Tmux | BackendType::Zellij) {
            return Err(anyhow::anyhow!(
                "status targets do not support the {} backend",
                backend
            ));
        }
        let instance = instance
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("{} is missing", STATUS_TARGET_INSTANCE_ENV))?;
        let pane_id = pane_id
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("{} is missing", STATUS_TARGET_PANE_ENV))?;

        Ok(Some(Self {
            backend,
            instance,
            pane_id,
        }))
    }
}

pub fn run(cmd: SetWindowStatusCommand) -> Result<()> {
    if status_tracking_disabled() {
        return Ok(());
    }

    // Inside a sandbox guest, route through RPC to the host supervisor
    if crate::sandbox::guest::is_sandbox_guest() {
        return run_via_rpc(cmd);
    }

    let config = Config::load(None)?;
    let hook = read_hook_input();
    let caller = Caller::detect();
    run_for_status_target(hook.as_ref(), |mux, pane_id| {
        let Some(owner) = claim_pane(mux, pane_id, hook.as_ref(), &caller) else {
            return Ok(());
        };
        apply_status_update(
            &cmd,
            &config,
            mux,
            pane_id,
            hook.as_ref().and_then(HookInput::session_id),
            hook.as_ref().and_then(HookInput::prompt),
            owner,
        )
    })
}

pub fn register_agent() -> Result<()> {
    if status_tracking_disabled() {
        return Ok(());
    }

    if crate::sandbox::guest::is_sandbox_guest() {
        return register_via_rpc();
    }

    let hook = read_hook_input();
    let caller = Caller::detect();
    // Registration starts a fresh record, so a missing prompt clears it.
    // Config is read only for a prompt, so a broken config never blocks
    // registration.
    let prompt = match hook.as_ref().and_then(HookInput::initial_prompt) {
        Some(raw) => Config::load(None).map_or(PromptUpdate::Clear, |config| {
            prompt_update(&config, AgentStatus::Working, Some(raw))
        }),
        None => PromptUpdate::Clear,
    };
    run_for_status_target(hook.as_ref(), |mux, pane_id| {
        let Some(owner) = claim_pane(mux, pane_id, hook.as_ref(), &caller) else {
            return Ok(());
        };
        let _ = mux.clear_status(pane_id);
        crate::state::persist_agent_registration(
            mux,
            pane_id,
            hook.as_ref()
                .and_then(HookInput::session_id)
                .map(str::to_string),
            prompt,
            owner,
        );
        crate::command::sidebar::request_refresh_for(mux);
        Ok(())
    })
}

/// Apply the ownership rule for `caller` on `pane_id`. Returns the owner to
/// record, or `None` when the command must be ignored.
fn claim_pane(
    mux: &dyn Multiplexer,
    pane_id: &str,
    hook: Option<&HookInput>,
    caller: &Caller,
) -> Option<Option<AgentOwner>> {
    let decide = |stored: Option<&AgentState>| {
        decide_owner(
            stored.and_then(|state| state.owner.as_ref()),
            stored.and_then(|state| state.agent_session_id.as_deref()),
            caller,
            hook,
            claude_background_hook(),
            AgentOwner::is_alive,
        )
    };
    let stored = crate::state::stored_agent(mux, pane_id);
    let mut decision = decide(stored.as_ref());
    // A record left in a recycled pane says nothing about its new agent.
    // Checked only on refusal, which keeps accepted hooks to one pane query.
    if decision.is_none()
        && let Some(stored) = &stored
        && !crate::state::is_current_record(mux, stored)
    {
        decision = decide(None);
    }
    if decision.is_none() {
        debug!(%pane_id, ?caller, "ignoring status hook from a process that does not own the pane");
    }
    decision
}

/// Ownership rule. A pane without a live owner can be claimed by any agent.
/// While the owner runs, it keeps the pane: only the owner itself, the same
/// agent session in another process, or a Claude background worker
/// continuing the owner's session (which takes over) may update it. Commands
/// typed at a terminal are always accepted.
///
/// Returns the owner to record, or `None` to ignore the command.
fn decide_owner(
    owner: Option<&AgentOwner>,
    owner_session_id: Option<&str>,
    caller: &Caller,
    hook: Option<&HookInput>,
    background_hook: bool,
    is_alive: impl Fn(&AgentOwner) -> bool,
) -> Option<Option<AgentOwner>> {
    let live_owner = owner.filter(|owner| is_alive(owner));
    let invoker = match caller {
        Caller::Terminal => return Some(live_owner.cloned()),
        Caller::Unknown => return live_owner.is_none().then_some(None),
        Caller::Agent(invoker) => invoker,
    };
    let Some(owner) = live_owner else {
        return Some(Some(invoker.clone()));
    };
    if owner == invoker {
        return Some(Some(owner.clone()));
    }
    let (Some(session_id), Some(owner_session_id)) =
        (hook.and_then(HookInput::session_id), owner_session_id)
    else {
        return None;
    };
    if session_id == owner_session_id {
        return Some(Some(owner.clone()));
    }
    let continues_owner_session = background_hook
        && hook
            .and_then(HookInput::transcript_path)
            .is_some_and(|transcript| {
                transcript_records_continuation(transcript, owner_session_id, session_id)
            });
    continues_owner_session.then(|| Some(invoker.clone()))
}

fn status_tracking_disabled() -> bool {
    std::env::var_os("WORKMUX_DISABLE_SET_WINDOW_STATUS").is_some()
}

fn run_for_status_target(
    hook: Option<&HookInput>,
    update: impl FnOnce(&dyn Multiplexer, &str) -> Result<()>,
) -> Result<()> {
    match StatusTarget::from_env() {
        Ok(Some(target)) => {
            let mux = create_backend_for_instance(target.backend, &target.instance);
            match mux.get_live_pane_info(&target.pane_id) {
                Ok(Some(_)) => return update(&*mux, &target.pane_id),
                Ok(None) => {
                    warn!(
                        backend = %target.backend,
                        instance = %target.instance,
                        pane_id = %target.pane_id,
                        "status target pane is unavailable"
                    );
                }
                Err(error) => {
                    warn!(
                        backend = %target.backend,
                        instance = %target.instance,
                        pane_id = %target.pane_id,
                        error = %error,
                        "failed to validate status target pane"
                    );
                }
            }
            return Ok(());
        }
        Ok(None) => {}
        Err(error) => {
            warn!(error = %error, "invalid status target environment");
            return Ok(());
        }
    }

    // A status update requires identity tied to a live pane. Hooks can lose
    // multiplexer variables, so tmux also checks the agent session, process
    // ancestry and, for Claude background jobs, transcript continuations.
    for backend in status_backend_candidates() {
        let mux = create_backend(backend);
        if let Some(pane_id) = resolve_status_pane_id(&*mux, hook) {
            return update(&*mux, &pane_id);
        }
    }

    Ok(())
}

fn apply_status_update(
    cmd: &SetWindowStatusCommand,
    config: &Config,
    mux: &dyn Multiplexer,
    pane_id: &str,
    agent_session_id: Option<&str>,
    prompt: Option<&str>,
    owner: Option<AgentOwner>,
) -> Result<()> {
    let change = match cmd {
        SetWindowStatusCommand::Working => Some(AgentStatus::Working),
        SetWindowStatusCommand::Waiting => Some(AgentStatus::Waiting),
        SetWindowStatusCommand::Done => Some(AgentStatus::Done),
        SetWindowStatusCommand::Clear => None,
    };
    apply_status(
        config,
        mux,
        pane_id,
        change,
        agent_session_id,
        prompt,
        None,
        owner,
    )
}

/// Show `status` on `pane_id` (`None` clears it): the multiplexer's status
/// icon, the state store and the sidebar. Status hooks and panes relaying a
/// remote agent (`remote`) both come through here.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_status(
    config: &Config,
    mux: &dyn Multiplexer,
    pane_id: &str,
    status: Option<AgentStatus>,
    agent_session_id: Option<&str>,
    prompt: Option<&str>,
    remote: Option<RemoteUpdate>,
    owner: Option<AgentOwner>,
) -> Result<()> {
    match status {
        None => {
            mux.clear_status(pane_id)?;
            crate::state::clear_agent_status(mux, pane_id, !config.prompt_capture_enabled());
        }
        Some(status) => {
            let (icon, auto_clear) = match status {
                AgentStatus::Working => (config.status_icons.working(), false),
                AgentStatus::Waiting => (config.status_icons.waiting(), true),
                AgentStatus::Done => (config.status_icons.done(), true),
            };

            // Ensure the status format is applied so the icon actually shows up
            if config.status_format.unwrap_or(true) {
                let _ = mux.ensure_status_format(pane_id);
            }

            // Update backend UI (status bar icon)
            mux.set_status(pane_id, icon, auto_clear)?;

            // Persist to state store so the dashboard sees this agent
            let prompt = prompt_update(config, status, prompt);
            match remote {
                Some(update) => {
                    crate::state::persist_remote_update(mux, pane_id, Some(status), update, prompt)
                }
                // A relayed remote status is an observation of the node,
                // not a fresh transition, so it never notifies.
                None => {
                    if let Some(transition) = crate::state::persist_agent_update(
                        mux,
                        pane_id,
                        Some(status),
                        None,
                        agent_session_id.map(str::to_string),
                        prompt,
                        owner,
                    ) {
                        crate::notifications::schedule_status(&config.notifications, &transition);
                    }
                }
            }
        }
    }

    crate::command::sidebar::request_refresh_for(mux);
    Ok(())
}

#[derive(Debug, Default)]
struct StatusBackendSignals {
    workmux_backend: bool,
    tmux: bool,
    wezterm: bool,
    zellij: bool,
    kitty: bool,
    rex: bool,
}

impl StatusBackendSignals {
    fn from_env() -> Self {
        Self {
            workmux_backend: std::env::var_os("WORKMUX_BACKEND").is_some(),
            tmux: std::env::var_os("TMUX").is_some() || std::env::var_os("TMUX_PANE").is_some(),
            wezterm: std::env::var_os("WEZTERM_PANE").is_some(),
            zellij: std::env::var_os("ZELLIJ").is_some()
                || std::env::var_os("ZELLIJ_PANE_ID").is_some()
                || std::env::var_os("ZELLIJ_SESSION_NAME").is_some(),
            kitty: std::env::var_os("KITTY_WINDOW_ID").is_some(),
            rex: crate::multiplexer::rex::in_rex_terminal(),
        }
    }

    fn has_any_signal(&self) -> bool {
        self.workmux_backend || self.tmux || self.wezterm || self.zellij || self.kitty || self.rex
    }
}

fn status_backend_candidates() -> Vec<BackendType> {
    let signals = StatusBackendSignals::from_env();
    status_backend_candidates_for(detect_backend(), &signals)
}

fn status_backend_candidates_for(
    detected: BackendType,
    signals: &StatusBackendSignals,
) -> Vec<BackendType> {
    let mut backends = vec![detected];

    if !signals.has_any_signal() && detected != BackendType::Zellij {
        backends.push(BackendType::Zellij);
    }

    backends
}

#[derive(Deserialize)]
struct HookInput {
    session_id: Option<String>,
    transcript_path: Option<String>,
    // Prompt fields are optional extras: a malformed value must not fail the
    // parse that pane resolution depends on.
    #[serde(default, deserialize_with = "lenient_string")]
    prompt: Option<String>,
    /// Set by Codex for subagent turns.
    #[serde(default, deserialize_with = "lenient_string")]
    agent_id: Option<String>,
    /// Set by Grok inside subagent sessions.
    #[serde(default, rename = "subagentType", deserialize_with = "lenient_string")]
    subagent_type: Option<String>,
    /// Sent by Copilot's `sessionStart`, which can fire after the prompt's
    /// `userPromptSubmitted` event. Copilot uses the snake_case name for
    /// hooks in Claude Code's format.
    #[serde(
        default,
        rename = "initialPrompt",
        alias = "initial_prompt",
        deserialize_with = "lenient_string"
    )]
    initial_prompt: Option<String>,
}

fn lenient_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::String(value) => Some(value),
        _ => None,
    })
}

impl HookInput {
    fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref().filter(|value| !value.is_empty())
    }

    /// Prompt text submitted by the user to the top-level agent. Delegated
    /// subagent turns carry the delegating agent's instructions instead.
    fn prompt(&self) -> Option<&str> {
        self.top_level(&self.prompt)
    }

    /// Prompt that started the session, reported at registration.
    fn initial_prompt(&self) -> Option<&str> {
        self.top_level(&self.initial_prompt)
    }

    fn top_level<'a>(&self, value: &'a Option<String>) -> Option<&'a str> {
        let delegated = [&self.agent_id, &self.subagent_type]
            .iter()
            .any(|value| value.as_deref().is_some_and(|value| !value.is_empty()));
        if delegated {
            return None;
        }
        value.as_deref()
    }

    fn transcript_path(&self) -> Option<&Path> {
        self.transcript_path
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(Path::new)
    }
}

/// Longest stored prompt, in characters, including the trailing ellipsis.
const MAX_PROMPT_CHARS: usize = 500;

/// Reduce prompt text to a single display line, or `None` when nothing
/// readable remains or the text is an agent-injected turn.
pub(crate) fn normalize_prompt(raw: &str) -> Option<String> {
    let mut text = String::new();
    for word in raw.split_whitespace() {
        let word: String = word.chars().filter(|c| !c.is_control()).collect();
        if word.is_empty() {
            continue;
        }
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(&word);
    }
    if text.is_empty() || is_injected_turn(&text) {
        return None;
    }
    if text.chars().count() > MAX_PROMPT_CHARS {
        text = text.chars().take(MAX_PROMPT_CHARS - 1).collect::<String>();
        text.truncate(text.trim_end().len());
        text.push('…');
    }
    Some(text)
}

/// Agents deliver their own turns (reminders, background task results,
/// teammate messages) through the prompt hook wrapped in XML-style elements,
/// such as `<task-notification>...</task-notification>`.
fn is_injected_turn(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('<') else {
        return false;
    };
    let name_len = rest
        .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
        .unwrap_or(rest.len());
    let name = &rest[..name_len];
    !name.is_empty()
        && rest[name_len..].starts_with(['>', ' '])
        && text.ends_with(&format!("</{name}>"))
}

/// Decide how a status write changes the stored prompt. Capture follows the
/// display configuration, so a disabled configuration clears retained text.
pub(crate) fn prompt_update(
    config: &Config,
    status: AgentStatus,
    raw_prompt: Option<&str>,
) -> PromptUpdate {
    if !config.prompt_capture_enabled() {
        return PromptUpdate::Clear;
    }
    match (status, raw_prompt.and_then(normalize_prompt)) {
        (AgentStatus::Working, Some(prompt)) => PromptUpdate::Set(prompt),
        _ => PromptUpdate::Keep,
    }
}

fn read_hook_input() -> Option<HookInput> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return None;
    }

    let mut input = String::new();
    stdin.lock().read_to_string(&mut input).ok()?;
    parse_hook_input(&input)
}

fn parse_hook_input(input: &str) -> Option<HookInput> {
    serde_json::from_str(input).ok()
}

fn resolve_status_pane_id(mux: &dyn Multiplexer, hook: Option<&HookInput>) -> Option<String> {
    if let Some(pane_id) = mux.current_pane_id().filter(|pane_id| !pane_id.is_empty()) {
        return Some(pane_id);
    }

    if mux.name() != "tmux" {
        return None;
    }

    let live_panes = mux.get_all_live_pane_info().ok()?;
    let agents = StateStore::new().ok()?.list_all_agents().ok()?;
    let server_boot_id = mux.server_boot_id().ok().flatten();
    let instance = mux.instance_id();

    if let Some(agent_session_id) = hook.and_then(HookInput::session_id)
        && let Some(pane_id) = select_pane_for_agent_session(
            &agents,
            &live_panes,
            mux.name(),
            &instance,
            agent_session_id,
            server_boot_id.as_deref(),
        )
    {
        return Some(pane_id);
    }

    let parents = process_parent_snapshot().ok()?;
    let pane_id = select_pane_for_process_ancestry(&live_panes, &parents, std::process::id());
    if !claude_background_hook() {
        return pane_id;
    }

    // Claude's daemon may outlive the pane that started it. Without an
    // ancestor pane, require a unique live match for the continuation.
    select_pane_for_background_hook(
        &agents,
        &live_panes,
        mux.name(),
        &instance,
        pane_id.as_deref(),
        hook?,
        server_boot_id.as_deref(),
    )
}

fn claude_background_hook() -> bool {
    std::env::var_os("CLAUDE_JOB_DIR").is_some_and(|value| !value.is_empty())
}

fn select_pane_for_background_hook(
    agents: &[AgentState],
    live_panes: &HashMap<String, LivePaneInfo>,
    backend: &str,
    instance: &str,
    ancestry_pane: Option<&str>,
    hook: &HookInput,
    server_boot_id: Option<&str>,
) -> Option<String> {
    let new_session_id = hook.session_id()?;
    let transcript_path = hook.transcript_path()?;
    select_live_agent_pane(
        agents,
        live_panes,
        backend,
        instance,
        server_boot_id,
        |pane_id, session_id| match ancestry_pane {
            Some(id) if id != pane_id => false,
            // A unique exact match already returned. Count duplicate bindings
            // too, so a continuation cannot claim a third pane by itself.
            None if session_id == new_session_id => true,
            _ => transcript_records_continuation(transcript_path, session_id, new_session_id),
        },
    )
}

fn transcript_records_continuation(
    current_transcript: &Path,
    previous_session_id: &str,
    new_session_id: &str,
) -> bool {
    const MAX_TAIL_BYTES: u64 = 64 * 1024;

    if previous_session_id == new_session_id
        || !valid_session_id(previous_session_id)
        || !valid_session_id(new_session_id)
        || current_transcript.file_name() != Some(OsStr::new(&format!("{new_session_id}.jsonl")))
    {
        return false;
    }

    let Some(parent) = current_transcript.parent() else {
        return false;
    };
    let previous_transcript = parent.join(format!("{previous_session_id}.jsonl"));
    let Ok(mut file) = File::open(previous_transcript) else {
        return false;
    };
    let Ok(length) = file.metadata().map(|metadata| metadata.len()) else {
        return false;
    };
    let start = length.saturating_sub(MAX_TAIL_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut tail = Vec::new();
    if file.read_to_end(&mut tail).is_err() {
        return false;
    }
    let tail = String::from_utf8_lossy(&tail);

    tail.lines().any(|line| {
        let Ok(record) = serde_json::from_str::<serde_json::Value>(line) else {
            return false;
        };
        record.get("type").and_then(|value| value.as_str()) == Some("continued-in")
            && record.get("sessionId").and_then(|value| value.as_str()) == Some(previous_session_id)
            && record
                .get("continuedInSessionId")
                .and_then(|value| value.as_str())
                == Some(new_session_id)
    })
}

fn valid_session_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn process_parent_snapshot() -> Result<HashMap<u32, u32>> {
    let output = crate::cmd::Cmd::new("ps")
        .args(&["-axo", "pid=,ppid="])
        .run_and_capture_stdout()?;
    Ok(parse_process_parents(&output))
}

fn parse_process_parents(output: &str) -> HashMap<u32, u32> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let parent = fields.next()?.parse().ok()?;
            Some((pid, parent))
        })
        .collect()
}

fn select_pane_for_process_ancestry(
    live_panes: &HashMap<String, LivePaneInfo>,
    parents: &HashMap<u32, u32>,
    start_pid: u32,
) -> Option<String> {
    let panes_by_pid = live_panes.iter().fold(
        HashMap::<u32, Vec<&String>>::new(),
        |mut panes_by_pid, (pane_id, pane)| {
            if let Some(pid) = pane.pid {
                panes_by_pid.entry(pid).or_default().push(pane_id);
            }
            panes_by_pid
        },
    );

    let mut seen = HashSet::new();
    let mut pid = start_pid;
    for _ in 0..64 {
        if pid <= 1 || !seen.insert(pid) {
            break;
        }
        if let Some(panes) = panes_by_pid.get(&pid) {
            return (panes.len() == 1).then(|| panes[0].to_string());
        }
        pid = *parents.get(&pid)?;
    }
    None
}

fn select_pane_for_agent_session(
    agents: &[AgentState],
    live_panes: &HashMap<String, LivePaneInfo>,
    backend: &str,
    instance: &str,
    agent_session_id: &str,
    server_boot_id: Option<&str>,
) -> Option<String> {
    select_live_agent_pane(
        agents,
        live_panes,
        backend,
        instance,
        server_boot_id,
        |_, session_id| session_id == agent_session_id,
    )
}

fn select_live_agent_pane(
    agents: &[AgentState],
    live_panes: &HashMap<String, LivePaneInfo>,
    backend: &str,
    instance: &str,
    server_boot_id: Option<&str>,
    matches: impl Fn(&str, &str) -> bool,
) -> Option<String> {
    let boot_id = server_boot_id?;
    let mut candidates = agents.iter().filter(|agent| {
        agent.pane_key.backend == backend
            && agent.pane_key.instance == instance
            && agent.boot_id.as_deref() == Some(boot_id)
            && live_panes.get(&agent.pane_key.pane_id).is_some_and(|pane| {
                agent.pane_pid != 0
                    && pane.pid == Some(agent.pane_pid)
                    && pane.current_command.as_deref() == Some(agent.command.as_str())
            })
            && agent
                .agent_session_id
                .as_deref()
                .is_some_and(|session_id| matches(&agent.pane_key.pane_id, session_id))
    });
    let pane_id = candidates.next()?.pane_key.pane_id.clone();
    candidates.next().is_none().then_some(pane_id)
}

fn register_via_rpc() -> Result<()> {
    let hook = read_hook_input();
    if !guest_claims_pane(hook.as_ref(), true) {
        return Ok(());
    }
    let prompt = hook
        .as_ref()
        .and_then(HookInput::initial_prompt)
        .and_then(normalize_prompt);
    run_status_via_rpc("register", prompt)
}

fn run_via_rpc(cmd: SetWindowStatusCommand) -> Result<()> {
    let status = match cmd {
        SetWindowStatusCommand::Working => "working",
        SetWindowStatusCommand::Waiting => "waiting",
        SetWindowStatusCommand::Done => "done",
        SetWindowStatusCommand::Clear => "clear",
    };

    let hook = read_hook_input();
    if !guest_claims_pane(hook.as_ref(), false) {
        return Ok(());
    }
    // Delegation markers do not cross the RPC boundary, so the guest filters
    // them. Normalizing also bounds the request size; the host applies the
    // capture setting.
    let prompt = hook
        .as_ref()
        .and_then(HookInput::prompt)
        .and_then(normalize_prompt);
    run_status_via_rpc(status, prompt)
}

/// Pane owner as tracked inside a sandbox guest.
#[derive(serde::Serialize, Deserialize)]
struct GuestPaneOwner {
    owner: Option<AgentOwner>,
    agent_session_id: Option<String>,
}

/// Sandbox guest processes are invisible to the host, so the guest applies
/// the pane ownership rule itself, keeping the owner in a private
/// guest-local file per RPC endpoint. Returns whether the hook may update
/// the pane.
fn guest_claims_pane(hook: Option<&HookInput>, registering: bool) -> bool {
    let Some(path) = guest_owner_path() else {
        return true;
    };
    let stored = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<GuestPaneOwner>(&text).ok());
    let stored_session = stored
        .as_ref()
        .and_then(|stored| stored.agent_session_id.clone());
    let caller = Caller::detect();
    let Some(owner) = decide_owner(
        stored.as_ref().and_then(|stored| stored.owner.as_ref()),
        stored_session.as_deref(),
        &caller,
        hook,
        claude_background_hook(),
        AgentOwner::is_alive,
    ) else {
        debug!(
            ?caller,
            "ignoring status hook from a process that does not own the pane"
        );
        return false;
    };
    let hook_session = hook.and_then(HookInput::session_id).map(str::to_string);
    let record = GuestPaneOwner {
        owner,
        agent_session_id: if registering {
            hook_session
        } else {
            hook_session.or(stored_session)
        },
    };
    if let Ok(text) = serde_json::to_vec(&record)
        && let Err(error) = crate::util::write_atomic(&path, &text)
    {
        warn!(%error, "failed to record sandbox pane owner");
    }
    true
}

/// Owner file for this guest's RPC endpoint, in a directory only the
/// current user can access.
fn guest_owner_path() -> Option<std::path::PathBuf> {
    use std::hash::{Hash, Hasher};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    let port: u16 = std::env::var("WM_RPC_PORT").ok()?.parse().ok()?;
    let token = std::env::var("WM_RPC_TOKEN").unwrap_or_default();
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let dir = std::env::temp_dir().join(format!("workmux-{uid}"));
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
    let metadata = std::fs::symlink_metadata(&dir).ok()?;
    if !metadata.is_dir() || metadata.uid() != uid || metadata.permissions().mode() & 0o077 != 0 {
        warn!(dir = %dir.display(), "refusing insecure sandbox owner directory");
        return None;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (port, token).hash(&mut hasher);
    Some(dir.join(format!("status-owner-{:016x}.json", hasher.finish())))
}

fn run_status_via_rpc(status: &str, prompt: Option<String>) -> Result<()> {
    use crate::sandbox::rpc::{RpcClient, RpcRequest, RpcResponse};

    let mut client = RpcClient::from_env()?;
    let response = client.call(&RpcRequest::SetStatus {
        status: status.to_string(),
        prompt,
    })?;

    match response {
        RpcResponse::Ok => Ok(()),
        RpcResponse::Error { message } => {
            warn!(error = %message, "RPC SetStatus failed");
            Ok(()) // Fail silently like the host path does
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live_pane(pid: u32, command: &str) -> LivePaneInfo {
        LivePaneInfo {
            pid: Some(pid),
            current_command: Some(command.to_string()),
            working_dir: std::path::PathBuf::from("/repo"),
            title: None,
            session: Some("test".to_string()),
            window: Some("wm-test".to_string()),
            session_id: Some("$1".to_string()),
            window_id: Some("@1".to_string()),
            window_index: Some(1),
        }
    }

    fn agent_state(pane_id: &str, pane_pid: u32, agent_session_id: &str) -> AgentState {
        AgentState {
            pane_key: crate::state::PaneKey {
                backend: "tmux".to_string(),
                instance: "default".to_string(),
                pane_id: pane_id.to_string(),
            },
            workdir: std::path::PathBuf::from("/repo"),
            status: Some(AgentStatus::Working),
            status_ts: Some(1),
            activity_ts: Some(1),
            pane_title: None,
            pane_pid,
            command: "claude".to_string(),
            updated_ts: 1,
            window_name: Some("wm-test".to_string()),
            session_name: Some("test".to_string()),
            boot_id: Some("boot-1".to_string()),
            agent_kind: Some("claude".to_string()),
            agent_session_id: Some(agent_session_id.to_string()),
            prompt: None,
            remote: None,
            status_token: None,
            owner: None,
        }
    }

    fn no_backend_signals() -> StatusBackendSignals {
        StatusBackendSignals::default()
    }

    fn process(pid: u32) -> AgentOwner {
        AgentOwner {
            pid,
            started: format!("start-{pid}"),
        }
    }

    fn session_hook(session_id: &str) -> HookInput {
        parse_hook_input(&format!(r#"{{"session_id":"{session_id}"}}"#)).unwrap()
    }

    /// Decide for an agent pane owned by process 10 in session "outer".
    fn decide(
        owner: Option<&AgentOwner>,
        caller: Caller,
        hook: Option<&HookInput>,
        owner_alive: bool,
    ) -> Option<Option<AgentOwner>> {
        decide_owner(owner, Some("outer"), &caller, hook, false, |_| owner_alive)
    }

    #[test]
    fn unowned_pane_is_claimed_by_its_first_agent() {
        assert_eq!(
            decide(None, Caller::Agent(process(20)), None, true),
            Some(Some(process(20)))
        );
        assert_eq!(decide(None, Caller::Unknown, None, true), Some(None));
    }

    #[test]
    fn owner_keeps_updating_its_pane() {
        let owner = process(10);
        let hook = session_hook("after-clear");
        assert_eq!(
            decide(Some(&owner), Caller::Agent(process(10)), Some(&hook), true),
            Some(Some(owner))
        );
    }

    #[test]
    fn agent_started_by_live_owner_is_refused() {
        let owner = process(10);
        let nested = session_hook("nested");
        assert_eq!(
            decide(
                Some(&owner),
                Caller::Agent(process(20)),
                Some(&nested),
                true
            ),
            None
        );
        assert_eq!(
            decide(Some(&owner), Caller::Agent(process(20)), None, true),
            None
        );
        // A recycled PID is a different process.
        let recycled = AgentOwner {
            pid: 10,
            started: "later".to_string(),
        };
        assert_eq!(
            decide(Some(&owner), Caller::Agent(recycled), None, true),
            None
        );
    }

    #[test]
    fn unidentified_hook_is_refused_while_owner_runs() {
        let owner = process(10);
        assert_eq!(decide(Some(&owner), Caller::Unknown, None, true), None);
        assert_eq!(
            decide(Some(&owner), Caller::Unknown, None, false),
            Some(None)
        );
    }

    #[test]
    fn terminal_commands_keep_the_live_owner() {
        let owner = process(10);
        assert_eq!(
            decide(Some(&owner), Caller::Terminal, None, true),
            Some(Some(owner.clone()))
        );
        assert_eq!(
            decide(Some(&owner), Caller::Terminal, None, false),
            Some(None)
        );
    }

    #[test]
    fn exited_owner_hands_over_the_pane() {
        let owner = process(10);
        let hook = session_hook("next");
        assert_eq!(
            decide(Some(&owner), Caller::Agent(process(20)), Some(&hook), false),
            Some(Some(process(20)))
        );
    }

    #[test]
    fn owner_session_in_another_process_keeps_the_owner() {
        let owner = process(10);
        let hook = session_hook("outer");
        assert_eq!(
            decide(Some(&owner), Caller::Agent(process(20)), Some(&hook), true),
            Some(Some(owner))
        );
    }

    #[test]
    fn background_continuation_takes_over_with_transcript_lineage() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("outer.jsonl"),
            r#"{"type":"continued-in","sessionId":"outer","continuedInSessionId":"next"}"#,
        )
        .unwrap();
        let transcript = dir.path().join("next.jsonl");
        std::fs::write(&transcript, "").unwrap();
        let hook = parse_hook_input(&format!(
            r#"{{"session_id":"next","transcript_path":"{}"}}"#,
            transcript.display()
        ))
        .unwrap();
        let owner = process(10);
        let check = |background| {
            decide_owner(
                Some(&owner),
                Some("outer"),
                &Caller::Agent(process(20)),
                Some(&hook),
                background,
                |_| true,
            )
        };
        assert_eq!(check(true), Some(Some(process(20))));
        assert_eq!(check(false), None);
    }

    #[test]
    fn status_target_accepts_complete_identity() {
        assert_eq!(
            StatusTarget::from_values(
                Some("zellij".to_string()),
                Some("dev session".to_string()),
                Some("terminal_7".to_string()),
            )
            .unwrap(),
            Some(StatusTarget {
                backend: BackendType::Zellij,
                instance: "dev session".to_string(),
                pane_id: "terminal_7".to_string(),
            })
        );
    }

    #[test]
    fn status_target_accepts_tmux_identity() {
        assert_eq!(
            StatusTarget::from_values(
                Some("tmux".to_string()),
                Some("/tmp/tmux.sock".to_string()),
                Some("%7".to_string()),
            )
            .unwrap(),
            Some(StatusTarget {
                backend: BackendType::Tmux,
                instance: "/tmp/tmux.sock".to_string(),
                pane_id: "%7".to_string(),
            })
        );
    }

    #[test]
    fn status_target_rejects_partial_identity() {
        assert!(
            StatusTarget::from_values(Some("zellij".to_string()), Some("dev".to_string()), None,)
                .is_err()
        );
    }

    #[test]
    fn status_target_is_absent_without_identity_variables() {
        assert_eq!(StatusTarget::from_values(None, None, None).unwrap(), None);
    }

    #[test]
    fn parses_hook_identity_and_transcript() {
        let hook = parse_hook_input(
            r#"{"session_id":"session-1","transcript_path":"/repo/session-1.jsonl"}"#,
        )
        .unwrap();
        assert_eq!(hook.session_id(), Some("session-1"));
        assert_eq!(
            hook.transcript_path(),
            Some(Path::new("/repo/session-1.jsonl"))
        );

        let empty = parse_hook_input(r#"{"session_id":"","transcript_path":""}"#).unwrap();
        assert_eq!(empty.session_id(), None);
        assert_eq!(empty.transcript_path(), None);
        assert!(parse_hook_input("not json").is_none());
    }

    #[test]
    fn hook_prompt_is_read_from_top_level_turns() {
        let claude = parse_hook_input(r#"{"session_id":"s","prompt":"fix the bug"}"#).unwrap();
        assert_eq!(claude.prompt(), Some("fix the bug"));

        let copilot =
            parse_hook_input(r#"{"sessionId":"s","timestamp":1,"cwd":"/repo","prompt":"hi"}"#)
                .unwrap();
        assert_eq!(copilot.prompt(), Some("hi"));

        let codex_subagent = parse_hook_input(
            r#"{"session_id":"s","prompt":"delegated","agent_id":"a1","agent_type":"worker"}"#,
        )
        .unwrap();
        assert_eq!(codex_subagent.prompt(), None);

        let grok_subagent = parse_hook_input(
            r#"{"session_id":"s","sessionId":"s","prompt":"delegated","subagentType":"explore"}"#,
        )
        .unwrap();
        assert_eq!(grok_subagent.session_id(), Some("s"));
        assert_eq!(grok_subagent.prompt(), None);

        let empty_markers =
            parse_hook_input(r#"{"prompt":"top","agent_id":"","subagentType":null}"#).unwrap();
        assert_eq!(empty_markers.prompt(), Some("top"));
    }

    #[test]
    fn malformed_prompt_fields_do_not_break_session_binding() {
        let hook =
            parse_hook_input(r#"{"session_id":"s","prompt":["text"],"agent_id":7}"#).unwrap();
        assert_eq!(hook.session_id(), Some("s"));
        assert_eq!(hook.prompt(), None);
    }

    #[test]
    fn prompts_normalize_to_one_line() {
        assert_eq!(
            normalize_prompt("  fix\nthe\t\tbug\u{1b}[31m  "),
            Some("fix the bug[31m".to_string())
        );
        assert_eq!(normalize_prompt(" \n\t "), None);
        assert_eq!(normalize_prompt("\u{7}"), None);
        assert_eq!(
            normalize_prompt("<system-reminder>task finished</system-reminder>"),
            None
        );
        assert_eq!(
            normalize_prompt("\n <system-reminder>wake</system-reminder>"),
            None
        );
        assert_eq!(
            normalize_prompt(
                "<task-notification>\n<status>completed</status>\n</task-notification>"
            ),
            None
        );
        assert_eq!(
            normalize_prompt("<teammate-message teammate_id=\"a\">hi</teammate-message>"),
            None
        );
        // Prompts that only start with markup are still the user's.
        assert_eq!(
            normalize_prompt("<div> is misaligned"),
            Some("<div> is misaligned".to_string())
        );
        assert_eq!(
            normalize_prompt("<b>bold</b> renders wrong"),
            Some("<b>bold</b> renders wrong".to_string())
        );

        let long = normalize_prompt(&"word ".repeat(200)).unwrap();
        assert_eq!(long.chars().count(), MAX_PROMPT_CHARS);
        assert!(long.ends_with("word…"));
        let exact = "x".repeat(MAX_PROMPT_CHARS);
        assert_eq!(normalize_prompt(&exact), Some(exact));
    }

    #[test]
    fn prompt_updates_follow_capture_setting_and_status() {
        let disabled = Config::default();
        assert_eq!(
            prompt_update(&disabled, AgentStatus::Working, Some("fix")),
            PromptUpdate::Clear
        );
        assert_eq!(
            prompt_update(&disabled, AgentStatus::Done, None),
            PromptUpdate::Clear
        );

        let enabled: Config =
            serde_yaml::from_str("dashboard:\n  agent_columns: [prompt]\n").unwrap();
        assert_eq!(
            prompt_update(&enabled, AgentStatus::Working, Some("fix")),
            PromptUpdate::Set("fix".to_string())
        );
        // Prompt-less events and blank prompts keep the previous prompt.
        assert_eq!(
            prompt_update(&enabled, AgentStatus::Working, None),
            PromptUpdate::Keep
        );
        assert_eq!(
            prompt_update(&enabled, AgentStatus::Working, Some("  ")),
            PromptUpdate::Keep
        );
        // Only prompt submission reports `working`; other events that carry
        // the prompt (Gemini `AfterAgent`) do not set it.
        assert_eq!(
            prompt_update(&enabled, AgentStatus::Done, Some("fix")),
            PromptUpdate::Keep
        );
    }

    #[test]
    fn copilot_session_start_carries_the_initial_prompt() {
        // Copilot fires `sessionStart` after `userPromptSubmitted`, so
        // registration takes the prompt from `initialPrompt`.
        let copilot =
            parse_hook_input(r#"{"sessionId":"s","source":"new","initialPrompt":"fix the bug"}"#)
                .unwrap();
        assert_eq!(copilot.initial_prompt(), Some("fix the bug"));

        let claude_format = parse_hook_input(
            r#"{"hook_event_name":"SessionStart","session_id":"s","initial_prompt":"fix it"}"#,
        )
        .unwrap();
        assert_eq!(claude_format.initial_prompt(), Some("fix it"));
    }

    #[test]
    fn transcript_continuation_requires_exact_lineage() {
        let dir = tempfile::tempdir().unwrap();
        let old_transcript = dir.path().join("session-old.jsonl");
        let new_transcript = dir.path().join("session-new.jsonl");
        std::fs::write(
            &old_transcript,
            concat!(
                "{\"type\":\"user\"}\n",
                "{\"type\":\"continued-in\",\"sessionId\":\"session-old\",",
                "\"continuedInSessionId\":\"session-new\"}\n"
            ),
        )
        .unwrap();
        std::fs::write(&new_transcript, "").unwrap();

        assert!(transcript_records_continuation(
            &new_transcript,
            "session-old",
            "session-new"
        ));
        assert!(!transcript_records_continuation(
            &new_transcript,
            "another-session",
            "session-new"
        ));
        assert!(!transcript_records_continuation(
            &new_transcript,
            "session-old",
            "another-session"
        ));
    }

    #[test]
    fn transcript_continuation_rejects_untrusted_session_paths() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("session-new.jsonl");
        std::fs::write(dir.path().join("session-old.jsonl"), "").unwrap();

        assert!(!transcript_records_continuation(
            &transcript,
            "../session-old",
            "session-new"
        ));
        assert!(!transcript_records_continuation(
            &dir.path().join("wrong-name.jsonl"),
            "session-old",
            "session-new"
        ));
    }

    #[test]
    fn parse_process_snapshot_ignores_malformed_rows() {
        assert_eq!(
            parse_process_parents("  10  7\nmalformed\n  7  1\n"),
            HashMap::from([(10, 7), (7, 1)])
        );
    }

    #[test]
    fn process_ancestry_resolves_exact_pane() {
        let panes = HashMap::from([
            ("%1".to_string(), live_pane(100, "claude")),
            ("%2".to_string(), live_pane(200, "zsh")),
        ]);
        let parents = HashMap::from([(900, 800), (800, 700), (700, 100), (100, 1)]);

        assert_eq!(
            select_pane_for_process_ancestry(&panes, &parents, 900),
            Some("%1".to_string())
        );
    }

    #[test]
    fn process_ancestry_prefers_nearest_pane_root() {
        let panes = HashMap::from([
            ("%1".to_string(), live_pane(100, "claude")),
            ("%2".to_string(), live_pane(700, "claude")),
        ]);
        let parents = HashMap::from([(900, 700), (700, 100), (100, 1)]);

        assert_eq!(
            select_pane_for_process_ancestry(&panes, &parents, 900),
            Some("%2".to_string())
        );
    }

    #[test]
    fn process_ancestry_refuses_unrelated_process() {
        let panes = HashMap::from([("%1".to_string(), live_pane(100, "claude"))]);
        let parents = HashMap::from([(900, 800), (800, 1)]);

        assert_eq!(
            select_pane_for_process_ancestry(&panes, &parents, 900),
            None
        );
    }

    #[test]
    fn agent_session_resolves_same_live_process() {
        let agents = vec![agent_state("%1", 100, "session-1")];
        let panes = HashMap::from([("%1".to_string(), live_pane(100, "claude"))]);

        assert_eq!(
            select_pane_for_agent_session(
                &agents,
                &panes,
                "tmux",
                "default",
                "session-1",
                Some("boot-1"),
            ),
            Some("%1".to_string())
        );
    }

    #[test]
    fn agent_session_refuses_reused_or_ambiguous_pane() {
        let agents = vec![
            agent_state("%1", 100, "session-1"),
            agent_state("%2", 200, "session-1"),
        ];
        let panes = HashMap::from([
            ("%1".to_string(), live_pane(100, "claude")),
            ("%2".to_string(), live_pane(200, "claude")),
        ]);

        assert_eq!(
            select_pane_for_agent_session(
                &agents,
                &panes,
                "tmux",
                "default",
                "session-1",
                Some("boot-1"),
            ),
            None
        );

        let changed_pid = HashMap::from([("%1".to_string(), live_pane(999, "claude"))]);
        assert_eq!(
            select_pane_for_agent_session(
                &agents[..1],
                &changed_pid,
                "tmux",
                "default",
                "session-1",
                Some("boot-1"),
            ),
            None
        );

        let changed_command = HashMap::from([("%1".to_string(), live_pane(100, "zsh"))]);
        assert_eq!(
            select_pane_for_agent_session(
                &agents[..1],
                &changed_command,
                "tmux",
                "default",
                "session-1",
                Some("boot-1"),
            ),
            None
        );

        assert_eq!(
            select_pane_for_agent_session(
                &agents[..1],
                &panes,
                "tmux",
                "default",
                "session-1",
                None,
            ),
            None
        );
    }

    #[test]
    fn background_continuation_requires_one_live_pane_and_respects_ancestry() {
        let dir = tempfile::tempdir().unwrap();
        let old_transcript = dir.path().join("session-old.jsonl");
        let new_transcript = dir.path().join("session-new.jsonl");
        std::fs::write(
            old_transcript,
            concat!(
                "{\"type\":\"continued-in\",\"sessionId\":\"session-old\",",
                "\"continuedInSessionId\":\"session-new\"}\n"
            ),
        )
        .unwrap();
        std::fs::write(&new_transcript, "").unwrap();

        let agents = [
            agent_state("%1", 100, "session-old"),
            agent_state("%2", 200, "session-old"),
        ];
        let panes = HashMap::from([
            ("%1".to_string(), live_pane(100, "claude")),
            ("%2".to_string(), live_pane(200, "claude")),
            ("%3".to_string(), live_pane(300, "claude")),
        ]);
        let hook = HookInput {
            session_id: Some("session-new".to_string()),
            transcript_path: Some(new_transcript.display().to_string()),
            prompt: None,
            agent_id: None,
            subagent_type: None,
            initial_prompt: None,
        };

        let resolve = |agents: &[AgentState], pane, hook: &HookInput| {
            select_pane_for_background_hook(
                agents,
                &panes,
                "tmux",
                "default",
                pane,
                hook,
                Some("boot-1"),
            )
        };
        assert_eq!(resolve(&agents, Some("%1"), &hook).as_deref(), Some("%1"));
        assert_eq!(resolve(&agents[..1], Some("%2"), &hook), None);
        assert_eq!(resolve(&agents[..1], None, &hook).as_deref(), Some("%1"));
        assert_eq!(resolve(&agents, None, &hook), None);
        let stale = agent_state("%1", 999, "session-old");
        assert_eq!(resolve(&[stale], None, &hook), None);

        let ambiguous = [
            agent_state("%1", 100, "session-old"),
            agent_state("%2", 200, "session-new"),
            agent_state("%3", 300, "session-new"),
        ];
        assert_eq!(resolve(&ambiguous, None, &hook), None);
        assert_eq!(
            resolve(&ambiguous, Some("%1"), &hook).as_deref(),
            Some("%1")
        );

        let unrelated = HookInput {
            session_id: Some("unrelated-session".to_string()),
            transcript_path: Some(
                dir.path()
                    .join("unrelated-session.jsonl")
                    .display()
                    .to_string(),
            ),
            prompt: None,
            agent_id: None,
            subagent_type: None,
            initial_prompt: None,
        };
        assert_eq!(resolve(&agents, Some("%1"), &unrelated), None);
        assert_eq!(resolve(&agents[..1], None, &unrelated), None);
    }

    #[test]
    fn status_backend_candidates_preserve_detected_backend_when_signaled() {
        let signals = StatusBackendSignals {
            tmux: true,
            ..Default::default()
        };

        assert_eq!(
            status_backend_candidates_for(BackendType::Tmux, &signals),
            vec![BackendType::Tmux]
        );
    }

    #[test]
    fn status_backend_candidates_use_zellij_when_zellij_env_is_detected() {
        let signals = StatusBackendSignals {
            zellij: true,
            ..Default::default()
        };

        assert_eq!(
            status_backend_candidates_for(BackendType::Zellij, &signals),
            vec![BackendType::Zellij]
        );
    }

    #[test]
    fn status_backend_candidates_try_zellij_after_default_tmux_without_env() {
        assert_eq!(
            status_backend_candidates_for(BackendType::Tmux, &no_backend_signals()),
            vec![BackendType::Tmux, BackendType::Zellij]
        );
    }
}
