//! Tmux hook installation and removal for sidebar lifecycle events.

use anyhow::{Result, anyhow};

use crate::shell::shell_quote;

use super::super::host::TmuxHost;

/// What a sidebar hook does when it fires.
#[derive(Clone, Copy)]
enum HookAction {
    /// Give a new window a sidebar.
    Sync,
    /// Reflow only the window named by the hook. A terminal resize emits one
    /// window-resized event per affected window, so reflowing every window for
    /// every event multiplies the work quadratically.
    Reflow,
    /// Signal the daemon that windows, sessions or panes changed.
    Dirty,
    /// Reflow the window that lost a pane, then signal the daemon.
    ReflowAndDirty,
}

impl HookAction {
    fn command(self, exe_arg: &str) -> String {
        match self {
            Self::Sync => {
                run_shell_hook(&format!("{exe_arg} _sidebar-sync --window #{{window_id}}"))
            }
            Self::Reflow => run_shell_hook(&format!(
                "{exe_arg} _sidebar-reflow --window #{{window_id}}"
            )),
            Self::Dirty => "run-shell -b 'kill -USR1 $(tmux show-option -gqv @workmux_sidebar_daemon_pid) 2>/dev/null || true'".to_string(),
            Self::ReflowAndDirty => after_kill_pane_hook_command(exe_arg),
        }
    }
}

/// Every hook the sidebar installs, and removes when it stops.
const HOOKS: &[(&str, HookAction)] = &[
    ("after-new-window[99]", HookAction::Sync),
    ("after-new-session[99]", HookAction::Sync),
    ("window-resized[99]", HookAction::Reflow),
    ("after-select-window[98]", HookAction::Dirty),
    ("window-pane-changed[98]", HookAction::Dirty),
    ("client-session-changed[98]", HookAction::Dirty),
    ("after-kill-pane[98]", HookAction::ReflowAndDirty),
    // Shell exits do not fire after-kill-pane. Wake the daemon so a lone
    // sidebar can exit without waiting for the periodic tmux observation.
    ("pane-exited[98]", HookAction::Dirty),
];

/// Install tmux hooks so new windows automatically get a sidebar.
pub(crate) fn install_hooks(tmux: &TmuxHost) -> Result<()> {
    let exe = std::env::current_exe()?;
    let exe_str = exe.to_str().ok_or_else(|| anyhow!("exe path not UTF-8"))?;
    let exe_arg = shell_quote(exe_str);

    let hooks: Vec<(&str, String)> = HOOKS
        .iter()
        .map(|(hook, action)| (*hook, action.command(&exe_arg)))
        .collect();
    tmux.cmd().args(&hook_install_args(&hooks)).run()?;

    Ok(())
}

fn hook_install_args<'a>(hooks: &'a [(&str, String)]) -> Vec<&'a str> {
    let mut args = Vec::with_capacity(hooks.len() * 5);
    for (index, (hook, command)) in hooks.iter().enumerate() {
        if index > 0 {
            args.push(";");
        }
        args.extend_from_slice(&["set-hook", "-g", hook, command]);
    }
    args
}

fn run_shell_hook(command: &str) -> String {
    format!("run-shell -b {}", tmux_double_quote(command))
}

fn after_kill_pane_hook_command(exe_arg: &str) -> String {
    run_shell_hook(&format!(
        "{exe_arg} _sidebar-reflow --window #{{window_id}}; kill -USR1 $(tmux show-option -gqv @workmux_sidebar_daemon_pid) 2>/dev/null || true"
    ))
}

fn tmux_double_quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Remove tmux hooks.
pub(crate) fn remove_hooks(tmux: &TmuxHost) {
    for (hook, _) in HOOKS {
        let _ = tmux.cmd().args(&["set-hook", "-gu", hook]).run();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_shell_hook_preserves_shell_quoted_executable() {
        let exe_arg = shell_quote("/tmp/work mux/workmux");
        let command = run_shell_hook(&format!(
            "{exe_arg} _sidebar-reflow --window #{{window_id}}"
        ));

        assert_eq!(
            command,
            "run-shell -b \"'/tmp/work mux/workmux' _sidebar-reflow --window #{window_id}\""
        );
    }

    #[test]
    fn run_shell_hook_escapes_tmux_double_quotes() {
        let command = run_shell_hook("printf \"ok\"");

        assert_eq!(command, "run-shell -b \"printf \\\"ok\\\"\"");
    }

    #[test]
    fn after_kill_pane_hook_reflows_affected_window() {
        let exe_arg = shell_quote("/tmp/work mux/workmux");
        let command = after_kill_pane_hook_command(&exe_arg);

        assert!(command.contains("_sidebar-reflow --window #{window_id}"));
        assert!(!command.contains("_sidebar-reflow-all --exclude"));
    }

    #[test]
    fn install_args_separate_hook_commands() {
        let hooks = [("first", "one".to_string()), ("second", "two".to_string())];
        let args = hook_install_args(&hooks);

        assert_eq!(
            args,
            vec![
                "set-hook", "-g", "first", "one", ";", "set-hook", "-g", "second", "two"
            ]
        );
    }
}
