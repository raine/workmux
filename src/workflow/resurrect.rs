use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::Result;
use tracing::info;

use crate::config::{self, MuxMode};
use crate::git;
use crate::multiplexer::Multiplexer;
use crate::multiplexer::types::ResumeMode;
#[cfg(test)]
use crate::state::PaneKey;
use crate::state::store::RecoveryAgentChoice;
use crate::state::{AgentState, AgentStateSource, ResurrectionAgentState, StateStore};
use crate::util::{canon_or_self, owning_worktree};

#[derive(Debug)]
pub enum ResurrectAction {
    Restore,
    SkipAlreadyOpen,
    SkipMain,
}

#[derive(Debug)]
pub struct ResurrectCandidate {
    pub handle: String,
    pub action: ResurrectAction,
    pub stale_sources: Vec<AgentStateSource>,
    pub mode: MuxMode,
    pub agent: Option<String>,
    /// Conversation `agent` reported in the pane it was chosen from.
    pub agent_session_id: Option<String>,
}

/// A remote workspace whose local window the previous server had.
#[derive(Debug)]
pub struct RemoteResurrectCandidate {
    pub record: crate::remote::cache::WorkspaceRecord,
    pub action: ResurrectAction,
    pub stale_sources: Vec<AgentStateSource>,
}

pub struct ResurrectPlan {
    pub candidates: Vec<ResurrectCandidate>,
    pub remote: Vec<RemoteResurrectCandidate>,
    /// Sources of panes that relayed remote workspaces which no longer
    /// exist; nothing restores them.
    pub forgotten_remote_sources: Vec<AgentStateSource>,
    pub unmatched_states: usize,
}

type ResurrectHandleState = (MuxMode, Option<RecoveryAgentChoice>, Vec<AgentStateSource>);

fn update_selected_agent(selected: &mut Option<RecoveryAgentChoice>, agent: &AgentState) {
    let Some(candidate) = RecoveryAgentChoice::from_state(agent) else {
        return;
    };
    if selected
        .as_ref()
        .is_none_or(|current| candidate.preferred_over(current))
    {
        *selected = Some(candidate);
    }
}

impl ResurrectCandidate {
    /// How the restored agent pane resumes: the recorded conversation when
    /// there is one, otherwise the agent's latest conversation.
    pub fn resume_mode(&self) -> ResumeMode {
        match (&self.agent, &self.agent_session_id) {
            (Some(agent), Some(id)) => ResumeMode::Session {
                agent: agent.clone(),
                id: id.clone(),
            },
            _ => ResumeMode::Continue,
        }
    }
}

/// Build a plan of what to restore based on stale agent state files.
///
/// Loads raw (non-reconciled) agent states and cross-references them against
/// existing git worktrees and live multiplexer state to determine which
/// worktrees need restoration.
pub fn plan(store: &StateStore, mux: &dyn Multiplexer) -> Result<ResurrectPlan> {
    let backend = mux.name();
    let instance = mux.instance_id();
    let relevant = store.resurrection_snapshot(backend, &instance)?;

    info!(
        relevant_count = relevant.len(),
        backend, instance, "resurrect:plan loading agent state"
    );

    // Get worktrees for current repo
    let worktrees = git::list_worktrees()?;
    let main_root = git::get_main_worktree_root()?;
    let canon_main = canon_or_self(&main_root);

    // Build canonical worktree map: (canon_path, handle)
    let wt_map: Vec<(PathBuf, String)> = worktrees
        .iter()
        .map(|(path, _branch)| {
            let handle = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            (canon_or_self(path), handle)
        })
        .collect();

    // Get live mux state for skip detection
    let mux_windows = mux.get_all_window_names()?;
    let mux_sessions = mux.get_all_session_names()?;
    let config = config::Config::load(None)?;
    let prefix = config.window_prefix();

    // Use config default mode as fallback for worktrees with no stored mode,
    // matching the resolution logic in workflow::open
    let default_mode = config.mode();

    // Group agent states by matched worktree handle
    let mut by_handle: HashMap<String, ResurrectHandleState> = HashMap::new();
    let mut by_workspace: HashMap<(String, String), Vec<AgentStateSource>> = HashMap::new();
    let mut unmatched_states = 0usize;

    for stored in relevant {
        let ResurrectionAgentState {
            state: agent,
            source,
            represented_count,
        } = stored;
        // Panes relaying a remote workspace come back as attach windows, not
        // through local worktrees.
        if let Some(at) = &agent.remote {
            by_workspace
                .entry((at.remote.clone(), at.ws_id.clone()))
                .or_default()
                .push(source);
            continue;
        }
        let canon_agent = canon_or_self(&agent.workdir);

        // Find matching worktree using descendant path matching
        // (agent workdir may be a subdirectory of the worktree root)
        let owner = owning_worktree(&canon_agent, wt_map.iter().map(|(path, _)| path));
        let matched = owner.and_then(|owner| wt_map.iter().find(|(path, _)| path == owner));

        match matched {
            Some((_canon_wt, handle)) if !git::get_worktree_attachment(handle).manages_mux() => {
                unmatched_states += 1;
            }
            Some((_canon_wt, handle)) => {
                info!(
                    pane_id = %agent.pane_key.pane_id,
                    workdir = %agent.workdir.display(),
                    handle,
                    boot_id = ?agent.boot_id,
                    status = ?agent.status,
                    "resurrect:plan matched agent to worktree"
                );
                let mode = git::get_worktree_mode_opt(handle).unwrap_or(default_mode);
                let entry = by_handle
                    .entry(handle.clone())
                    .or_insert_with(|| (mode, None, Vec::new()));
                update_selected_agent(&mut entry.1, &agent);
                entry.2.push(source);
            }
            None => {
                info!(
                    pane_id = %agent.pane_key.pane_id,
                    workdir = %agent.workdir.display(),
                    "resurrect:plan no matching worktree (other project or removed)"
                );
                unmatched_states = unmatched_states.saturating_add(represented_count);
            }
        }
    }

    // Determine action per handle
    let mut candidates = Vec::new();
    for (handle, (mode, agent, pane_keys)) in by_handle {
        let canon_wt = wt_map
            .iter()
            .find(|(_, h)| *h == handle)
            .map(|(p, _)| p.clone())
            .unwrap_or_default();

        let action = if canon_wt == canon_main {
            ResurrectAction::SkipMain
        } else {
            let target_name = if mode == MuxMode::Session {
                git::get_worktree_target_session(&handle).unwrap_or_else(|| handle.clone())
            } else {
                git::get_worktree_target_window(&handle).unwrap_or_else(|| handle.clone())
            };
            let prefixed = crate::multiplexer::util::prefixed(prefix, &target_name);
            let is_open = if mode == MuxMode::Session {
                mux_sessions.contains(&prefixed)
            } else if mux.supports_window_ownership() {
                match git::get_worktree_window_token(&handle) {
                    Some(token) => !mux
                        .resolve_owned_window_targets(
                            &token,
                            &prefixed,
                            git::get_worktree_window_session(&handle).as_deref(),
                            &canon_wt,
                        )?
                        .is_empty(),
                    None => mux_windows.contains(&prefixed),
                }
            } else {
                mux_windows.contains(&prefixed)
            };
            if is_open {
                ResurrectAction::SkipAlreadyOpen
            } else {
                ResurrectAction::Restore
            }
        };

        let (agent, agent_session_id) = match agent {
            Some(choice) => (Some(choice.command), choice.session_id),
            None => (None, None),
        };

        info!(
            handle,
            action = ?action,
            mode = ?mode,
            agent = agent.as_deref(),
            agent_session_id = agent_session_id.as_deref(),
            pane_count = pane_keys.len(),
            "resurrect:plan determined action for handle"
        );

        candidates.push(ResurrectCandidate {
            handle,
            action,
            stale_sources: pane_keys,
            mode,
            agent,
            agent_session_id,
        });
    }

    // Sort by handle for deterministic output
    candidates.sort_by(|a, b| a.handle.cmp(&b.handle));

    let (remote, forgotten_remote_sources) = plan_remote(by_workspace, &canon_main, mux)?;

    Ok(ResurrectPlan {
        candidates,
        remote,
        forgotten_remote_sources,
        unmatched_states,
    })
}

/// Attach windows to recreate for this repository's remote workspaces,
/// from the cache alone: the node is not asked, so nothing restarts.
fn plan_remote(
    by_workspace: HashMap<(String, String), Vec<AgentStateSource>>,
    canon_main: &std::path::Path,
    mux: &dyn Multiplexer,
) -> Result<(Vec<RemoteResurrectCandidate>, Vec<AgentStateSource>)> {
    if by_workspace.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let records = crate::remote::cache::all();
    let mut candidates = Vec::new();
    let mut forgotten = Vec::new();
    for ((remote, ws_id), sources) in by_workspace {
        let record = records
            .iter()
            .find(|record| record.remote == remote && record.ws_id == ws_id);
        let Some(record) = record else {
            forgotten.extend(sources);
            continue;
        };
        if canon_or_self(&record.project_root) != canon_main {
            continue;
        }
        if record.execution.is_none() {
            forgotten.extend(sources);
            continue;
        }
        let action = if crate::remote::lifecycle::window_target(mux, record)?.is_some() {
            ResurrectAction::SkipAlreadyOpen
        } else {
            ResurrectAction::Restore
        };
        candidates.push(RemoteResurrectCandidate {
            record: record.clone(),
            action,
            stale_sources: sources,
        });
    }
    candidates.sort_by(|a, b| a.record.handle.cmp(&b.record.handle));
    Ok((candidates, forgotten))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_agent_state(command: &str, agent_kind: Option<&str>, updated_ts: u64) -> AgentState {
        AgentState {
            pane_key: PaneKey {
                backend: "tmux".to_string(),
                instance: "default".to_string(),
                pane_id: format!("%{updated_ts}"),
            },
            workdir: PathBuf::from("/repo/worktree"),
            status: None,
            status_ts: None,
            activity_ts: Some(updated_ts),
            pane_title: None,
            pane_pid: 12345,
            command: command.to_string(),
            updated_ts,
            window_name: None,
            session_name: None,
            boot_id: None,
            agent_kind: agent_kind.map(|kind| kind.to_string()),
            agent_session_id: None,
            prompt: None,
            remote: None,
            status_token: None,
            owner: None,
        }
    }

    #[test]
    fn resurrect_agent_prefers_valid_agent_kind() {
        let state = test_agent_state("node", Some("codex"), 1);

        assert_eq!(
            RecoveryAgentChoice::from_state(&state).map(|choice| choice.command),
            Some("codex".to_string())
        );
    }

    #[test]
    fn resurrect_agent_uses_known_foreground_command() {
        let state = test_agent_state("codex --yolo", None, 1);

        assert_eq!(
            RecoveryAgentChoice::from_state(&state).map(|choice| choice.command),
            Some("codex".to_string())
        );
    }

    #[test]
    fn resurrect_agent_ignores_unknown_foreground_command() {
        let state = test_agent_state("node", None, 1);

        assert_eq!(RecoveryAgentChoice::from_state(&state), None);
    }

    #[test]
    fn update_selected_agent_keeps_newest_valid_agent() {
        let older = test_agent_state("claude", None, 10);
        let newer_invalid = test_agent_state("node", None, 30);
        let newer = test_agent_state("codex", None, 20);
        let mut selected = None;

        update_selected_agent(&mut selected, &older);
        update_selected_agent(&mut selected, &newer_invalid);
        update_selected_agent(&mut selected, &newer);

        assert_eq!(
            selected.map(|choice| choice.command),
            Some("codex".to_string())
        );
    }

    #[test]
    fn update_selected_agent_breaks_ties_deterministically() {
        let command_state = test_agent_state("codex", None, 10);
        let kind_state = test_agent_state("node", Some("pi"), 10);
        let mut selected = None;

        update_selected_agent(&mut selected, &command_state);
        update_selected_agent(&mut selected, &kind_state);

        assert_eq!(
            selected.map(|choice| choice.command),
            Some("pi".to_string())
        );
    }

    #[test]
    fn update_selected_agent_keeps_session_id_with_chosen_agent() {
        let mut older = test_agent_state("claude", None, 10);
        older.agent_session_id = Some("older-session".to_string());
        let mut newer = test_agent_state("codex", None, 20);
        newer.agent_session_id = Some("newer-session".to_string());
        let mut selected = None;

        update_selected_agent(&mut selected, &newer);
        update_selected_agent(&mut selected, &older);

        let selected = selected.unwrap();
        assert_eq!(selected.command, "codex");
        assert_eq!(selected.session_id.as_deref(), Some("newer-session"));
    }

    fn candidate(agent: Option<&str>, session_id: Option<&str>) -> ResurrectCandidate {
        ResurrectCandidate {
            handle: "feature".to_string(),
            action: ResurrectAction::Restore,
            stale_sources: Vec::new(),
            mode: MuxMode::Window,
            agent: agent.map(str::to_string),
            agent_session_id: session_id.map(str::to_string),
        }
    }

    #[test]
    fn resume_mode_uses_recorded_session() {
        assert_eq!(
            candidate(Some("claude"), Some("abc")).resume_mode(),
            ResumeMode::Session {
                agent: "claude".to_string(),
                id: "abc".to_string(),
            }
        );
    }

    #[test]
    fn resume_mode_continues_without_recorded_session_or_agent() {
        assert_eq!(
            candidate(Some("claude"), None).resume_mode(),
            ResumeMode::Continue
        );
        assert_eq!(candidate(None, None).resume_mode(), ResumeMode::Continue);
    }
}
