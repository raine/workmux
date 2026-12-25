//! Command wrapping for Lima backend.

use anyhow::Result;
use std::path::Path;

use crate::sandbox::wrap_for_container;

/// Wrap a command to run inside a Lima VM via the sandbox supervisor.
///
/// Generates a `workmux sandbox run` command that manages the VM lifecycle,
/// starts an RPC server, and executes the agent command inside the VM.
///
/// The supervisor handles:
/// - Ensuring the VM is running
/// - Starting the TCP RPC server
/// - Passing sandbox env vars (WM_SANDBOX_GUEST, WM_RPC_HOST, WM_RPC_PORT, WM_RPC_TOKEN)
/// - Setting the working directory via `limactl shell --workdir`
/// - Running the command via `limactl shell`
///
/// `working_dir` is the working directory inside the VM. The supervisor
/// resolves the VM name and env passthrough itself.
/// It also wraps the command in `sh -lc`, because limactl/SSH flattens
/// separate arguments, so the command is passed as a single quoted one.
pub fn wrap_for_lima(command: &str, working_dir: &Path) -> Result<String> {
    wrap_for_container(command, None, working_dir, working_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wrap_generates_supervisor_command() {
        let result = wrap_for_lima("claude", Path::new("/Users/test/project")).unwrap();

        assert!(result.starts_with(" workmux sandbox run"));
        assert!(result.contains("/Users/test/project"));
        // Command is passed as a single quoted arg (no sh -lc at this level)
        assert!(result.contains("-- 'claude'"));
    }

    #[test]
    fn test_wrap_strips_leading_space() {
        // Agent commands can start with a history-prevention space.
        let result =
            wrap_for_lima(" claude -- \"$(cat PROMPT.md)\"", Path::new("/tmp/wt")).unwrap();

        // Leading space should be stripped
        assert!(result.contains("-- 'claude -- \"$(cat PROMPT.md)\"'"));
    }

    #[test]
    fn test_wrap_with_spaces_in_path() {
        let result = wrap_for_lima("claude", Path::new("/Users/test user/my project")).unwrap();

        assert!(result.contains("test user/my project"));
        // Path should be in single quotes
        assert!(result.contains("'/Users/test user/my project'"));
    }

    #[test]
    fn test_wrap_with_complex_command() {
        let result = wrap_for_lima(
            "claude --dangerously-skip-permissions -- \"$(cat .workmux/prompts/PROMPT.md)\"",
            Path::new("/tmp/wt"),
        )
        .unwrap();

        // Command passed as single quoted arg
        assert!(!result.contains("sh -lc"));
        assert!(result.contains("claude"));
        assert!(result.contains("dangerously-skip-permissions"));
    }

    #[test]
    fn test_wrap_escapes_single_quotes_in_command() {
        let result = wrap_for_lima("echo 'hello world'", Path::new("/tmp/wt")).unwrap();

        // Single quotes in the command should be escaped
        assert!(result.contains("echo '\\''hello world'\\''"));
    }
}
