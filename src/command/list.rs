use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use crate::config;
use crate::config::MuxMode;
use crate::multiplexer::{AgentStatus, EndReason, create_backend, detect_backend};
use crate::remote::cache::{self, Homecoming, WorkspaceRecord, WorkspaceState};
use crate::util::format_compact_age;
use crate::workflow::pr::{Forge, ReviewState};
use crate::workflow::types::AgentStatusSummary;
use crate::{git, github, gitlab, nerdfont, spinner, workflow};
use anyhow::Result;
use pathdiff::diff_paths;
use serde::Serialize;
use tabled::{
    Table, Tabled,
    settings::{Padding, Style, disable::Remove, location::ByColumnName, object::Columns},
};

struct WorktreeRow {
    project: String,
    branch: String,
    age: String,
    pr_status: String,
    agent_status: String,
    mux_status: String,
    unmerged_status: String,
    path_str: String,
}

impl Tabled for WorktreeRow {
    const LENGTH: usize = 8;

    fn fields(&self) -> Vec<Cow<'_, str>> {
        vec![
            Cow::Borrowed(&self.project),
            Cow::Borrowed(&self.branch),
            Cow::Borrowed(&self.age),
            Cow::Borrowed(&self.pr_status),
            Cow::Borrowed(&self.agent_status),
            Cow::Borrowed(&self.mux_status),
            Cow::Borrowed(&self.unmerged_status),
            Cow::Borrowed(&self.path_str),
        ]
    }

    fn headers() -> Vec<Cow<'static, str>> {
        vec![
            Cow::Borrowed("PROJECT"),
            Cow::Borrowed("BRANCH"),
            Cow::Borrowed("AGE"),
            Cow::Borrowed("PR"),
            Cow::Borrowed("AGENT"),
            Cow::Borrowed("MUX"),
            Cow::Borrowed("UNMERGED"),
            Cow::Borrowed("PATH"),
        ]
    }
}

fn review_statuses(
    repo: Option<&Path>,
    forge: Option<Forge>,
    worktrees: &[workflow::types::WorktreeInfo],
    project: &str,
) -> HashMap<String, String> {
    let origin = git::get_remote_url_in("origin", repo).ok();
    let forge = forge.unwrap_or_else(|| Forge::infer(origin.as_deref()));
    let (prefix, statuses) = match forge {
        Forge::Github => {
            let prs = spinner::with_spinner("Fetching PR status", || github::list_prs_in(repo))
                .unwrap_or_default();
            let statuses = prs
                .into_iter()
                .map(|(branch, pr)| {
                    let state = match pr.state.as_str() {
                        "OPEN" if pr.is_draft => ReviewState::Draft,
                        "MERGED" => ReviewState::Merged,
                        "CLOSED" => ReviewState::Closed,
                        _ => ReviewState::Open,
                    };
                    (branch, (pr.number, state))
                })
                .collect();
            ('#', statuses)
        }
        Forge::Gitlab => {
            let Some(origin) = origin else {
                eprintln!("warning: no origin for GitLab MR lookup in {project}");
                return HashMap::new();
            };
            let branches = worktrees.iter().map(|wt| wt.branch.as_str());
            let result = spinner::with_spinner("Fetching MR status", || {
                gitlab::list_mrs_in(repo, &origin, branches)
            });
            let Ok(list) = result else {
                // glab stderr can contain private remote URLs.
                eprintln!("warning: GitLab MR lookup failed for {project}");
                return HashMap::new();
            };
            if list.incomplete {
                eprintln!("warning: incomplete GitLab MR results for {project}");
            }
            ('!', list.statuses)
        }
    };
    let icons = nerdfont::pr_icons();
    statuses
        .into_iter()
        .map(|(branch, (number, state))| {
            let (icon, color) = match state {
                ReviewState::Draft => (icons.draft, "\x1b[90m"),
                ReviewState::Open => (icons.open, "\x1b[32m"),
                ReviewState::Merged => (icons.merged, "\x1b[35m"),
                ReviewState::Closed => (icons.closed, "\x1b[31m"),
            };
            (branch, format!("{prefix}{number} {color}{icon}\x1b[0m"))
        })
        .collect()
}

/// Format a single agent status as either an icon (TTY) or text label (piped).
fn format_status_label(status: AgentStatus, config: &config::Config, use_icons: bool) -> String {
    if use_icons {
        match status {
            AgentStatus::Working => config.status_icons.working().to_string(),
            AgentStatus::Waiting => config.status_icons.waiting().to_string(),
            AgentStatus::Done => config.status_icons.done().to_string(),
        }
    } else {
        match status {
            AgentStatus::Working => "working".to_string(),
            AgentStatus::Waiting => "waiting".to_string(),
            AgentStatus::Done => "done".to_string(),
        }
    }
}

fn format_agent_status(
    summary: Option<&AgentStatusSummary>,
    config: &config::Config,
    use_icons: bool,
) -> String {
    let summary = match summary {
        Some(s) if !s.statuses.is_empty() => s,
        _ => return "-".to_string(),
    };

    let total = summary.statuses.len();
    if total == 1 {
        format_status_label(summary.statuses[0], config, use_icons)
    } else {
        // Multiple agents: show breakdown
        let working = summary
            .statuses
            .iter()
            .filter(|s| matches!(s, AgentStatus::Working))
            .count();
        let waiting = summary
            .statuses
            .iter()
            .filter(|s| matches!(s, AgentStatus::Waiting))
            .count();
        let done = summary
            .statuses
            .iter()
            .filter(|s| matches!(s, AgentStatus::Done))
            .count();

        let mut parts = Vec::new();
        if working > 0 {
            let label = format_status_label(AgentStatus::Working, config, use_icons);
            parts.push(format!("{}{}", working, label));
        }
        if waiting > 0 {
            let label = format_status_label(AgentStatus::Waiting, config, use_icons);
            parts.push(format!("{}{}", waiting, label));
        }
        if done > 0 {
            let label = format_status_label(AgentStatus::Done, config, use_icons);
            parts.push(format!("{}{}", done, label));
        }
        parts.join(" ")
    }
}

#[derive(Serialize)]
struct JsonWorktree {
    project: String,
    project_path: String,
    handle: String,
    branch: String,
    path: String,
    is_main: bool,
    mode: String,
    has_uncommitted_changes: bool,
    is_open: bool,
    agent_statuses: Vec<AgentStatus>,
    created_at: Option<u64>,
    /// The remote a remote workspace lives on.
    #[serde(skip_serializing_if = "Option::is_none")]
    remote: Option<String>,
}

/// What `list` shows of a remote workspace beyond its record, from the
/// last observation of its node.
#[derive(Default)]
struct RemoteRow {
    statuses: Vec<AgentStatus>,
    ended: Option<EndReason>,
    unmerged: bool,
    dirty: bool,
    connected: bool,
}

/// Remote workspaces of `project_root` (all without one), after asking
/// their nodes for the workspaces their agents spawned, each with what its
/// node last reported.
fn remote_records(
    config: &config::Config,
    project_root: Option<&Path>,
    filter: &[String],
) -> Vec<(WorkspaceRecord, RemoteRow)> {
    let records = || match project_root {
        Some(root) => cache::for_project(root),
        None => cache::all(),
    };
    let observations = crate::remote::agents::observations(config, &records(), true);
    let now = cache::now();
    let row = |record: &WorkspaceRecord| {
        let observation = observations.get(&record.remote)?;
        let observed = observation.of(record)?;
        // Work brought home is not the node's to report any more.
        let git = observed
            .git
            .as_ref()
            .filter(|_| record.homecoming.is_none());
        Some(RemoteRow {
            statuses: observed
                .panes
                .iter()
                .filter_map(|pane| pane.agent.as_ref()?.status)
                .collect(),
            ended: observed.ended,
            unmerged: git.is_some_and(|git| git.ahead > 0),
            dirty: git.is_some_and(|git| git.is_dirty),
            connected: observation.is_connected(now),
        })
    };
    records()
        .into_iter()
        .filter(|record| {
            filter.is_empty()
                || filter
                    .iter()
                    .any(|token| *token == record.handle || *token == record.branch)
        })
        .map(|record| {
            let row = row(&record).unwrap_or_default();
            (record, row)
        })
        .collect()
}

struct ProjectWorktree {
    project: String,
    project_path: PathBuf,
    worktree: workflow::types::WorktreeInfo,
    pr_status: String,
}

fn project_name(root: &Path) -> String {
    root.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| root.to_string_lossy().into_owned())
}

fn discover_project_roots(mux: &dyn crate::multiplexer::Multiplexer) -> Result<Vec<PathBuf>> {
    let agents = crate::state::StateStore::new()?.load_reconciled_agents(mux)?;
    let roots: BTreeSet<PathBuf> = agents
        .iter()
        .filter_map(|agent| git::get_main_worktree_root_in(Some(&agent.path)).ok())
        .map(|root| crate::util::canon_or_self(&root))
        .collect();
    Ok(roots.into_iter().collect())
}

pub fn run(
    show_pr: bool,
    forge: Option<Forge>,
    json: bool,
    all: bool,
    filter: &[String],
) -> Result<()> {
    let display_config = config::Config::load(None)?;
    let mux = create_backend(detect_backend());
    let mut worktrees = Vec::new();
    let roots = if all {
        discover_project_roots(mux.as_ref())?
    } else {
        vec![git::get_main_worktree_root()?]
    };
    for root in &roots {
        let repo = all.then_some(root.as_path());
        let project_config;
        let config = if all {
            project_config = config::Config::load_with_location_from(root, None)?.0;
            &project_config
        } else {
            &display_config
        };
        let rows = workflow::list_in(config, mux.as_ref(), filter, repo)?;
        if rows.is_empty() {
            continue;
        }
        let project = project_name(root);
        let statuses = if show_pr && !json {
            review_statuses(repo, forge, &rows, &project)
        } else {
            HashMap::new()
        };
        worktrees.extend(rows.into_iter().map(|worktree| {
            ProjectWorktree {
                project: project.clone(),
                project_path: root.clone(),
                pr_status: statuses
                    .get(&worktree.branch)
                    .cloned()
                    .unwrap_or_else(|| "-".into()),
                worktree,
            }
        }));
    }
    let remotes = remote_records(
        &display_config,
        if all { None } else { Some(&roots[0]) },
        filter,
    );

    let remote_open = |record: &WorkspaceRecord| {
        crate::remote::lifecycle::window_target(mux.as_ref(), record)
            .is_ok_and(|target| target.is_some())
    };

    if worktrees.is_empty() && remotes.is_empty() {
        if json {
            println!("[]");
        } else {
            println!("No worktrees found");
        }
        return Ok(());
    }

    if json {
        let entries: Vec<JsonWorktree> = worktrees
            .into_iter()
            .map(|entry| {
                let wt = entry.worktree;
                JsonWorktree {
                    project: entry.project,
                    project_path: entry.project_path.to_string_lossy().into_owned(),
                    handle: wt.handle,
                    branch: wt.branch,
                    path: wt.path.to_string_lossy().to_string(),
                    is_main: wt.is_main,
                    mode: match wt.mode {
                        MuxMode::Window => "window".to_string(),
                        MuxMode::Session => "session".to_string(),
                    },
                    has_uncommitted_changes: git::has_uncommitted_changes(&wt.path).unwrap_or(true),
                    is_open: wt.has_mux_window,
                    agent_statuses: wt
                        .agent_status
                        .map(|summary| summary.statuses)
                        .unwrap_or_default(),
                    created_at: wt.created_at,
                    remote: None,
                }
            })
            .chain(remotes.iter().map(|(record, row)| JsonWorktree {
                project: project_name(&record.project_root),
                project_path: record.project_root.to_string_lossy().into_owned(),
                handle: record.handle.clone(),
                branch: record.branch.clone(),
                path: record.remote_worktree.clone().unwrap_or_default(),
                is_main: false,
                mode: "window".to_string(),
                has_uncommitted_changes: row.dirty,
                is_open: remote_open(record),
                agent_statuses: row.statuses.clone(),
                created_at: Some(record.created_at),
                remote: Some(record.remote.clone()),
            }))
            .collect();
        println!("{}", serde_json::to_string(&entries)?);
        return Ok(());
    }

    // Use icons when outputting to a terminal, text labels when piped (for agents)
    let use_icons = std::io::stdout().is_terminal();
    let current_dir = std::env::current_dir()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let display_data: Vec<WorktreeRow> = worktrees
        .into_iter()
        .map(|entry| {
            let wt = entry.worktree;
            let path_str = diff_paths(&wt.path, &current_dir)
                .map(|p| {
                    let s = p.display().to_string();
                    if s.is_empty() || s == "." {
                        "(here)".to_string()
                    } else {
                        s
                    }
                })
                .unwrap_or_else(|| wt.path.display().to_string());

            let age = if wt.is_main {
                "-".to_string()
            } else {
                wt.created_at
                    .map(|ts| format_compact_age(now.saturating_sub(ts)))
                    .unwrap_or_else(|| "-".to_string())
            };

            WorktreeRow {
                project: entry.project,
                branch: wt.branch,
                age,
                pr_status: entry.pr_status,
                agent_status: format_agent_status(
                    wt.agent_status.as_ref(),
                    &display_config,
                    use_icons,
                ),
                mux_status: if wt.has_mux_window {
                    "✓".to_string()
                } else {
                    "-".to_string()
                },
                unmerged_status: if wt.has_unmerged {
                    "●".to_string()
                } else {
                    "-".to_string()
                },
                path_str,
            }
        })
        .chain(remotes.iter().map(|(record, row)| {
            let agent_status = match row.ended {
                Some(reason) => reason.label().to_string(),
                None => format_agent_status(
                    Some(&AgentStatusSummary {
                        statuses: row.statuses.clone(),
                    }),
                    &display_config,
                    use_icons,
                ),
            };
            let place = match (&record.homecoming, record.state) {
                (Some(Homecoming::Merged { .. }), _) => "merged, cleanup pending",
                (Some(Homecoming::Pulled { .. }), _) => "pulled, cleanup pending",
                (Some(_), _) => "merge in progress",
                (None, WorkspaceState::Provisioning) => "provisioning",
                (None, WorkspaceState::Ready) if !row.connected => "disconnected",
                (None, WorkspaceState::Ready) => "",
            };
            WorktreeRow {
                project: project_name(&record.project_root),
                branch: record.branch.clone(),
                age: format_compact_age(now.saturating_sub(record.created_at)),
                pr_status: "-".to_string(),
                agent_status,
                mux_status: if remote_open(record) {
                    "✓".to_string()
                } else {
                    "-".to_string()
                },
                unmerged_status: if row.unmerged { "●" } else { "-" }.to_string(),
                path_str: if place.is_empty() {
                    format!("remote:{}", record.remote)
                } else {
                    format!("remote:{} ({place})", record.remote)
                },
            }
        }))
        .collect();

    let mut table = Table::new(display_data);
    table
        .with(Style::blank())
        .modify(Columns::new(0..8), Padding::new(0, 1, 0, 0));

    if !all {
        table.with(Remove::column(ByColumnName::new("PROJECT")));
    }
    if !show_pr {
        table.with(Remove::column(ByColumnName::new("PR")));
    }

    println!("{table}");

    Ok(())
}
