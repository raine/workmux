//! Toolchain detection and command wrapping for Nix/Devbox/devenv environments.

use std::path::Path;

use crate::config::ToolchainMode;

/// Detected toolchain type in a project directory.
#[derive(Debug, Clone, PartialEq)]
pub enum DetectedToolchain {
    Devbox,
    Devenv,
    Flake,
    None,
}

/// Whether `dir`, or a parent up to the enclosing git checkout root, holds a
/// devenv.nix. devenv itself looks in parent directories, so the agent's
/// working directory may be below the project (e.g. a monorepo subdirectory).
fn has_devenv_nix(dir: &Path) -> bool {
    for candidate in dir.ancestors() {
        if candidate.join("devenv.nix").exists() {
            return true;
        }
        if candidate.join(".git").exists() {
            return false;
        }
    }
    false
}

/// Detect which toolchain config file exists in the given directory.
/// Priority: devbox.json, then devenv.nix, then flake.nix.
pub fn detect_toolchain(dir: &Path) -> DetectedToolchain {
    if dir.join("devbox.json").exists() {
        DetectedToolchain::Devbox
    } else if has_devenv_nix(dir) {
        DetectedToolchain::Devenv
    } else if dir.join("flake.nix").exists() {
        DetectedToolchain::Flake
    } else {
        DetectedToolchain::None
    }
}

/// Resolve the effective toolchain based on config mode and detection.
pub fn resolve_toolchain(mode: &ToolchainMode, dir: &Path) -> DetectedToolchain {
    match mode {
        ToolchainMode::Off => DetectedToolchain::None,
        ToolchainMode::Devbox => DetectedToolchain::Devbox,
        ToolchainMode::Devenv => DetectedToolchain::Devenv,
        ToolchainMode::Flake => DetectedToolchain::Flake,
        ToolchainMode::Auto => detect_toolchain(dir),
    }
}

use crate::shell::shell_escape;

/// Shell prelude shared by the devenv wrappers. Saves the working directory in
/// `_WM_CWD` and finds the devenv project root in `_WM_ROOT`: the nearest
/// directory with a devenv.nix, searching upwards until the git checkout root
/// (same bounds as `has_devenv_nix`), falling back to the working directory.
const DEVENV_ROOT_LOOKUP: &str = concat!(
    "_WM_CWD=\"$PWD\"; ",
    "_WM_ROOT=\"$PWD\"; ",
    "while [ ! -f \"$_WM_ROOT/devenv.nix\" ] && [ ! -e \"$_WM_ROOT/.git\" ] && [ \"$_WM_ROOT\" != / ]; ",
    "do _WM_ROOT=$(dirname \"$_WM_ROOT\"); done; ",
    "[ -f \"$_WM_ROOT/devenv.nix\" ] || _WM_ROOT=\"$_WM_CWD\"; ",
);

/// Keeps devenv's per-project `.devenv` state out of the host-visible
/// worktree. The VM mounts the repo from the host, so a shared `.devenv`
/// would hold Linux state next to the host's own (devenv cannot relocate it).
/// A VM-local directory, keyed by the project path, is bind-mounted over it.
/// The mount is re-created on every session since it does not survive a reboot.
const DEVENV_STATE_ISOLATION: &str = concat!(
    "if [ -f \"$_WM_ROOT/devenv.nix\" ]; then ",
    "_WM_HASH=$(printf %s \"$_WM_ROOT\" | (md5sum 2>/dev/null || md5 -q) | cut -d\" \" -f1); ",
    "_WM_STATE=\"${XDG_CACHE_HOME:-$HOME/.cache}/workmux/devenv/$_WM_HASH\"; ",
    "mkdir -p \"$_WM_STATE\" \"$_WM_ROOT/.devenv\" && ",
    "{ mountpoint -q \"$_WM_ROOT/.devenv\" || sudo mount --bind \"$_WM_STATE\" \"$_WM_ROOT/.devenv\"; } || ",
    "{ echo \"workmux: failed to isolate $_WM_ROOT/.devenv from the host\" >&2; exit 1; }; ",
    "fi; ",
);

/// Return a shell script that sets up the toolchain environment and executes
/// arguments passed to it via positional parameters (`"$@"`).
///
/// Unlike `wrap_command`, this does NOT embed the user command in the script
/// string. Instead, the command and arguments are passed as argv to bash,
/// which forwards them via `exec "$@"`. This eliminates shell injection risk
/// from command arguments.
///
/// Returns `None` if no toolchain wrapping is needed.
///
/// Usage: `Command::new("bash").args(["-c", &script, "--", command]).args(args)`
pub fn toolchain_wrapper_script(toolchain: &DetectedToolchain) -> Option<String> {
    match toolchain {
        DetectedToolchain::Devbox => Some(
            concat!(
                "_WM_CWD=\"$PWD\"; ",
                "_WM_HASH=$(cat devbox.json devbox.lock 2>/dev/null | (md5sum 2>/dev/null || md5 -q) | cut -d\" \" -f1); ",
                "_WM_CACHE=\"${XDG_CACHE_HOME:-$HOME/.cache}/workmux/devbox/$_WM_HASH\"; ",
                "if [ ! -f \"$_WM_CACHE/devbox.json\" ]; then ",
                "mkdir -p \"$_WM_CACHE\" && ",
                "cp devbox.json \"$_WM_CACHE/\" && ",
                "{ [ ! -f devbox.lock ] || cp devbox.lock \"$_WM_CACHE/\"; }; ",
                "fi; ",
                "export _WM_CWD; ",
                "devbox run -c \"$_WM_CACHE\" -- bash -c 'cd \"$_WM_CWD\" && exec \"$@\"' -- \"$@\""
            )
            .to_string(),
        ),
        // `_` (not `--`) is bash's $0: devenv forwards everything after the
        // command literally, so no second `--` has to survive its parser.
        // Runs on the host, where `.devenv` is the host's own state (same
        // architecture and store as the user's direnv), so it is not isolated.
        DetectedToolchain::Devenv => Some(format!(
            "{DEVENV_ROOT_LOOKUP}export _WM_CWD; cd \"$_WM_ROOT\" && DEVENV_TUI=false devenv shell -- bash -c 'cd \"$_WM_CWD\" && exec \"$@\"' _ \"$@\""
        )),
        DetectedToolchain::Flake => {
            Some("nix develop --command bash -c 'exec \"$@\"' -- \"$@\"".to_string())
        }
        DetectedToolchain::None => None,
    }
}

/// Wrap a command string to run inside the appropriate toolchain environment.
/// Returns the original command unchanged if no toolchain is active.
///
/// NOTE: This function is used for the agent startup command (sandbox_run.rs),
/// NOT for host-exec. Host-exec uses `toolchain_wrapper_script` which avoids
/// shell string construction for security.
///
/// For Devbox, generates a shell wrapper that:
/// 1. Hashes devbox.json + devbox.lock to compute a content-addressable cache key
/// 2. Creates a shared cache directory inside the VM (~/.cache/workmux/devbox/<hash>/)
/// 3. Copies config files there if not already present
/// 4. Runs `devbox run -c <cache-dir>` so all worktrees with the same config share
///    one .devbox/ environment, avoiding expensive re-initialization per worktree
///
/// For devenv, the wrapper bind-mounts a VM-local directory over the project's
/// `.devenv` (see `DEVENV_STATE_ISOLATION`) and runs `devenv shell` from the
/// project root. State is per project path, not shared across worktrees:
/// devenv bakes the project root into its environment.
pub fn wrap_command(command: &str, toolchain: &DetectedToolchain) -> String {
    match toolchain {
        DetectedToolchain::Devbox => {
            let escaped = shell_escape(command);
            // Shell wrapper that bootstraps a content-addressable devbox cache.
            // The hash is computed at runtime inside the VM from the mounted
            // devbox.json + devbox.lock, so config changes automatically create
            // a new cache entry.
            //
            // The command is passed as a single string (not via bash -c) because
            // devbox internally joins all args with spaces before passing to
            // `sh -c`, which breaks multi-word bash -c arguments. Passing a
            // single string preserves the quoting and ensures cd runs before
            // any command substitutions like $(cat ...).
            format!(
                concat!(
                    "_WM_CWD=\"$PWD\"; ",
                    "_WM_HASH=$(cat devbox.json devbox.lock 2>/dev/null | (md5sum 2>/dev/null || md5 -q) | cut -d\" \" -f1); ",
                    "_WM_CACHE=\"${{XDG_CACHE_HOME:-$HOME/.cache}}/workmux/devbox/$_WM_HASH\"; ",
                    "if [ ! -f \"$_WM_CACHE/devbox.json\" ]; then ",
                    "mkdir -p \"$_WM_CACHE\" && ",
                    "cp devbox.json \"$_WM_CACHE/\" && ",
                    "{{ [ ! -f devbox.lock ] || cp devbox.lock \"$_WM_CACHE/\"; }}; ",
                    "fi; ",
                    "export _WM_CWD; ",
                    "devbox run -c \"$_WM_CACHE\" -- 'cd \"$_WM_CWD\" && {}'"
                ),
                escaped
            )
        }
        DetectedToolchain::Devenv => {
            let escaped = shell_escape(command);
            // DEVENV_TUI=false: devenv enables its TUI on a terminal, which
            // would draw over (and swallow input for) the agent. An env var
            // rather than --no-tui so older devenv versions ignore it.
            // devenv runs from the project root, then the command runs from
            // the original working directory.
            format!(
                "{DEVENV_ROOT_LOOKUP}{DEVENV_STATE_ISOLATION}export _WM_CWD; cd \"$_WM_ROOT\" && DEVENV_TUI=false devenv shell -- bash -c 'cd \"$_WM_CWD\" && {escaped}'"
            )
        }
        DetectedToolchain::Flake => {
            let escaped = shell_escape(command);
            format!("nix develop --command bash -c '{}'", escaped)
        }
        DetectedToolchain::None => command.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_detect_devbox() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("devbox.json"), "{}").unwrap();
        assert_eq!(detect_toolchain(dir.path()), DetectedToolchain::Devbox);
    }

    #[test]
    fn test_detect_flake() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("flake.nix"), "{}").unwrap();
        assert_eq!(detect_toolchain(dir.path()), DetectedToolchain::Flake);
    }

    #[test]
    fn test_detect_none() {
        let dir = TempDir::new().unwrap();
        assert_eq!(detect_toolchain(dir.path()), DetectedToolchain::None);
    }

    #[test]
    fn test_devbox_priority_over_flake() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("devbox.json"), "{}").unwrap();
        std::fs::write(dir.path().join("flake.nix"), "{}").unwrap();
        assert_eq!(detect_toolchain(dir.path()), DetectedToolchain::Devbox);
    }

    #[test]
    fn test_resolve_off_ignores_files() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("devbox.json"), "{}").unwrap();
        assert_eq!(
            resolve_toolchain(&ToolchainMode::Off, dir.path()),
            DetectedToolchain::None
        );
    }

    #[test]
    fn test_resolve_forced_devbox() {
        let dir = TempDir::new().unwrap();
        assert_eq!(
            resolve_toolchain(&ToolchainMode::Devbox, dir.path()),
            DetectedToolchain::Devbox
        );
    }

    #[test]
    fn test_resolve_forced_flake() {
        let dir = TempDir::new().unwrap();
        assert_eq!(
            resolve_toolchain(&ToolchainMode::Flake, dir.path()),
            DetectedToolchain::Flake
        );
    }

    #[test]
    fn test_resolve_auto_delegates_to_detect() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("flake.nix"), "{}").unwrap();
        assert_eq!(
            resolve_toolchain(&ToolchainMode::Auto, dir.path()),
            DetectedToolchain::Flake
        );
    }

    #[test]
    fn test_wrap_devbox_uses_cache() {
        let wrapped = wrap_command("claude --help", &DetectedToolchain::Devbox);
        // Should save working directory and restore it inside devbox
        assert!(wrapped.contains("_WM_CWD=\"$PWD\""));
        assert!(wrapped.contains("export _WM_CWD"));
        assert!(wrapped.contains("cd \"$_WM_CWD\""));
        // Should hash config files for cache key (portable: md5sum || md5)
        assert!(wrapped.contains("md5sum"));
        assert!(wrapped.contains("md5 -q"));
        assert!(wrapped.contains("devbox.json"));
        assert!(wrapped.contains("devbox.lock"));
        // Should use shared cache dir with XDG support
        assert!(wrapped.contains("XDG_CACHE_HOME:-$HOME/.cache}"));
        // Should copy config to cache
        assert!(wrapped.contains("cp devbox.json"));
        // Should use -c flag pointing to cache
        assert!(wrapped.contains("devbox run -c"));
        // Should contain the escaped command
        assert!(wrapped.contains("claude --help"));
    }

    #[test]
    fn test_wrap_devbox_escapes_quotes() {
        let wrapped = wrap_command("echo 'hello'", &DetectedToolchain::Devbox);
        assert!(wrapped.contains(r"echo '\''hello'\''"));
    }

    #[test]
    fn test_wrap_flake() {
        assert_eq!(
            wrap_command("claude --help", &DetectedToolchain::Flake),
            "nix develop --command bash -c 'claude --help'"
        );
    }

    #[test]
    fn test_wrap_flake_escapes_single_quotes() {
        let cmd = "echo 'hello world'";
        let wrapped = wrap_command(cmd, &DetectedToolchain::Flake);
        assert_eq!(
            wrapped,
            r#"nix develop --command bash -c 'echo '\''hello world'\'''"#
        );
    }

    #[test]
    fn test_wrap_none_passthrough() {
        assert_eq!(
            wrap_command("claude --help", &DetectedToolchain::None),
            "claude --help"
        );
    }

    // ── toolchain_wrapper_script tests ──────────────────────────────────

    #[test]
    fn test_wrapper_script_none_returns_none() {
        assert!(toolchain_wrapper_script(&DetectedToolchain::None).is_none());
    }

    #[test]
    fn test_wrapper_script_flake_uses_exec_at() {
        let script = toolchain_wrapper_script(&DetectedToolchain::Flake).unwrap();
        // Must use exec "$@" pattern, not embed any user command
        assert!(script.contains(r#"exec "$@"'"#));
        assert!(script.starts_with("nix develop --command bash -c"));
    }

    #[test]
    fn test_wrapper_script_devbox_uses_exec_at() {
        let script = toolchain_wrapper_script(&DetectedToolchain::Devbox).unwrap();
        // Must use exec "$@" pattern
        assert!(script.contains(r#"exec "$@"'"#));
        // Must have the devbox cache logic
        assert!(script.contains("devbox run -c"));
        assert!(script.contains("_WM_CACHE"));
    }

    #[test]
    fn test_wrapper_script_does_not_contain_user_input() {
        // The wrapper script must be a static template with no user data embedded
        let script = toolchain_wrapper_script(&DetectedToolchain::Devbox).unwrap();
        // Should not contain any command-specific content
        assert!(!script.contains("cargo"));
        assert!(!script.contains("just"));
    }

    // ── devenv tests ────────────────────────────────────────────────────

    #[test]
    fn test_detect_devenv() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("devenv.nix"), "{}").unwrap();
        assert_eq!(detect_toolchain(dir.path()), DetectedToolchain::Devenv);
    }

    #[test]
    fn test_detect_devenv_in_parent_directory() {
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("project/web");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(dir.path().join("project/devenv.nix"), "{}").unwrap();
        assert_eq!(detect_toolchain(&sub), DetectedToolchain::Devenv);
    }

    #[test]
    fn test_detect_devenv_search_stops_at_git_root() {
        let dir = TempDir::new().unwrap();
        let repo = dir.path().join("repo");
        let sub = repo.join("sub");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        // devenv.nix outside the checkout must not be picked up
        std::fs::write(dir.path().join("devenv.nix"), "{}").unwrap();
        assert_eq!(detect_toolchain(&sub), DetectedToolchain::None);
    }

    #[test]
    fn test_detect_devenv_at_git_root() {
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        // Linked worktrees have a .git file, not a directory
        std::fs::write(dir.path().join(".git"), "gitdir: elsewhere").unwrap();
        std::fs::write(dir.path().join("devenv.nix"), "{}").unwrap();
        assert_eq!(detect_toolchain(&sub), DetectedToolchain::Devenv);
    }

    #[test]
    fn test_priority_devbox_then_devenv_then_flake() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("flake.nix"), "{}").unwrap();
        std::fs::write(dir.path().join("devenv.nix"), "{}").unwrap();
        assert_eq!(detect_toolchain(dir.path()), DetectedToolchain::Devenv);
        std::fs::write(dir.path().join("devbox.json"), "{}").unwrap();
        assert_eq!(detect_toolchain(dir.path()), DetectedToolchain::Devbox);
    }

    #[test]
    fn test_resolve_forced_devenv() {
        let dir = TempDir::new().unwrap();
        assert_eq!(
            resolve_toolchain(&ToolchainMode::Devenv, dir.path()),
            DetectedToolchain::Devenv
        );
    }

    #[test]
    fn test_wrap_devenv() {
        let wrapped = wrap_command("claude --help", &DetectedToolchain::Devenv);
        // TUI must be off so it doesn't fight the agent for the terminal
        assert!(wrapped.contains("DEVENV_TUI=false devenv shell -- bash -c"));
        // devenv runs from the project root, the command from the original cwd
        assert!(wrapped.contains("cd \"$_WM_ROOT\""));
        assert!(wrapped.contains("cd \"$_WM_CWD\" && claude --help'"));
        // .devenv state is isolated from the host-visible worktree
        assert!(wrapped.contains("mount --bind"));
        assert!(wrapped.contains("workmux/devenv/$_WM_HASH"));
    }

    #[test]
    fn test_wrap_devenv_escapes_quotes() {
        let wrapped = wrap_command("echo 'hello'", &DetectedToolchain::Devenv);
        assert!(wrapped.contains(r"echo '\''hello'\''"));
    }

    #[test]
    fn test_wrapper_script_devenv_uses_exec_at() {
        let script = toolchain_wrapper_script(&DetectedToolchain::Devenv).unwrap();
        assert!(script.contains(r#"exec "$@"'"#));
        assert!(script.contains("DEVENV_TUI=false devenv shell --"));
        // Host-side `.devenv` is the host's own state: never bind-mounted
        assert!(!script.contains("mount"));
    }

    #[test]
    fn test_wrapper_script_devenv_does_not_contain_user_input() {
        let script = toolchain_wrapper_script(&DetectedToolchain::Devenv).unwrap();
        assert!(!script.contains("cargo"));
        assert!(!script.contains("just"));
    }

    // Behavioral tests: run the generated shell against fake binaries so the
    // quoting, directory handling and failure paths are exercised for real.

    struct ShellSandbox {
        _tmp: TempDir,
        /// Canonicalized so it compares equal to `$PWD` on macOS (/var -> /private/var)
        root: std::path::PathBuf,
        bin: std::path::PathBuf,
        cache: std::path::PathBuf,
    }

    impl ShellSandbox {
        /// Layout: `<root>/repo/{.git/, devenv.nix, web/}` plus fake binaries.
        /// The fake `devenv` mimics `devenv shell -- <cmd> <args...>`.
        fn new(mountpoint_ok: bool, sudo_ok: bool) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let tmp = TempDir::new().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            std::fs::create_dir_all(root.join("repo/.git")).unwrap();
            std::fs::create_dir_all(root.join("repo/web")).unwrap();
            std::fs::write(root.join("repo/devenv.nix"), "{}").unwrap();
            let bin = root.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let scripts = [
                (
                    "devenv",
                    "#!/bin/sh\n[ \"$1\" = shell ] && shift\n[ \"$1\" = -- ] && shift\nexec \"$@\"\n"
                        .to_string(),
                ),
                (
                    "mountpoint",
                    format!("#!/bin/sh\nexit {}\n", if mountpoint_ok { 0 } else { 1 }),
                ),
                (
                    "sudo",
                    format!("#!/bin/sh\nexit {}\n", if sudo_ok { 0 } else { 1 }),
                ),
            ];
            for (name, body) in scripts {
                let path = bin.join(name);
                std::fs::write(&path, body).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let cache = root.join("cache");
            Self {
                _tmp: tmp,
                root,
                bin,
                cache,
            }
        }

        fn run(&self, script: &str, args: &[&str], cwd: &str) -> std::process::Output {
            let path = format!("{}:{}", self.bin.display(), std::env::var("PATH").unwrap());
            std::process::Command::new("bash")
                .arg("-c")
                .arg(script)
                .arg("--")
                .args(args)
                .current_dir(self.root.join(cwd))
                .env("PATH", path)
                .env("XDG_CACHE_HOME", &self.cache)
                .output()
                .unwrap()
        }
    }

    #[test]
    fn test_devenv_root_lookup_finds_parent_and_falls_back() {
        let sb = ShellSandbox::new(true, true);
        let script = format!("{DEVENV_ROOT_LOOKUP}printf '%s|%s' \"$_WM_ROOT\" \"$_WM_CWD\"");
        let out = sb.run(&script, &[], "repo/web");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!(
                "{}|{}",
                sb.root.join("repo").display(),
                sb.root.join("repo/web").display()
            )
        );

        // No devenv.nix up to the git root: fall back to the working directory
        std::fs::remove_file(sb.root.join("repo/devenv.nix")).unwrap();
        let out = sb.run(&script, &[], "repo/web");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!(
                "{}|{}",
                sb.root.join("repo/web").display(),
                sb.root.join("repo/web").display()
            )
        );
    }

    #[test]
    fn test_wrapper_script_devenv_runs_command_from_original_cwd() {
        let sb = ShellSandbox::new(true, true);
        let script = toolchain_wrapper_script(&DetectedToolchain::Devenv).unwrap();
        // Arguments with spaces, a leading option-like word and the first
        // argument must all arrive intact; the cwd must be restored.
        let out = sb.run(
            &script,
            &[
                "sh",
                "-c",
                "printf '%s|%s|%s|%s' \"$PWD\" \"$DEVENV_TUI\" \"$1\" \"$2\"",
                "x",
                "a b",
                "--flag",
            ],
            "repo/web",
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("{}|false|a b|--flag", sb.root.join("repo/web").display())
        );
    }

    #[test]
    fn test_wrap_command_devenv_runs_user_command() {
        let sb = ShellSandbox::new(true, true);
        let user_cmd = "printf '%s|%s\\n' \"$PWD\" \"$DEVENV_TUI\"; echo \"it's\"";
        let wrapped = wrap_command(user_cmd, &DetectedToolchain::Devenv);
        let out = sb.run(&wrapped, &[], "repo/web");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("{}|false\nit's\n", sb.root.join("repo/web").display())
        );
        // State dir and mountpoint exist (the mount itself was skipped:
        // the fake `mountpoint` reports it as already mounted)
        assert!(sb.root.join("repo/.devenv").is_dir());
        assert!(sb.cache.join("workmux/devenv").is_dir());
    }

    #[test]
    fn test_wrap_command_devenv_fails_closed_when_mount_fails() {
        let sb = ShellSandbox::new(false, false);
        let wrapped = wrap_command("echo ran", &DetectedToolchain::Devenv);
        let out = sb.run(&wrapped, &[], "repo/web");
        assert_eq!(out.status.code(), Some(1));
        assert!(!String::from_utf8_lossy(&out.stdout).contains("ran"));
        assert!(String::from_utf8_lossy(&out.stderr).contains("failed to isolate"));
    }

    #[test]
    fn test_wrap_command_devenv_mounts_when_not_mounted() {
        let sb = ShellSandbox::new(false, true);
        let wrapped = wrap_command("echo ran", &DetectedToolchain::Devenv);
        let out = sb.run(&wrapped, &[], "repo/web");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ran\n");
    }
}
