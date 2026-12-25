use std::path::PathBuf;

use crate::cli::{CliMuxMode, GitBranchParser, WorktreeHandleParser};
use crate::config::MuxMode;
use crate::prompt::Prompt;
use crate::workflow::pr::{Forge, PrReference};
use crate::workflow::prompt_loader::{PromptLoadArgs, load_prompt};

// The structs without a doc comment here get their help from the subcommand
// in cli.rs; clap would show a doc comment on the struct instead.
#[derive(clap::Args, Debug)]
pub struct AddArgs {
    /// Name of the branch (creates if it doesn't exist) or remote ref (e.g., origin/feature).
    /// When used with --pr, this becomes the custom local branch name.
    #[arg(required_unless_present_any = ["pr", "auto_name"], value_parser = GitBranchParser::new())]
    pub branch_name: Option<String>,

    /// Pull/merge request number or full GitHub/GitLab URL to checkout
    #[arg(long, conflicts_with_all = ["base", "auto_name"], value_name = "NUMBER|URL")]
    pub pr: Option<PrReference>,

    /// Forge for numeric --pr references (auto-detects gitlab.com; otherwise GitHub)
    #[arg(long, value_enum, requires = "pr")]
    pub forge: Option<Forge>,

    /// Generate branch name from prompt using LLM
    #[arg(short = 'A', long = "auto-name", conflicts_with = "pr")]
    pub auto_name: bool,

    /// Base branch/commit/tag to branch from (overrides config base_branch; config may use "auto"; defaults to current branch)
    #[arg(long)]
    pub base: Option<String>,

    /// Explicit name for the worktree directory and tmux window (overrides worktree_naming strategy and worktree_prefix)
    #[arg(long)]
    pub name: Option<String>,

    /// Explicit name for the workmux-managed tmux target
    #[arg(long = "target-name")]
    pub target_name: Option<String>,

    /// Parent tmux session for window-mode targets
    #[arg(long = "parent-session")]
    pub parent_session: Option<String>,

    #[command(flatten)]
    pub prompt: PromptArgs,

    #[command(flatten)]
    pub setup: SetupFlags,

    #[command(flatten)]
    pub rescue: RescueArgs,

    #[command(flatten)]
    pub multi: MultiArgs,

    #[command(flatten)]
    pub placement: PlacementArgs,

    /// Use a named pane layout from config instead of default panes
    #[arg(short = 'l', long, conflicts_with = "agent")]
    pub layout: Option<String>,

    /// Resume the agent's most recent conversation at the destination worktree path
    #[arg(short = 'c', long = "continue", conflicts_with = "fork")]
    pub continue_session: bool,

    /// Fork the last conversation from the current worktree into the new one.
    /// Specify a session ID to fork a specific conversation, or omit for most recent.
    #[arg(long, num_args = 0..=1, default_missing_value = "", require_equals = true)]
    pub fork: Option<String>,

    /// Block until the created tmux window is closed
    #[arg(short = 'W', long)]
    pub wait: bool,

    /// Override the multiplexer mode for this command only
    #[arg(long, value_enum)]
    pub mode: Option<CliMuxMode>,

    /// Create the window in its own tmux session (useful for session-per-project workflows)
    #[arg(short = 's', long, conflicts_with = "mode")]
    pub session: bool,

    /// Show what would be created without making persistent changes
    #[arg(long)]
    pub dry_run: bool,

    /// Create and provision the worktree without a multiplexer target
    #[arg(long)]
    pub headless: bool,

    /// Emit a machine-readable headless provisioning receipt
    #[arg(long, requires = "headless")]
    pub json: bool,

    /// Use an alternate config file for this invocation (still merges with global config)
    #[arg(long, value_hint = clap::ValueHint::FilePath)]
    pub config: Option<PathBuf>,
}

impl AddArgs {
    /// The multiplexer mode asked for on the command line, if any.
    pub fn mode_override(&self) -> Option<MuxMode> {
        self.mode
            .map(MuxMode::from)
            .or(self.session.then_some(MuxMode::Session))
    }
}

#[derive(clap::Args, Debug)]
pub struct MergeArgs {
    /// Worktree name or branch (defaults to current directory)
    #[arg(value_parser = WorktreeHandleParser::new())]
    pub name: Option<String>,

    /// The target branch to merge into (defaults to main_branch from config)
    #[arg(long, value_parser = GitBranchParser::new())]
    pub into: Option<String>,

    /// Ignore uncommitted and staged changes
    #[arg(long)]
    pub ignore_uncommitted: bool,

    /// Rebase the branch onto the main branch before merging (fast-forward)
    #[arg(long, group = "merge_strategy")]
    pub rebase: bool,

    /// Squash all commits from the branch into a single commit on the main branch
    #[arg(long, group = "merge_strategy")]
    pub squash: bool,

    /// Keep the worktree, window, and branch after merging (skip cleanup)
    #[arg(short = 'k', long)]
    pub keep: bool,

    /// Clean up the worktree, window, and branch after merging
    #[arg(long, conflicts_with = "keep")]
    pub cleanup: bool,

    /// Skip running pre-merge hooks
    #[arg(short = 'n', long)]
    pub no_verify: bool,

    /// Skip running all hooks (pre-merge and pre-remove)
    #[arg(long)]
    pub no_hooks: bool,

    /// Show a system notification on successful merge
    #[arg(long)]
    pub notification: bool,
}

#[derive(clap::Args, Debug)]
pub struct PromptArgs {
    /// Inline prompt text to store in the new worktree
    #[arg(short = 'p', long, conflicts_with_all = ["prompt_file", "prompt_editor"])]
    pub prompt: Option<String>,

    /// Path to a file whose contents should be used as the prompt
    #[arg(
        short = 'P',
        long = "prompt-file",
        conflicts_with_all = ["prompt", "prompt_editor"],
        value_hint = clap::ValueHint::FilePath
    )]
    pub prompt_file: Option<PathBuf>,

    /// Open $EDITOR to write the prompt
    #[arg(short = 'e', long = "prompt-editor", conflicts_with_all = ["prompt", "prompt_file"])]
    pub prompt_editor: bool,

    /// Write the prompt file without injecting it into agent commands.
    /// The prompt is written to .workmux/PROMPT-<branch>.md in the worktree,
    /// but no agent pane is required. Useful when your editor has an embedded
    /// agent that reads the prompt file directly.
    #[arg(long)]
    pub prompt_file_only: bool,
}

impl PromptArgs {
    pub fn has_any(&self) -> bool {
        self.prompt.is_some() || self.prompt_file.is_some() || self.prompt_editor
    }

    /// Load the prompt these options name, opening the editor if asked to.
    pub fn load(&self) -> anyhow::Result<Option<Prompt>> {
        load_prompt(&PromptLoadArgs {
            prompt_editor: self.prompt_editor,
            prompt_inline: self.prompt.as_deref(),
            prompt_file: self.prompt_file.as_ref(),
        })
    }
}

#[derive(clap::Args, Debug)]
pub struct SetupFlags {
    /// Skip running post-create hooks
    #[arg(short = 'H', long)]
    pub no_hooks: bool,

    /// Skip file copy/symlink operations
    #[arg(short = 'F', long)]
    pub no_file_ops: bool,

    /// Skip executing pane commands (panes open with plain shells)
    #[arg(short = 'C', long)]
    pub no_pane_cmds: bool,

    /// Create tmux window in the background (do not switch to it)
    #[arg(short = 'b', long = "background")]
    pub background: bool,

    /// Open existing worktree if it exists instead of failing (like tmux new -A)
    #[arg(short = 'o', long, conflicts_with = "with_changes")]
    pub open_if_exists: bool,

    /// Enable sandbox mode even when disabled in config
    #[arg(short = 'S', long)]
    pub sandbox: bool,
}

#[derive(clap::Args, Debug)]
pub struct MultiArgs {
    /// The agent(s) to use. Creates one worktree per agent if -n is not specified.
    #[arg(short = 'a', long)]
    pub agent: Vec<String>,

    /// Number of worktree instances to create.
    /// Can be used with zero or one --agent. Incompatible with --foreach.
    #[arg(
        short = 'n',
        long,
        value_parser = clap::value_parser!(u32).range(1..),
        conflicts_with = "foreach"
    )]
    pub count: Option<u32>,

    /// Generate multiple worktrees from a variable matrix.
    /// Format: "var1:valA,valB;var2:valX,valY". Lists must have equal length.
    /// Incompatible with --agent and --count.
    #[arg(long, conflicts_with_all = ["agent", "count"])]
    pub foreach: Option<String>,

    /// Template for branch names in multi-worktree modes.
    /// Variables: {{ base_name }}, {{ agent }}, {{ num }}, {{ foreach_vars }}.
    #[arg(
        long,
        default_value = r#"{{ base_name }}{% if agent %}-{{ agent | slugify }}{% endif %}{% for key in foreach_vars %}-{{ foreach_vars[key] | slugify }}{% endfor %}{% if num %}-{{ num }}{% endif %}"#
    )]
    pub branch_template: String,

    /// Maximum number of worktrees to run concurrently.
    /// When set, waits for a slot to open before creating new worktrees.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    pub max_concurrent: Option<u32>,
}

#[derive(clap::Args, Debug)]
pub struct RescueArgs {
    /// Move uncommitted changes from the current worktree to the new worktree
    #[arg(short = 'w', long, conflicts_with_all = ["count", "foreach"])]
    pub with_changes: bool,

    /// Interactively select which changes to move (only applies with --with-changes).
    /// `git stash --patch` cannot move untracked files, so it conflicts with -u.
    #[arg(long, requires = "with_changes", conflicts_with = "include_untracked")]
    pub patch: bool,

    /// Also move untracked files (only applies with --with-changes)
    #[arg(short = 'u', long, requires = "with_changes")]
    pub include_untracked: bool,
}

#[derive(clap::Args, Debug, Default)]
pub struct PlacementArgs {
    /// Create the agent on a configured remote (default: the `placement` remote,
    /// or the only configured remote)
    #[arg(long, value_name = "REMOTE", num_args = 0..=1, conflicts_with = "local")]
    pub remote: Option<Option<String>>,

    /// Create the agent locally, overriding a remote `placement`
    #[arg(long)]
    pub local: bool,
}

impl PlacementArgs {
    pub fn is_set(&self) -> bool {
        self.remote.is_some() || self.local
    }

    pub fn remote_flag(&self) -> Option<Option<&str>> {
        self.remote.as_ref().map(|name| name.as_deref())
    }
}
