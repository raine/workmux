use crate::command::args::{MultiArgs, PlacementArgs, PromptArgs, RescueArgs, SetupFlags};
use crate::config::{MuxMode, SidebarHeight, SidebarPosition, SidebarWidth};
use crate::multiplexer::AgentStatus;
use crate::workflow::pr::{Forge, PrReference};
use crate::{claude, command, config, git, nerdfont};
use anyhow::{Context, Result};
use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::{Shell, generate};
use std::path::PathBuf;

macro_rules! impl_passthrough_typed_value_parser {
    ($parser:ty) => {
        impl clap::builder::TypedValueParser for $parser {
            type Value = String;

            fn parse_ref(
                &self,
                cmd: &clap::Command,
                _arg: Option<&clap::Arg>,
                value: &std::ffi::OsStr,
            ) -> Result<Self::Value, clap::Error> {
                clap::builder::StringValueParser::new().parse_ref(cmd, None, value)
            }

            fn possible_values(
                &self,
            ) -> Option<Box<dyn Iterator<Item = clap::builder::PossibleValue> + '_>> {
                None
            }
        }
    };
}

fn try_list_worktrees() -> Option<Vec<(PathBuf, String)>> {
    if !git::is_git_repo().unwrap_or(false) {
        return None;
    }
    git::list_worktrees().ok()
}

#[derive(Clone, Debug)]
struct WorktreeBranchParser;

impl WorktreeBranchParser {
    fn new() -> Self {
        Self
    }

    fn get_branches(&self) -> Vec<String> {
        let Some(worktrees) = try_list_worktrees() else {
            return Vec::new();
        };

        let main_branch = git::get_default_branch().ok();

        worktrees
            .into_iter()
            .map(|(_, branch)| branch)
            // Filter out the main branch, as it's not a candidate for merging/removing.
            .filter(|branch| main_branch.as_deref() != Some(branch.as_str()))
            // Filter out detached HEAD states.
            .filter(|branch| branch != "(detached)")
            .collect()
    }
}

impl_passthrough_typed_value_parser!(WorktreeBranchParser);

/// Parser for worktree handles (directory names), used for open/path/remove commands.
#[derive(Clone, Debug)]
struct WorktreeHandleParser;

impl WorktreeHandleParser {
    fn new() -> Self {
        Self
    }

    fn get_handles() -> Vec<String> {
        let Some(worktrees) = try_list_worktrees() else {
            return Vec::new();
        };

        let main_worktree_root = git::get_main_worktree_root().ok();

        worktrees
            .into_iter()
            .filter_map(|(path, _)| {
                // Filter out the main worktree
                if main_worktree_root.as_ref() == Some(&path) {
                    return None;
                }
                // Extract directory name as the handle
                path.file_name()
                    .map(|name| name.to_string_lossy().to_string())
            })
            .collect()
    }
}

impl_passthrough_typed_value_parser!(WorktreeHandleParser);

/// Parser for agent targets, used for send/capture/status/wait/run commands.
///
/// Includes local worktree handles plus active agents from other projects.
/// Cross-project agents appear as `project:handle` when their name would be ambiguous.
#[derive(Clone, Debug)]
struct AgentTargetParser;

impl AgentTargetParser {
    fn new() -> Self {
        Self
    }

    fn get_targets() -> Vec<String> {
        // Start with local worktree handles
        let mut targets = WorktreeHandleParser::get_handles();

        // Also include the main worktree handle (agents can run there too)
        if git::is_git_repo().unwrap_or(false)
            && let Ok(main_root) = git::get_main_worktree_root()
            && let Some(name) = main_root.file_name()
        {
            let handle = name.to_string_lossy().to_string();
            if !targets.contains(&handle) {
                targets.push(handle);
            }
        }

        // Append global agent handles from reconciled state
        let mux = crate::multiplexer::create_backend(crate::multiplexer::detect_backend());
        if let Ok(store) = crate::state::StateStore::new()
            && let Ok(agents) = store.load_reconciled_agents(mux.as_ref())
        {
            let mut seen_roots = std::collections::HashSet::new();
            for agent in &agents {
                let root = crate::workflow::find_worktree_root(&agent.path)
                    .unwrap_or_else(|| agent.path.clone());
                if !seen_roots.insert(root.clone()) {
                    continue;
                }
                if let Some(name) = root.file_name() {
                    let handle = name.to_string_lossy().to_string();
                    if !targets.contains(&handle) {
                        targets.push(handle.clone());
                    }
                    if let Some(qualified) =
                        crate::workflow::AgentProject::for_worktree(&root).selector(&handle)
                        && !targets.contains(&qualified)
                    {
                        targets.push(qualified);
                    }
                }
            }
        }

        targets.sort();
        targets.dedup();
        targets
    }
}

impl_passthrough_typed_value_parser!(AgentTargetParser);

#[derive(Clone, Debug)]
struct GitBranchParser;

impl GitBranchParser {
    fn new() -> Self {
        Self
    }

    fn get_branches() -> Vec<String> {
        // Don't attempt completions if not in a git repo.
        if !git::is_git_repo().unwrap_or(false) {
            return Vec::new();
        }

        // Fail silently on completion; don't disrupt the user's shell.
        git::list_checkout_branches().unwrap_or_default()
    }
}

impl_passthrough_typed_value_parser!(GitBranchParser);

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
#[command(name = "workmux")]
#[command(about = "An opinionated workflow tool that orchestrates git worktrees and tmux")]
#[command(help_template = "\
{about}

{usage-heading} {usage}

Worktree lifecycle:
  add          Create a new worktree and tmux window
  remove       Remove a worktree, tmux window, and branch without merging [rm]
  rename       Rename a worktree, tmux window/session, and optionally branch
  merge        Merge a branch, then clean up the worktree and tmux window
  rebase       Rebase a worktree branch onto its base branch
  open         Open a tmux window for an existing worktree
  close        Close a worktree's tmux window (keeps the worktree and branch)
  resurrect    Restore worktree windows after a tmux or computer crash

Monitoring:
  dashboard    Show a TUI dashboard of all active workmux agents
  sidebar      Toggle a live agent status sidebar in tmux or Zellij
  list         List all worktrees [ls]
  path         Get the filesystem path of a worktree
  status       Query agent status for worktrees

Setup and configuration:
  init         Generate example .workmux.yaml configuration file
  setup        Set up agent status tracking hooks and install skills
  config       Manage global configuration
  sandbox      Manage sandbox settings
  remote       Manage SSH remotes that run agents
  sync-files   Re-apply file operations (copy/symlink) to worktrees
  claude       Claude Code integration commands

Agent interaction:
  send         Send a prompt or instruction to a running agent
  capture      Capture terminal output from a running agent
  wait         Wait for agents to reach a target status
  run          Run a command in a worktree's window
  reap-agents  Exit tracked agent processes older than a configured age

Help and updates:
  docs         Show detailed documentation (renders README.md)
  changelog    Show the changelog (what's new in each version)
  update       Update workmux to the latest version
  completions  Generate shell completions
  help         Print help for a command

Options:
  -h, --help     Print help
  -V, --version  Print version

Run 'workmux docs' for detailed documentation.
")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(ValueEnum, Clone, Copy, Debug)]
enum CliMuxMode {
    Window,
    Session,
}

/// `clap_complete::Shell` plus Nushell, whose generator lives in a separate crate.
#[derive(ValueEnum, Clone, Copy, Debug)]
enum CompletionShell {
    Bash,
    Elvish,
    Fish,
    Powershell,
    Zsh,
    Nushell,
}

impl From<CliMuxMode> for MuxMode {
    fn from(value: CliMuxMode) -> Self {
        match value {
            CliMuxMode::Window => MuxMode::Window,
            CliMuxMode::Session => MuxMode::Session,
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    #[command(name = "_remote-operation", hide = true)]
    RemoteOperation {
        remote: String,
        ws_id: String,
        id: String,
    },
    #[command(name = "_notify-status", hide = true)]
    NotifyStatus {
        #[arg(long)]
        backend: String,
        #[arg(long, allow_hyphen_values = true)]
        instance: String,
        #[arg(long, allow_hyphen_values = true)]
        pane: String,
        #[arg(long)]
        token: String,
        #[arg(long, value_enum)]
        event: crate::notifications::DesktopEvent,
        #[arg(long)]
        delay_ms: u64,
    },
    #[command(name = "_deferred-cleanup", hide = true)]
    DeferredCleanup {
        #[arg(long, allow_hyphen_values = true)]
        worktree_path: PathBuf,
        #[arg(long, allow_hyphen_values = true)]
        branch_name: String,
        #[arg(long, allow_hyphen_values = true)]
        handle: String,
        #[arg(long)]
        keep_branch: bool,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        device: u64,
        #[arg(long)]
        inode: u64,
        #[arg(long, allow_hyphen_values = true)]
        expected_worktree: PathBuf,
        #[arg(long, allow_hyphen_values = true)]
        admin_dir: PathBuf,
        #[arg(long, allow_hyphen_values = true)]
        common_dir: PathBuf,
        #[arg(long, allow_hyphen_values = true)]
        dot_git: PathBuf,
        #[arg(long, value_parser = ["window", "session"])]
        source_mode: String,
        #[arg(long, allow_hyphen_values = true)]
        source_name: String,
        #[arg(long, allow_hyphen_values = true)]
        parent_session: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        source_id: Option<String>,
    },

    /// Create a new worktree and tmux window
    Add {
        /// Name of the branch (creates if it doesn't exist) or remote ref (e.g., origin/feature).
        /// When used with --pr, this becomes the custom local branch name.
        #[arg(required_unless_present_any = ["pr", "auto_name"], value_parser = GitBranchParser::new())]
        branch_name: Option<String>,

        /// Pull/merge request number or full GitHub/GitLab URL to checkout
        #[arg(long, conflicts_with_all = ["base", "auto_name"], value_name = "NUMBER|URL")]
        pr: Option<PrReference>,

        /// Forge for numeric --pr references (auto-detects gitlab.com; otherwise GitHub)
        #[arg(long, value_enum, requires = "pr")]
        forge: Option<Forge>,

        /// Generate branch name from prompt using LLM
        #[arg(short = 'A', long = "auto-name", conflicts_with = "pr")]
        auto_name: bool,

        /// Base branch/commit/tag to branch from (overrides config base_branch; config may use "auto"; defaults to current branch)
        #[arg(long)]
        base: Option<String>,

        /// Explicit name for the worktree directory and tmux window (overrides worktree_naming strategy and worktree_prefix)
        #[arg(long)]
        name: Option<String>,

        /// Explicit name for the workmux-managed tmux target
        #[arg(long = "target-name")]
        target_name: Option<String>,

        /// Parent tmux session for window-mode targets
        #[arg(long = "parent-session")]
        parent_session: Option<String>,

        #[command(flatten)]
        prompt: PromptArgs,

        #[command(flatten)]
        setup: SetupFlags,

        #[command(flatten)]
        rescue: RescueArgs,

        #[command(flatten)]
        multi: MultiArgs,

        #[command(flatten)]
        placement: PlacementArgs,

        /// Use a named pane layout from config instead of default panes
        #[arg(short = 'l', long, conflicts_with = "agent")]
        layout: Option<String>,

        /// Resume the agent's most recent conversation at the destination worktree path
        #[arg(short = 'c', long = "continue", conflicts_with = "fork")]
        continue_session: bool,

        /// Fork the last conversation from the current worktree into the new one.
        /// Specify a session ID to fork a specific conversation, or omit for most recent.
        #[arg(long, num_args = 0..=1, default_missing_value = "", require_equals = true)]
        fork: Option<String>,

        /// Block until the created tmux window is closed
        #[arg(short = 'W', long)]
        wait: bool,

        /// Override the multiplexer mode for this command only
        #[arg(long, value_enum)]
        mode: Option<CliMuxMode>,

        /// Create the window in its own tmux session (useful for session-per-project workflows)
        #[arg(short = 's', long, conflicts_with = "mode")]
        session: bool,

        /// Show what would be created without making persistent changes
        #[arg(long)]
        dry_run: bool,

        /// Create and provision the worktree without a multiplexer target
        #[arg(long)]
        headless: bool,

        /// Emit a machine-readable headless provisioning receipt
        #[arg(long, requires = "headless")]
        json: bool,

        /// Use an alternate config file for this invocation (still merges with global config)
        #[arg(long, value_hint = clap::ValueHint::FilePath)]
        config: Option<PathBuf>,
    },

    /// Open a tmux window for an existing worktree
    Open {
        /// Open without switching to the window or session
        #[arg(short = 'b', long)]
        background: bool,

        /// Worktree name(s) (directory name, visible in tmux window). Optional with --new.
        #[arg(value_parser = WorktreeHandleParser::new(), required_unless_present = "new")]
        names: Vec<String>,

        /// Re-run post-create hooks (e.g., pnpm install)
        #[arg(long)]
        run_hooks: bool,

        /// Re-apply file operations (copy/symlink)
        #[arg(long)]
        force_files: bool,

        /// Force opening in a new window (creates suffix like -2, -3) instead of switching to existing
        #[arg(long, short = 'n')]
        new: bool,

        /// Override the multiplexer mode for this command only
        #[arg(long, value_enum)]
        mode: Option<CliMuxMode>,

        /// Open in session mode (overrides stored mode for this worktree)
        #[arg(short = 's', long, conflicts_with = "mode")]
        session: bool,

        /// Explicit name for the workmux-managed tmux target
        #[arg(long = "target-name")]
        target_name: Option<String>,

        /// Parent tmux session for window-mode targets
        #[arg(long = "parent-session")]
        parent_session: Option<String>,

        /// Resume the agent's most recent conversation in this worktree
        #[arg(short = 'c', long = "continue")]
        continue_session: bool,

        #[command(flatten)]
        prompt: PromptArgs,

        /// Use an alternate config file for this invocation (still merges with global config)
        #[arg(long, value_hint = clap::ValueHint::FilePath)]
        config: Option<PathBuf>,
    },

    /// Close a worktree's tmux window (keeps the worktree and branch)
    Close {
        /// Worktree name (defaults to current directory if omitted)
        #[arg(value_parser = WorktreeHandleParser::new())]
        name: Option<String>,
    },

    /// Restore worktree windows after a tmux or computer crash
    ///
    /// Uses persisted agent state files to detect which worktrees had active
    /// agents before the crash.
    Resurrect {
        /// Show what would be restored without doing it
        #[arg(long)]
        dry_run: bool,
    },

    /// Merge a branch, then clean up the worktree and tmux window
    Merge {
        /// Worktree name or branch (defaults to current directory)
        #[arg(value_parser = WorktreeHandleParser::new())]
        name: Option<String>,

        /// The target branch to merge into (defaults to main_branch from config)
        #[arg(long, value_parser = GitBranchParser::new())]
        into: Option<String>,

        /// Ignore uncommitted and staged changes
        #[arg(long)]
        ignore_uncommitted: bool,

        /// Rebase the branch onto the main branch before merging (fast-forward)
        #[arg(long, group = "merge_strategy")]
        rebase: bool,

        /// Squash all commits from the branch into a single commit on the main branch
        #[arg(long, group = "merge_strategy")]
        squash: bool,

        /// Keep the worktree, window, and branch after merging (skip cleanup)
        #[arg(short = 'k', long)]
        keep: bool,

        /// Clean up the worktree, window, and branch after merging
        #[arg(long, conflicts_with = "keep")]
        cleanup: bool,

        /// Skip running pre-merge hooks
        #[arg(short = 'n', long)]
        no_verify: bool,

        /// Skip running all hooks (pre-merge and pre-remove)
        #[arg(long)]
        no_hooks: bool,

        /// Show a system notification on successful merge
        #[arg(long)]
        notification: bool,
    },

    /// Rebase a worktree branch onto its base branch
    Rebase {
        /// Worktree name or branch (defaults to current directory)
        #[arg(value_parser = WorktreeHandleParser::new())]
        name: Option<String>,
    },

    /// Rename a worktree, its tmux window/session, and (optionally) its branch
    Rename {
        /// [OLD_NAME] NEW_NAME. If only one argument is given, renames the current worktree.
        #[arg(required = true, num_args = 1..=2, value_parser = WorktreeHandleParser::new())]
        names: Vec<String>,

        /// Also rename the underlying git branch to match the new handle
        #[arg(short = 'b', long)]
        branch: bool,
    },

    /// Remove a worktree, tmux window, and branch without merging
    #[command(visible_alias = "rm")]
    Remove {
        /// Worktree names (defaults to current directory name if empty)
        #[arg(value_parser = WorktreeHandleParser::new(), conflicts_with_all = ["gone", "all"], num_args = 0..)]
        names: Vec<String>,

        /// Remove worktrees whose upstream remote branch has been deleted (e.g., after PR merge)
        #[arg(long, conflicts_with = "all")]
        gone: bool,

        /// Remove all worktrees (except the main worktree)
        #[arg(long)]
        all: bool,

        /// Skip confirmation and ignore uncommitted changes
        #[arg(short, long)]
        force: bool,

        /// Keep the local branch (only remove worktree and tmux window)
        #[arg(short = 'k', long)]
        keep_branch: bool,
    },

    /// List all worktrees
    #[command(visible_alias = "ls")]
    List {
        /// Show GitHub PR (gh) or GitLab MR (glab) status for each worktree
        #[arg(long)]
        pr: bool,

        /// Forge for --pr (detects gitlab.com per repository, otherwise GitHub)
        #[arg(long, value_enum, requires = "pr")]
        forge: Option<Forge>,

        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// List worktrees across repositories with tracked agents
        #[arg(long)]
        all: bool,

        /// Filter by worktree name or branch (supports multiple)
        #[arg(value_parser = WorktreeBranchParser::new())]
        filter: Vec<String>,
    },

    /// Get the filesystem path of a worktree
    Path {
        /// Worktree name (directory name)
        #[arg(value_parser = WorktreeHandleParser::new())]
        name: String,
    },

    /// Send a prompt or instruction to a running agent
    ///
    /// Nothing is sent to an agent waiting on a dialog, which the input
    /// would answer, or to a worktree with several agents; target one of
    /// those by pane ID. Failures print a stable error name and exit with
    /// its code: agent_waiting (3), ambiguous_target (4), agent_not_found
    /// (5), send_stalled (6), agent_gone (7), agent_status_unknown (8),
    /// skill_unsupported (9), timeout (124).
    Send {
        /// Worktree name (supports cross-project with project:handle
        /// syntax), or an agent's pane ID
        #[arg(value_parser = AgentTargetParser::new())]
        name: String,

        /// Text to send (reads from --file or stdin if omitted); with
        /// --skill, the skill's arguments
        #[arg(conflicts_with = "file")]
        text: Option<String>,

        /// Read prompt from file
        #[arg(short, long, conflicts_with_all = ["text", "skill"])]
        file: Option<String>,

        /// Invoke the skill NAME in the agent's own syntax: /NAME in Claude
        /// Code, Gemini, and OpenCode, /skill:NAME in Pi and Oh My Pi, $NAME
        /// in Codex. Other agents are refused (skill_unsupported)
        #[arg(long, value_name = "NAME", value_parser = parse_skill_name)]
        skill: Option<String>,

        /// Confirm the agent acted on the prompt, then wait for an --until
        /// status. An agent that was not working must show activity within
        /// 5 seconds (send_stalled)
        #[arg(long)]
        wait: bool,

        /// Statuses that end --wait, comma-separated [default: done,waiting]
        #[arg(
            long,
            requires = "wait",
            value_delimiter = ',',
            value_parser = ["working", "waiting", "done"]
        )]
        until: Vec<String>,

        /// Give up --wait after this many seconds (exit 124)
        #[arg(long, requires = "wait")]
        timeout: Option<u64>,
    },

    /// Open a shell in a remote workspace, in this terminal
    ///
    /// The shell starts in the workspace's working directory on its server,
    /// in a new container when the agent runs in one. Exiting the shell
    /// leaves the agent and its workspace running.
    Shell {
        /// Remote workspace handle or branch (supports project:handle);
        /// defaults to the remote workspace of the current window
        #[arg(value_parser = AgentTargetParser::new())]
        name: Option<String>,

        /// Run on the server itself even when the agent runs in a container
        #[arg(long)]
        host: bool,
    },

    /// Capture terminal output from a running agent
    Capture {
        /// Worktree name (supports cross-project with project:handle
        /// syntax), or an agent's pane ID
        #[arg(value_parser = AgentTargetParser::new())]
        name: String,

        /// Number of lines to capture
        #[arg(short = 'n', long, default_value = "200")]
        lines: u16,
    },

    /// Query agent status for worktrees
    Status {
        /// Worktree names (supports cross-project with project:handle syntax)
        #[arg(value_parser = AgentTargetParser::new())]
        worktrees: Vec<String>,

        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Report tracked agents across all repositories
        #[arg(long, conflicts_with = "worktrees")]
        all: bool,

        /// Include git info (staged/unstaged changes, unmerged commits)
        #[arg(long)]
        git: bool,
    },

    /// Wait for agents to reach a target status
    Wait {
        /// Worktree names (supports cross-project with project:handle syntax)
        #[arg(required = true, value_parser = AgentTargetParser::new())]
        worktrees: Vec<String>,

        /// Target status to wait for
        #[arg(long, default_value = "done")]
        status: String,

        /// Maximum wait time in seconds
        #[arg(long)]
        timeout: Option<u64>,

        /// Return when ANY worktree reaches target (default: wait for ALL)
        #[arg(long)]
        any: bool,
    },

    /// Run a command in a worktree's window
    Run {
        /// Worktree name (supports cross-project with project:handle syntax)
        #[arg(value_parser = AgentTargetParser::new())]
        name: String,

        /// Command to run (everything after --)
        #[arg(last = true, required = true)]
        command: Vec<String>,

        /// Run in background without waiting (default: wait and stream output)
        #[arg(short = 'b', long)]
        background: bool,

        /// Keep run artifacts after completion (for debugging)
        #[arg(long)]
        keep: bool,

        /// Maximum wait time in seconds
        #[arg(long)]
        timeout: Option<u64>,
    },

    /// Exit tracked agent processes older than a configured age
    #[command(name = "reap-agents")]
    ReapAgents {
        /// Age threshold in hours
        #[arg(long, default_value = "24", value_parser = clap::value_parser!(u64).range(1..))]
        hours: u64,

        /// Actually exit matching agents instead of showing what would happen
        #[arg(short, long)]
        force: bool,
    },

    /// Re-apply file operations (copy/symlink) to worktrees
    #[command(name = "sync-files")]
    SyncFiles {
        /// Sync all worktrees instead of just the current one
        #[arg(long)]
        all: bool,
    },

    /// Generate example .workmux.yaml configuration file
    Init,

    /// Set up agent status tracking hooks and install skills
    Setup {
        /// Only set up status tracking hooks
        #[arg(long)]
        hooks: bool,
        /// Only install skills
        #[arg(long)]
        skills: bool,
        /// Run without prompting: install everything and replace locally
        /// modified bundled skills. Works without a terminal.
        #[arg(short, long)]
        yes: bool,
    },

    /// Remove agent status tracking hooks, skills, and cache/state dirs
    #[command(hide = true)]
    Uninstall {
        /// Show what would be removed without actually removing
        #[arg(long)]
        dry_run: bool,
    },

    /// Show detailed documentation (renders README.md)
    Docs,

    /// Show the changelog (what's new in each version)
    Changelog,

    /// Update workmux to the latest version
    Update,

    /// Control a live agent status sidebar in tmux, Zellij or Rex
    Sidebar {
        /// Scope tmux or Rex to this session; Zellij is always scoped to its current session
        #[arg(short = 's', long)]
        session: bool,

        #[command(flatten)]
        appearance: SidebarAppearanceArgs,

        #[command(subcommand)]
        action: Option<SidebarAction>,
    },

    /// Run the sidebar TUI (internal use)
    #[command(hide = true, name = "_sidebar-run")]
    SidebarRun,

    /// Sync sidebar into a window (internal use)
    #[command(hide = true, name = "_sidebar-sync")]
    SidebarSync {
        /// Target window ID
        #[arg(long)]
        window: Option<String>,
    },

    /// Reflow sidebar layout after window resize (internal use)
    #[command(hide = true, name = "_sidebar-reflow")]
    SidebarReflow {
        /// Target window ID
        #[arg(long)]
        window: Option<String>,
    },

    /// Reflow sidebar layouts in all windows (internal use)
    #[command(hide = true, name = "_sidebar-reflow-all")]
    SidebarReflowAll {
        /// Exclude this window ID from reflow (e.g. the window that just lost a pane)
        #[arg(long)]
        exclude: Option<String>,
    },

    /// Run the sidebar daemon (internal use)
    #[command(hide = true, name = "_sidebar-daemon")]
    SidebarDaemon,

    /// Show a TUI dashboard of all active workmux agents across all sessions
    Dashboard {
        /// Preview pane size as percentage (10-90). Larger = more preview, less table.
        #[arg(long, short = 'P', value_parser = clap::value_parser!(u8).range(10..=90))]
        preview_size: Option<u8>,

        /// Open diff view directly for the current worktree
        #[arg(long, short = 'd')]
        diff: bool,

        /// Filter to only show agents in the current session
        #[arg(short = 's', long)]
        session: bool,

        /// Open directly on the specified tab
        #[arg(long, short = 't', value_enum)]
        tab: Option<command::dashboard::DashboardTab>,
    },

    /// Manage global configuration
    Config(command::config::ConfigArgs),

    /// Claude Code integration commands
    Claude {
        #[command(subcommand)]
        command: ClaudeCommands,
    },

    /// Bundled skills
    Skill {
        #[command(subcommand)]
        command: SkillCommands,
    },

    /// Manage sandbox settings
    Sandbox(command::sandbox::SandboxArgs),

    /// Manage SSH remotes that run agents
    Remote(command::remote::RemoteArgs),

    /// Remote node entry point (runs on the remote, JSON in and out)
    #[command(hide = true)]
    Node(command::node::NodeArgs),

    /// Set agent status for the current tmux window (used by hooks)
    #[command(hide = true)]
    SetWindowStatus {
        #[arg(value_enum)]
        command: command::set_window_status::SetWindowStatusCommand,
    },

    /// Register the agent in the current multiplexer pane (used by hooks)
    #[command(hide = true)]
    RegisterAgent,

    /// Set the base branch for the current worktree (used after rebasing)
    #[command(hide = true, name = "set-base")]
    SetBase {
        /// The new base branch
        #[arg(value_parser = GitBranchParser::new())]
        base: String,
    },

    /// Execute a run spec (internal use)
    #[command(hide = true, name = "_exec")]
    Exec {
        /// Absolute path to run directory
        #[arg(long)]
        run_dir: std::path::PathBuf,
    },

    /// Switch to the agent that most recently completed or is waiting for input
    #[command(hide = true, name = "last-done")]
    LastDone,

    /// Switch to the last visited agent (toggle between two)
    #[command(hide = true, name = "last-agent")]
    LastAgent,

    /// Execute a command on the host (used by guest shims)
    #[command(hide = true, name = "host-exec")]
    HostExec {
        /// Command name and arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        args: Vec<String>,
    },

    /// Read clipboard from host (used by sandbox clipboard shims)
    #[command(hide = true, name = "clipboard-read")]
    ClipboardRead {
        /// MIME type to read
        mime: String,
    },

    /// Generate shell completions
    Completions {
        /// The shell to generate completions for
        #[arg(value_enum)]
        shell: CompletionShell,
    },

    /// Output worktree branch names for shell completion (internal use)
    #[command(hide = true, name = "_complete-branches")]
    CompleteBranches,

    /// Output worktree handles for shell completion (internal use)
    #[command(hide = true, name = "_complete-handles")]
    CompleteHandles,

    /// Output git branches for shell completion (internal use)
    #[command(hide = true, name = "_complete-git-branches")]
    CompleteGitBranches,

    /// Output agent targets for shell completion (internal use)
    ///
    /// Includes local worktree handles plus active agents from other projects.
    #[command(hide = true, name = "_complete-agent-targets")]
    CompleteAgentTargets,

    /// Background update check (internal use)
    #[command(hide = true, name = "_check-update")]
    CheckUpdate,
}

#[derive(Args, Debug, Default)]
pub struct SidebarAppearanceArgs {
    /// Sidebar placement when enabling
    #[arg(long, value_enum)]
    position: Option<SidebarPosition>,

    /// Sidebar width in columns or as a percentage, for example 40 or 15%
    #[arg(long)]
    width: Option<SidebarWidth>,

    /// Sidebar height in rows or as a percentage, for example 3 or 10%
    #[arg(long)]
    height: Option<SidebarHeight>,
}

#[derive(Subcommand, Debug)]
pub enum SidebarAction {
    /// Ensure the sidebar is running
    On {
        #[command(flatten)]
        appearance: SidebarAppearanceArgs,
    },
    /// Ensure the sidebar is stopped
    Off,
    /// Switch to the next agent in sidebar order
    Next,
    /// Switch to the previous agent in sidebar order
    Prev,
    /// Jump to the Nth agent in sidebar order (1-indexed)
    Jump {
        /// Agent number (1-9)
        #[arg(value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
        index: u64,
    },
    /// Toggle rule-based views for all sidebars, or explicitly turn them on/off.
    View {
        /// on: each window uses its matching view; off: show all agents
        #[arg(value_name = "MODE", value_parser = ["on", "off"])]
        mode: Option<String>,
    },
    /// Set sidebar filter mode. Toggles if no mode given.
    Filter {
        /// Filter mode: "none"/"all" or "session"/"project"
        #[arg(value_name = "MODE")]
        mode: Option<String>,
    },
    /// Set sidebar grouping. Toggles between grouped and flat if no mode is
    /// given.
    Group {
        /// Grouping: "none"/"off", "project" or "session"
        #[arg(value_name = "MODE")]
        mode: Option<String>,
        /// Drop the runtime grouping and follow the config file again
        #[arg(long, conflicts_with = "mode")]
        clear: bool,
    },
}

#[derive(Subcommand)]
enum ClaudeCommands {
    /// Remove stale entries from ~/.claude.json for deleted worktrees
    Prune,
}

#[derive(Subcommand)]
enum SkillCommands {
    /// Print a bundled skill's instructions, for an agent to follow
    ///
    /// Works in any agent, whatever its skill syntax, and regardless of
    /// whether the skill is installed or allows model invocation. A
    /// customized installed copy takes precedence over the bundled one.
    Show {
        /// Skill name (merge, rebase, worktree, coordinator, open-pr, workmux)
        name: String,

        /// Arguments, substituted for $ARGUMENTS in the skill
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

/// A skill name as agents name skill directories: letters, digits, `-`,
/// `_`, and `:` for plugin namespaces.
fn parse_skill_name(name: &str) -> std::result::Result<String, String> {
    let valid = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'));
    if valid {
        Ok(name.to_string())
    } else {
        Err("a skill name has only letters, digits, '-', '_', and ':'".to_string())
    }
}

fn is_headless_add(cmd: &Commands) -> bool {
    matches!(cmd, Commands::Add { headless: true, .. })
}

/// Check if the command should show the nerdfont setup prompt.
/// Only commands that display icons should trigger the prompt.
fn should_prompt_nerdfont(cmd: &Commands) -> bool {
    !is_headless_add(cmd)
        && matches!(
            cmd,
            Commands::Add { .. }
                | Commands::Init
                | Commands::Dashboard { .. }
                | Commands::List { .. }
        )
}

/// Check if the command should show the status tracking setup wizard.
/// Excludes `Setup` to avoid double-prompting (the setup command handles its own flow).
/// Excludes `Dashboard` because the wizard prompt interferes with the TUI.
fn should_prompt_status_setup(cmd: &Commands) -> bool {
    !is_headless_add(cmd)
        && matches!(
            cmd,
            Commands::Add { .. } | Commands::Init | Commands::List { .. }
        )
}

/// Check if the command should trigger a background update check.
fn should_check_update(cmd: &Commands) -> bool {
    !is_headless_add(cmd) && matches!(cmd, Commands::Add { .. })
}

/// Check if the command may end with the one-time remote servers notice.
/// JSON output and headless runs (`add --json` requires `--headless`) are
/// read by scripts and agents, so they never do.
fn should_announce_remotes(cmd: &Commands) -> bool {
    matches!(
        cmd,
        Commands::Add {
            headless: false,
            ..
        } | Commands::List { json: false, .. }
    )
}

// --- Public Entry Point ---
pub fn run() -> Result<()> {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(mut e) => {
            // Filter hidden (underscore-prefixed) commands from "similar subcommands" suggestions.
            // Workaround for https://github.com/clap-rs/clap/issues/4853
            if e.kind() == ErrorKind::InvalidSubcommand {
                let visible = e
                    .get(ContextKind::SuggestedSubcommand)
                    .and_then(|v| match v {
                        ContextValue::Strings(suggestions) => {
                            let filtered: Vec<String> = suggestions
                                .iter()
                                .filter(|s| !s.starts_with('_'))
                                .cloned()
                                .collect();
                            Some(filtered)
                        }
                        _ => None,
                    });
                if let Some(visible) = visible {
                    e.insert(
                        ContextKind::SuggestedSubcommand,
                        ContextValue::Strings(visible),
                    );
                }
            }
            e.exit()
        }
    };

    // Node verbs speak JSON to another workmux; they must not load config,
    // prompt, or check for updates.
    let cli = match cli.command {
        Commands::Node(args) => return command::node::run(args),
        command => Cli { command },
    };

    // Extract config override early so the side-effect loads (nerdfont, update
    // check) respect the user's explicit --config choice.
    let config_override = match &cli.command {
        Commands::Add { config, .. } => config.as_deref(),
        Commands::Open { config, .. } => config.as_deref(),
        _ => None,
    };

    // Always initialize nerdfont setting for prefix consistency across commands.
    // Only prompt interactively for commands that display icons.
    // If config fails to load, skip the nerdfont wizard -- it will be shown on
    // the next successful run and the real error surfaces when the command loads
    // config with `?`.
    let (cfg, config_ok) = match config::Config::load_with_override(None, config_override) {
        Ok(cfg) => (cfg, true),
        Err(_) => (config::Config::default(), false),
    };
    let has_pua = nerdfont::config_has_pua(&cfg);
    let nerdfont_enabled = if cfg.nerdfont.is_some() || has_pua {
        // Already configured or PUA detected
        cfg.nerdfont.unwrap_or(has_pua)
    } else if config_ok && should_prompt_nerdfont(&cli.command) {
        // Prompt user (returns None in non-interactive mode)
        nerdfont::check_and_prompt(&cfg)?.unwrap_or(false)
    } else {
        false
    };
    nerdfont::init(Some(nerdfont_enabled), has_pua);

    // Check agent status tracking setup after nerdfont.
    // Uses a separate gate to avoid double-prompting when running `workmux setup`.
    if config_ok
        && should_prompt_status_setup(&cli.command)
        && let Err(e) = crate::agent_setup::prompt_wizard()
    {
        tracing::debug!(?e, "status setup wizard failed");
    }

    // Background update check: reads local cache, optionally shows a notice,
    // and spawns a background process to refresh the cache if stale.
    if should_check_update(&cli.command) {
        command::update::check_and_notify(&cfg);
    }

    let announce_remotes = config_ok && should_announce_remotes(&cli.command);
    let remotes_configured = !cfg.remotes.is_empty();

    let result = match cli.command {
        Commands::NotifyStatus {
            backend,
            instance,
            pane,
            token,
            event,
            delay_ms,
        } => crate::notifications::run_status_worker(
            crate::state::PaneKey {
                backend,
                instance,
                pane_id: pane,
            },
            &token,
            event,
            std::time::Duration::from_millis(delay_ms),
        ),
        Commands::DeferredCleanup {
            worktree_path,
            branch_name,
            handle,
            keep_branch,
            force,
            device,
            inode,
            expected_worktree,
            admin_dir,
            common_dir,
            dot_git,
            source_mode,
            source_name,
            parent_session,
            source_id,
        } => {
            let mode = if source_mode == "session" {
                MuxMode::Session
            } else {
                MuxMode::Window
            };
            crate::workflow::run_deferred_cleanup_worker(
                crate::workflow::types::DeferredCleanup {
                    worktree_path,
                    branch_name,
                    handle,
                    keep_branch,
                    force,
                    expected_identity: crate::workflow::types::WorktreeCleanupIdentity {
                        device,
                        inode,
                        repository: git::RepositoryIdentity {
                            worktree: expected_worktree,
                            admin_dir,
                            common_dir,
                            dot_git,
                            is_bare: false,
                        },
                    },
                },
                mode,
                source_name,
                parent_session,
                source_id,
            )
        }
        Commands::Add {
            branch_name,
            pr,
            forge,
            auto_name,
            base,
            name,
            target_name,
            parent_session,
            prompt,
            setup,
            rescue,
            multi,
            placement,
            layout,
            continue_session,
            fork,
            wait,
            mode,
            session,
            dry_run,
            headless,
            json,
            config,
        } => {
            let remote = command::add::check_placement(&cfg, &placement)?;
            let mode_override = mode
                .map(MuxMode::from)
                .or(session.then_some(MuxMode::Session));
            command::add::run(
                branch_name.as_deref(),
                pr,
                forge,
                auto_name,
                base.as_deref(),
                name,
                target_name,
                parent_session,
                prompt,
                setup,
                rescue,
                multi,
                layout,
                continue_session,
                fork,
                wait,
                dry_run,
                mode_override,
                headless,
                json,
                config.as_deref(),
                remote,
            )
        }
        Commands::Open {
            background,
            names,
            run_hooks,
            force_files,
            new,
            mode,
            session,
            target_name,
            parent_session,
            continue_session,
            prompt,
            config,
        } => {
            let mode_override = mode
                .map(MuxMode::from)
                .or(session.then_some(MuxMode::Session));
            command::open::run(
                &names,
                background,
                run_hooks,
                force_files,
                new,
                mode_override,
                target_name,
                parent_session,
                continue_session,
                prompt,
                config.as_deref(),
            )
        }
        Commands::RemoteOperation { remote, ws_id, id } => {
            crate::remote::operation::run(&remote, &ws_id, &id)
        }
        Commands::Close { name } => command::close::run(name.as_deref()),
        Commands::Resurrect { dry_run } => command::resurrect::run(dry_run),
        Commands::Merge {
            name,
            into,
            ignore_uncommitted,
            rebase,
            squash,
            keep,
            cleanup,
            no_verify,
            no_hooks,
            notification,
        } => command::merge::run(
            name.as_deref(),
            into.as_deref(),
            ignore_uncommitted,
            rebase,
            squash,
            keep,
            cleanup,
            no_verify,
            no_hooks,
            notification,
        ),
        Commands::Rebase { name } => command::rebase::run(name.as_deref()),
        Commands::Remove {
            names,
            gone,
            all,
            force,
            keep_branch,
        } => command::remove::run(names, gone, all, force, keep_branch),
        Commands::Rename { names, branch } => {
            reject_remote("rename", names.iter())?;
            command::rename::run(names, branch)
        }
        Commands::List {
            pr,
            forge,
            json,
            all,
            filter,
        } => command::list::run(pr, forge, json, all, &filter),
        Commands::Path { name } => {
            reject_remote("path", [&name])?;
            command::path::run(&name)
        }
        Commands::Send {
            name,
            text,
            file,
            skill,
            wait,
            until,
            timeout,
        } => {
            let wait = if wait {
                Some(command::send::WaitFor {
                    until: if until.is_empty() {
                        vec![AgentStatus::Done, AgentStatus::Waiting]
                    } else {
                        until
                            .iter()
                            .map(|status| command::wait::parse_status(status))
                            .collect::<Result<_>>()?
                    },
                    timeout: timeout.map(std::time::Duration::from_secs),
                })
            } else {
                None
            };
            let content = match &skill {
                Some(skill) => command::send::Content::Skill {
                    name: skill,
                    args: text.as_deref().unwrap_or(""),
                },
                None => command::send::Content::Text {
                    text: text.as_deref(),
                    file: file.as_deref(),
                },
            };
            command::send::run(&name, content, wait)
        }
        Commands::Shell { name, host } => command::shell::run(name.as_deref(), host),
        Commands::Capture { name, lines } => command::capture::run(&name, lines),
        Commands::Status {
            worktrees,
            json,
            all,
            git,
        } => command::status::run(&worktrees, json, all, git),
        Commands::Wait {
            worktrees,
            status,
            timeout,
            any,
        } => command::wait::run(&worktrees, &status, timeout, any),
        Commands::Run {
            name,
            command,
            background,
            keep,
            timeout,
        } => {
            reject_remote("run", [&name])?;
            command::run::run(&name, command, background, keep, timeout)
        }
        Commands::ReapAgents { hours, force } => {
            command::reap_agents::run(hours.saturating_mul(3600), force)
        }
        Commands::Exec { run_dir } => command::exec::run(&run_dir),
        Commands::SyncFiles { all } => command::sync_files::run(all),
        Commands::Init => crate::config::Config::init(),
        Commands::Setup { hooks, skills, yes } => command::setup::run(hooks, skills, yes),
        Commands::Uninstall { dry_run } => command::uninstall::run(dry_run),
        Commands::Docs => command::docs::run(),
        Commands::Changelog => command::changelog::run(),
        Commands::Update => command::update::run(),
        Commands::Sidebar {
            session,
            appearance,
            action,
        } => match action {
            Some(SidebarAction::On { appearance }) => {
                if session {
                    command::sidebar::on_session(
                        appearance.position,
                        appearance.width,
                        appearance.height,
                    )
                } else {
                    command::sidebar::on(appearance.position, appearance.width, appearance.height)
                }
            }
            Some(SidebarAction::Off) => {
                if appearance.position.is_some()
                    || appearance.width.is_some()
                    || appearance.height.is_some()
                {
                    anyhow::bail!(
                        "--position, --width, and --height only apply when enabling the sidebar"
                    );
                }
                if session {
                    command::sidebar::off_session()
                } else {
                    command::sidebar::off()
                }
            }
            Some(SidebarAction::Next) => {
                command::sidebar::navigate(command::sidebar::NavAction::Next)
            }
            Some(SidebarAction::Prev) => {
                command::sidebar::navigate(command::sidebar::NavAction::Prev)
            }
            Some(SidebarAction::Jump { index }) => {
                command::sidebar::navigate(command::sidebar::NavAction::Jump(index as usize))
            }
            Some(SidebarAction::View { mode }) => {
                command::sidebar::set_views_enabled(mode.as_deref())
            }
            Some(SidebarAction::Filter { mode }) => {
                command::sidebar::set_filter_mode(mode.as_deref())
            }
            Some(SidebarAction::Group { mode, clear }) => {
                command::sidebar::set_group_by(mode.as_deref(), clear)
            }
            None => {
                if session {
                    command::sidebar::toggle_session(
                        appearance.position,
                        appearance.width,
                        appearance.height,
                    )
                } else {
                    command::sidebar::toggle(
                        appearance.position,
                        appearance.width,
                        appearance.height,
                    )
                }
            }
        },
        Commands::SidebarRun => command::sidebar::run_sidebar(),
        Commands::SidebarSync { window } => command::sidebar::sync(window.as_deref()),
        Commands::SidebarReflow { window } => command::sidebar::reflow(window.as_deref()),
        Commands::SidebarReflowAll { exclude } => command::sidebar::reflow_all(exclude.as_deref()),
        Commands::SidebarDaemon => command::sidebar::run_daemon(),
        Commands::Dashboard {
            preview_size,
            diff,
            session,
            tab,
        } => command::dashboard::run(preview_size, diff, session, tab),
        Commands::Config(args) => command::config::run(args),
        Commands::Claude { command } => match command {
            ClaudeCommands::Prune => prune_claude_config(),
        },
        Commands::Skill { command } => match command {
            SkillCommands::Show { name, args } => {
                print!("{}", crate::skills::instructions(&name, &args.join(" "))?);
                Ok(())
            }
        },
        Commands::Sandbox(args) => command::sandbox::run(args),
        Commands::Remote(args) => command::remote::run(args),
        Commands::Node(_) => unreachable!("node is dispatched before config load"),
        Commands::SetWindowStatus { command } => command::set_window_status::run(command),
        Commands::RegisterAgent => command::set_window_status::register_agent(),
        Commands::SetBase { base } => command::set_base::run(&base),
        Commands::LastDone => command::last_done::run(),
        Commands::LastAgent => command::last_agent::run(),
        Commands::HostExec { args } => {
            let (command, cmd_args) = args
                .split_first()
                .ok_or_else(|| anyhow::anyhow!("host-exec requires a command name"))?;
            let code = command::host_exec::run(command, cmd_args)?;
            std::process::exit(code);
        }
        Commands::ClipboardRead { mime } => {
            let code = command::clipboard_read::run(&mime)?;
            std::process::exit(code);
        }
        Commands::Completions { shell } => {
            generate_completions(shell);
            Ok(())
        }
        Commands::CompleteBranches => {
            for branch in WorktreeBranchParser::new().get_branches() {
                println!("{branch}");
            }
            Ok(())
        }
        Commands::CompleteHandles => {
            for handle in WorktreeHandleParser::get_handles() {
                println!("{handle}");
            }
            Ok(())
        }
        Commands::CompleteGitBranches => {
            for branch in GitBranchParser::get_branches() {
                println!("{branch}");
            }
            Ok(())
        }
        Commands::CompleteAgentTargets => {
            for target in AgentTargetParser::get_targets() {
                println!("{target}");
            }
            Ok(())
        }
        Commands::CheckUpdate => command::update::run_background_check(),
    };

    if announce_remotes && result.is_ok() {
        crate::remote::notice::show_once(remotes_configured);
    }
    result
}

/// Refuse `command` for names that are remote workspaces.
fn reject_remote<'a>(command: &str, names: impl IntoIterator<Item = &'a String>) -> Result<()> {
    names
        .into_iter()
        .try_for_each(|name| crate::remote::cache::reject_remote_handle(name, command))
}

fn prune_claude_config() -> Result<()> {
    claude::prune_stale_entries().context("Failed to prune Claude configuration")?;
    Ok(())
}

fn generate_completions(shell: CompletionShell) {
    let mut cmd = Cli::command();
    let name = cmd.get_name().to_string();

    let shell = match shell {
        CompletionShell::Bash => Shell::Bash,
        CompletionShell::Elvish => Shell::Elvish,
        CompletionShell::Fish => Shell::Fish,
        CompletionShell::Powershell => Shell::PowerShell,
        CompletionShell::Zsh => Shell::Zsh,
        CompletionShell::Nushell => {
            let mut buf = Vec::new();
            generate(clap_complete_nushell::Nushell, &mut cmd, &name, &mut buf);
            print!("{}", prepare_nushell(&String::from_utf8_lossy(&buf)));
            return;
        }
    };

    // Generate base completions
    let mut buf = Vec::new();
    generate(shell, &mut cmd, &name, &mut buf);
    let base_script = String::from_utf8_lossy(&buf);

    // Append dynamic branch completion for each shell
    // Note: PowerShell and Elvish are not supported because clap_complete generates
    // anonymous completers that can't be wrapped without breaking standard completions.
    match shell {
        Shell::Zsh => {
            let base = prepare_zsh_base(&base_script, &name);
            println!("{base}");
            print_zsh_dynamic_completion();
        }
        _ => {
            print!("{base_script}");
            match shell {
                Shell::Bash => print_bash_dynamic_completion(),
                Shell::Fish => print_fish_dynamic_completion(),
                _ => {}
            }
        }
    }
}

/// Rename the clap-generated zsh completion function so the dynamic wrapper
/// (in `zsh_dynamic.zsh`) can take the primary `_workmux` name.
///
/// The dynamic wrapper needs to BE `_workmux` — the function zsh autoloads
/// from fpath. It delegates flag completion to `_workmux_base` (the renamed
/// clap output) and handles positional args with dynamic helpers.
///
/// The `replace("_{name}", "_{name}_base")` is precise: `_{name}` (with the
/// leading underscore) only appears as zsh function identifiers in clap's
/// output. Bare `{name}` in `#compdef`, `_describe` strings, `curcontext`,
/// and state names is unaffected.
fn prepare_zsh_base(script: &str, name: &str) -> String {
    let fn_prefix = format!("_{name}");
    let base_fn_prefix = format!("_{name}_base");

    let script = script.replace(&fn_prefix, &base_fn_prefix);

    // Strip the autoload/eval detection block clap appends at the end.
    // After renaming it registers _workmux_base, which conflicts with our
    // dynamic wrapper's own registration.
    let funcstack_block = format!(
        "\nif [ \"$funcstack[1]\" = \"{base_fn_prefix}\" ]; then\n    \
         {base_fn_prefix} \"$@\"\nelse\n    \
         compdef {base_fn_prefix} {name}\nfi\n"
    );
    match script.strip_suffix(&funcstack_block) {
        Some(stripped) => stripped.to_string(),
        None => script,
    }
}

/// Attach the dynamic completers from `nushell_dynamic.nu` to the generated
/// externs. Nushell binds completers per parameter (`name: string@"..."`), so
/// unlike the other shells the generated script is rewritten, not wrapped.
fn prepare_nushell(script: &str) -> String {
    let mut out = String::new();
    let mut cmd = String::new();
    let mut positional_seen = false;
    for line in script.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("export extern \"workmux ") {
            cmd = rest.split('"').next().unwrap_or_default().to_string();
            positional_seen = false;
        }
        let flag = trimmed
            .starts_with("--")
            .then(|| trimmed.split(':').next().unwrap_or_default());
        let is_param = trimmed.contains(": string ") || trimmed.ends_with(": string");
        // Only the first positional is a worktree/branch; later ones are free text.
        let completer = match (cmd.as_str(), flag) {
            _ if !is_param || (flag.is_none() && positional_seen) => None,
            ("open" | "remove" | "rename" | "path" | "merge" | "rebase" | "close", None)
            | ("merge", Some("--into")) => Some("handles"),
            ("send" | "capture" | "status" | "wait" | "run", None) => Some("agent-targets"),
            ("add", None | Some("--base")) => Some("git-branches"),
            _ => None,
        };
        if is_param && flag.is_none() {
            positional_seen = true;
        }
        match completer {
            Some(c) => out.push_str(&line.replacen(
                ": string",
                &format!(": string@\"nu-complete workmux {c}\""),
                1,
            )),
            None => out.push_str(line),
        }
        out.push('\n');
        if line == "module completions {" {
            out.push_str(include_str!("scripts/completions/nushell_dynamic.nu"));
        }
    }
    out
}

fn print_zsh_dynamic_completion() {
    print!("{}", include_str!("scripts/completions/zsh_dynamic.zsh"));
}

fn print_bash_dynamic_completion() {
    print!("{}", include_str!("scripts/completions/bash_dynamic.bash"));
}

fn print_fish_dynamic_completion() {
    print!("{}", include_str!("scripts/completions/fish_dynamic.fish"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_notice_only_follows_human_facing_commands() {
        let announces =
            |args: &[&str]| should_announce_remotes(&Cli::try_parse_from(args).unwrap().command);
        assert!(announces(&["workmux", "add", "feat"]));
        assert!(announces(&["workmux", "list"]));
        assert!(!announces(&[
            "workmux",
            "add",
            "feat",
            "--headless",
            "--json"
        ]));
        assert!(!announces(&["workmux", "list", "--json"]));
        assert!(!announces(&["workmux", "status"]));
        assert!(!announces(&["workmux", "dashboard"]));
        assert!(!announces(&["workmux", "set-window-status", "working"]));
        assert!(!announces(&["workmux", "remote"]));
    }

    #[test]
    fn add_continue_accepts_prompt() {
        for flag in ["--continue", "-c"] {
            let cli = Cli::try_parse_from([
                "workmux",
                "add",
                "followup",
                flag,
                "-P",
                "followup.md",
                "-b",
            ])
            .unwrap();
            let Commands::Add {
                continue_session,
                prompt,
                ..
            } = cli.command
            else {
                panic!("expected add command");
            };
            assert!(continue_session);
            assert_eq!(prompt.prompt_file, Some(PathBuf::from("followup.md")));
        }
    }

    #[test]
    fn add_placement_flags_parse() {
        let parse = |args: &[&str]| {
            let cli = Cli::try_parse_from(args).unwrap();
            let Commands::Add {
                branch_name,
                placement,
                ..
            } = cli.command
            else {
                panic!("expected add command");
            };
            (branch_name, placement.remote, placement.local)
        };
        assert_eq!(
            parse(&["wm", "add", "feat", "--remote"]),
            (Some("feat".into()), Some(None), false)
        );
        assert_eq!(
            parse(&["wm", "add", "--remote", "hetzner", "feat"]),
            (Some("feat".into()), Some(Some("hetzner".into())), false)
        );
        assert_eq!(
            parse(&["wm", "add", "--remote=hetzner", "feat"]),
            (Some("feat".into()), Some(Some("hetzner".into())), false)
        );
        assert_eq!(
            parse(&["wm", "add", "feat", "--local"]),
            (Some("feat".into()), None, true)
        );
        let err = Cli::try_parse_from(["wm", "add", "feat", "--local", "--remote"])
            .err()
            .expect("--local and --remote must conflict");
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
    }

    #[test]
    fn node_and_remote_commands_parse() {
        assert!(Cli::try_parse_from(["wm", "node", "hello", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["wm", "node", "hello"]).is_err());
        assert!(Cli::try_parse_from(["wm", "remote"]).is_ok());
        assert!(Cli::try_parse_from(["wm", "remote", "setup", "hetzner"]).is_ok());
        assert!(Cli::try_parse_from(["wm", "remote", "doctor", "hetzner"]).is_ok());
    }

    #[test]
    fn add_continue_conflicts_with_fork() {
        for fork in ["--fork", "--fork=session-id"] {
            let err = Cli::try_parse_from(["workmux", "add", "followup", "--continue", fork])
                .err()
                .expect("continue and fork must conflict");
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn add_pr_parses_number_and_github_url() {
        for (value, expected_branch) in [
            ("190", None),
            ("https://github.com/raine/workmux/pull/190", Some("main")),
            (
                "https://github.example.com/owner/repo/pull/190",
                Some("enterprise"),
            ),
        ] {
            let mut args = vec!["wm", "add", "--pr", value];
            if let Some(branch) = expected_branch {
                args.push(branch);
            }
            let cli = Cli::try_parse_from(args).unwrap();

            match cli.command {
                Commands::Add {
                    branch_name, pr, ..
                } => {
                    assert_eq!(branch_name.as_deref(), expected_branch);
                    assert_eq!(pr.unwrap().number(), 190);
                }
                _ => panic!("expected add command"),
            }
        }
    }

    #[test]
    fn add_forge_requires_pr() {
        assert!(Cli::try_parse_from(["wm", "add", "branch", "--forge", "gitlab"]).is_err());
        let cli = Cli::try_parse_from(["wm", "add", "--pr", "123", "--forge", "gitlab"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Add {
                forge: Some(Forge::Gitlab),
                ..
            }
        ));
    }

    #[test]
    fn list_forge_requires_pr() {
        assert!(Cli::try_parse_from(["wm", "list", "--forge", "gitlab"]).is_err());
        assert!(Cli::try_parse_from(["wm", "list", "--pr", "--forge", "github"]).is_ok());
    }

    #[test]
    fn add_pr_rejects_invalid_url() {
        let err = match Cli::try_parse_from([
            "wm",
            "add",
            "--pr",
            "https://github.com/raine/workmux/issues/190",
        ]) {
            Ok(_) => panic!("expected invalid PR URL"),
            Err(err) => err,
        };

        assert_eq!(err.kind(), ErrorKind::ValueValidation);
        assert!(err.to_string().contains("full GitHub pull request URL"));
    }

    #[test]
    fn sidebar_position_flag_parses_supported_values() {
        let cli = Cli::try_parse_from(["workmux", "sidebar", "--position", "top"]).unwrap();

        match cli.command {
            Commands::Sidebar {
                appearance, action, ..
            } => {
                assert_eq!(appearance.position, Some(SidebarPosition::Top));
                assert!(action.is_none());
            }
            _ => panic!("expected sidebar command"),
        }
    }

    #[test]
    fn sidebar_dimension_flags_parse_columns_rows_and_percentages() {
        let cli = Cli::try_parse_from(["workmux", "sidebar", "--width", "40", "--height", "10%"])
            .unwrap();

        match cli.command {
            Commands::Sidebar { appearance, .. } => {
                assert_eq!(
                    appearance.width,
                    Some(crate::config::SidebarWidth::Absolute(40))
                );
                assert_eq!(
                    appearance.height,
                    Some(crate::config::SidebarHeight::Percent(10))
                );
            }
            _ => panic!("expected sidebar command"),
        }
    }

    #[test]
    fn sidebar_on_parses_scope_and_appearance() {
        let cli = Cli::try_parse_from([
            "workmux",
            "sidebar",
            "--session",
            "on",
            "--position",
            "top",
            "--height",
            "10%",
        ])
        .unwrap();

        match cli.command {
            Commands::Sidebar {
                session: true,
                action: Some(SidebarAction::On { appearance }),
                ..
            } => {
                assert_eq!(appearance.position, Some(SidebarPosition::Top));
                assert_eq!(
                    appearance.height,
                    Some(crate::config::SidebarHeight::Percent(10))
                );
            }
            _ => panic!("expected session-scoped sidebar on command"),
        }
    }

    #[test]
    fn sidebar_off_parses_global_and_session_scopes() {
        for args in [
            vec!["workmux", "sidebar", "off"],
            vec!["workmux", "sidebar", "--session", "off"],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(matches!(
                cli.command,
                Commands::Sidebar {
                    action: Some(SidebarAction::Off),
                    ..
                }
            ));
        }
    }

    #[test]
    fn sidebar_without_action_still_parses_as_toggle() {
        let cli = Cli::try_parse_from(["workmux", "sidebar", "--session"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Sidebar {
                session: true,
                action: None,
                ..
            }
        ));
    }

    #[test]
    fn sidebar_off_rejects_trailing_appearance_flags() {
        assert!(Cli::try_parse_from(["workmux", "sidebar", "off", "--width", "40"]).is_err());
    }

    #[test]
    fn sidebar_position_flag_rejects_unsupported_values() {
        let err = match Cli::try_parse_from(["workmux", "sidebar", "--position", "right"]) {
            Ok(_) => panic!("expected invalid position"),
            Err(err) => err,
        };

        assert_eq!(err.kind(), ErrorKind::InvalidValue);
        assert!(err.to_string().contains("left"));
        assert!(err.to_string().contains("top"));
    }

    #[test]
    fn prepare_zsh_base_renames_function_identifiers() {
        let input = concat!(
            "#compdef workmux\n",
            "_workmux() {\n",
            "  \":: :_workmux_commands\"\n",
            "}\n",
            "(( $+functions[_workmux_commands] )) ||\n",
            "_workmux_commands() {\n",
            "  _describe -t commands 'workmux commands' commands\n",
            "}\n",
            "\nif [ \"$funcstack[1]\" = \"_workmux\" ]; then\n",
            "    _workmux \"$@\"\n",
            "else\n",
            "    compdef _workmux workmux\n",
            "fi\n",
        );
        let result = prepare_zsh_base(input, "workmux");

        // Function identifiers are renamed
        assert!(result.contains("_workmux_base()"));
        assert!(result.contains("_workmux_base_commands"));
        assert!(!result.contains("_workmux()"));

        // Bare "workmux" in #compdef and _describe strings is preserved
        assert!(result.contains("#compdef workmux"));
        assert!(result.contains("'workmux commands'"));

        // funcstack block is stripped
        assert!(!result.contains("funcstack"));
        assert!(!result.contains("compdef _workmux_base"));
    }

    #[test]
    fn prepare_zsh_base_preserves_state_and_curcontext() {
        let input = concat!(
            "#compdef workmux\n",
            "_workmux() {\n",
            "  \"*::: :->workmux\"\n",
            "  curcontext=\"workmux-command-$line[1]:\"\n",
            "}\n",
            "\nif [ \"$funcstack[1]\" = \"_workmux\" ]; then\n",
            "    _workmux \"$@\"\n",
            "else\n",
            "    compdef _workmux workmux\n",
            "fi\n",
        );
        let result = prepare_zsh_base(input, "workmux");

        // State names and curcontext use bare "workmux" (no underscore), unchanged
        assert!(result.contains("->workmux"));
        assert!(result.contains("workmux-command-"));
    }

    #[test]
    fn prepare_zsh_base_tolerates_missing_funcstack_block() {
        let input = "_workmux() {\n  echo hello\n}\n";
        let result = prepare_zsh_base(input, "workmux");

        assert!(result.contains("_workmux_base()"));
        assert!(!result.contains("_workmux()"));
    }

    #[test]
    fn prepare_zsh_base_works_with_real_clap_output() {
        let mut cmd = Cli::command();
        let name = cmd.get_name().to_string();
        let mut buf = Vec::new();
        generate(Shell::Zsh, &mut cmd, &name, &mut buf);
        let base_script = String::from_utf8_lossy(&buf);

        let result = prepare_zsh_base(&base_script, &name);

        // Main function is renamed
        assert!(result.contains("_workmux_base()"));
        assert!(!result.contains("\n_workmux()"));

        // Helpers are renamed
        assert!(result.contains("_workmux_base_commands"));

        // #compdef header preserved
        assert!(result.starts_with("#compdef workmux\n"));

        // _describe strings preserved
        assert!(result.contains("'workmux commands'"));

        // funcstack block stripped
        assert!(!result.contains("funcstack"));
    }

    /// Helper: produce the full `workmux completions zsh` output
    /// (base post-processed by prepare_zsh_base + dynamic wrapper).
    fn generate_full_zsh_completions() -> String {
        let mut cmd = Cli::command();
        let name = cmd.get_name().to_string();
        let mut buf = Vec::new();
        generate(Shell::Zsh, &mut cmd, &name, &mut buf);
        let base_script = String::from_utf8_lossy(&buf);
        let base = prepare_zsh_base(&base_script, &name);
        let dynamic = include_str!("scripts/completions/zsh_dynamic.zsh");
        format!("{base}\n{dynamic}")
    }

    #[test]
    fn zsh_full_output_has_no_stale_workmux_functions() {
        let output = generate_full_zsh_completions();

        // The only _workmux() definition should be the dynamic wrapper.
        // There must be no clap-generated _workmux() left (it was renamed).
        let workmux_fn_count = output.matches("\n_workmux()").count();
        assert_eq!(
            workmux_fn_count, 1,
            "Expected exactly one _workmux() definition (the dynamic wrapper)"
        );

        // The wrapper must call _workmux_base, not itself
        let wrapper_section: &str = output
            .split("\n_workmux()")
            .nth(1)
            .expect("_workmux() not found");
        assert!(
            wrapper_section.contains("_workmux_base"),
            "Dynamic wrapper must delegate to _workmux_base"
        );
    }

    #[test]
    fn zsh_full_output_no_file_fallback_for_handle_commands() {
        let output = generate_full_zsh_completions();

        // The dynamic wrapper's case branches for handle commands should
        // call _workmux_handles, not _workmux_base (which has _default).
        // Extract the case block from the wrapper.
        let wrapper_start = output.find("\n_workmux()").expect("_workmux() not found");
        let wrapper = &output[wrapper_start..];

        // The handle commands should appear in the case pattern
        for cmd in ["open", "remove", "close", "merge", "rebase"] {
            assert!(wrapper.contains(cmd), "Wrapper should handle {cmd}");
        }
        assert!(
            wrapper.contains("_workmux_handles"),
            "Wrapper should call _workmux_handles for handle commands"
        );
        assert!(
            wrapper.contains("_workmux_git_branches"),
            "Wrapper should call _workmux_git_branches for add"
        );
    }

    #[test]
    fn zsh_full_output_autoload_and_eval_compatible() {
        let output = generate_full_zsh_completions();

        // Must start with #compdef for fpath autoloading
        assert!(
            output.starts_with("#compdef workmux\n"),
            "Must start with #compdef for fpath autoloading"
        );

        // Must have funcstack detection for autoload/eval compatibility
        assert!(
            output.contains(r#""$funcstack[1]" = "_workmux""#),
            "Must have funcstack check for autoload detection"
        );

        // Must have compdef registration for eval case
        assert!(
            output.contains("compdef _workmux workmux"),
            "Must register _workmux via compdef for eval case"
        );

        // Must NOT have compdef for _workmux_base (that was stripped)
        assert!(
            !output.contains("compdef _workmux_base"),
            "Must not register _workmux_base directly"
        );
    }

    #[test]
    fn bash_output_unaffected_by_zsh_postprocessing() {
        let mut cmd = Cli::command();
        let name = cmd.get_name().to_string();
        let mut buf = Vec::new();
        generate(Shell::Bash, &mut cmd, &name, &mut buf);
        let base_script = String::from_utf8_lossy(&buf);
        let dynamic = include_str!("scripts/completions/bash_dynamic.bash");
        let output = format!("{base_script}{dynamic}");

        // Bash uses _workmux directly (no _base rename)
        assert!(output.contains("_workmux()"));
        assert!(!output.contains("_workmux_base"));

        // Dynamic wrapper registered
        assert!(output.contains("complete -F _workmux_dynamic"));
    }

    #[test]
    fn fish_output_unaffected_by_zsh_postprocessing() {
        let mut cmd = Cli::command();
        let name = cmd.get_name().to_string();
        let mut buf = Vec::new();
        generate(Shell::Fish, &mut cmd, &name, &mut buf);
        let base_script = String::from_utf8_lossy(&buf);
        let dynamic = include_str!("scripts/completions/fish_dynamic.fish");
        let output = format!("{base_script}{dynamic}");

        // Fish uses workmux directly (no _base rename)
        assert!(output.contains("__fish_workmux"));
        assert!(!output.contains("workmux_base"));

        // Dynamic completions registered
        assert!(output.contains("__workmux_handles"));
        assert!(output.contains("__workmux_git_branches"));
    }

    #[test]
    fn nushell_output_attaches_dynamic_completers() {
        let mut cmd = Cli::command();
        let mut buf = Vec::new();
        generate(
            clap_complete_nushell::Nushell,
            &mut cmd,
            "workmux",
            &mut buf,
        );
        let output = prepare_nushell(&String::from_utf8_lossy(&buf));

        // Completers are defined inside the module so the externs can see them.
        let module_start = output.find("module completions {").unwrap();
        let def = output.find(r#"def "nu-complete workmux handles""#).unwrap();
        assert!(module_start < def);

        let extern_body = |name: &str| {
            let start = output
                .find(&format!("export extern \"workmux {name}\" ["))
                .unwrap_or_else(|| panic!("extern for {name} not found"));
            let end = start + output[start..].find("\n  ]").unwrap();
            &output[start..end]
        };
        for (name, completer) in [
            ("open", "handles"),
            ("merge", "handles"),
            ("send", "agent-targets"),
            ("run", "agent-targets"),
            ("add", "git-branches"),
        ] {
            let tag = format!(r#"@"nu-complete workmux {completer}""#);
            assert!(
                extern_body(name).contains(&tag),
                "{name} should use {completer}"
            );
        }
        assert!(extern_body("merge").contains(r#"--into: string@"nu-complete workmux handles""#));
        assert!(
            extern_body("add").contains(r#"--base: string@"nu-complete workmux git-branches""#)
        );

        // Only the first positional gets a completer; free text stays plain.
        assert!(extern_body("send").contains("text?: string "));
        assert!(extern_body("run").contains("...command: string "));
    }
}
