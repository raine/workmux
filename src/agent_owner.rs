//! Identity of the agent process behind a status hook.
//!
//! A pane is owned by the agent process whose hooks registered it. Agents
//! started from that agent's own tool calls (`claude -p`, `codex exec`)
//! inherit the pane's identity, so their hooks are told apart by process:
//! while the owner is alive, only its hooks may change the pane's status.
//!
//! The owner is found by walking up from the `workmux` process past shells
//! that run a `-c` command string. A hook command that runs a wrapper script,
//! which in turn runs `workmux`, therefore records the short-lived script as
//! the owner and gets no protection.

use serde::{Deserialize, Serialize};
use std::path::Path;

/// A process, identified by PID and start time so that a reused PID never
/// matches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentOwner {
    pub pid: u32,
    /// Start time as reported by the OS, compared only for equality.
    pub started: String,
}

impl AgentOwner {
    /// Whether this exact process is still running. Exited processes that
    /// their parent has not reaped yet are not running.
    pub fn is_alive(&self) -> bool {
        process_info(self.pid).is_some_and(|info| info.started == self.started)
    }
}

/// Who ran a status command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Caller {
    /// Typed at a terminal: a person, not an agent hook.
    Terminal,
    /// A hook run by this agent process.
    Agent(AgentOwner),
    /// A hook whose agent process could not be identified, for example
    /// because it exited before the hook ran.
    Unknown,
}

impl Caller {
    pub fn detect() -> Self {
        use std::io::IsTerminal;
        if std::io::stdin().is_terminal() {
            return Caller::Terminal;
        }
        hook_invoker().map_or(Caller::Unknown, Caller::Agent)
    }
}

/// The agent process that ran the current hook: the nearest ancestor that is
/// not a shell running a `-c` command string on the hook's behalf.
fn hook_invoker() -> Option<AgentOwner> {
    let mut pid = std::os::unix::process::parent_id();
    for _ in 0..8 {
        if pid <= 1 {
            return None;
        }
        let info = process_info(pid)?;
        if !is_command_shell(&info.args) {
            return Some(AgentOwner {
                pid,
                started: info.started,
            });
        }
        pid = info.parent;
    }
    None
}

const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "fish"];

/// Whether `args` is a shell running a command string (`-c`, `-lc`,
/// `--command`).
fn is_command_shell(args: &[String]) -> bool {
    let Some(program) = args.first() else {
        return false;
    };
    let name = Path::new(program.trim_start_matches('-'))
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if !SHELLS.contains(&name) {
        return false;
    }
    // Options precede the first operand (a script or the command string).
    let mut options = args[1..].iter();
    while let Some(arg) = options.next() {
        match arg.as_str() {
            "--command" => return true,
            "--" => return false,
            "-o" | "+o" | "--rcfile" | "--init-file" | "--init-command" => {
                options.next();
            }
            _ if arg.starts_with("--") || arg.starts_with('+') => {}
            _ => {
                let Some(flags) = arg.strip_prefix('-') else {
                    return false;
                };
                if !flags.starts_with('o')
                    && flags.chars().all(|c| c.is_ascii_alphabetic())
                    && flags.contains('c')
                {
                    return true;
                }
            }
        }
    }
    false
}

#[derive(Debug, PartialEq, Eq)]
struct ProcessInfo {
    parent: u32,
    started: String,
    args: Vec<String>,
}

#[cfg(target_os = "linux")]
fn process_info(pid: u32) -> Option<ProcessInfo> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    parse_proc(&stat, &cmdline)
}

/// Parse `/proc/<pid>/stat` and `/proc/<pid>/cmdline`. Zombie and dead
/// processes yield `None`.
#[cfg(any(target_os = "linux", test))]
fn parse_proc(stat: &str, cmdline: &[u8]) -> Option<ProcessInfo> {
    // The command name is parenthesized and may contain spaces.
    let fields: Vec<&str> = stat
        .get(stat.rfind(')')? + 1..)?
        .split_whitespace()
        .collect();
    if matches!(fields.first().copied(), Some("Z" | "X" | "x")) {
        return None;
    }
    Some(ProcessInfo {
        parent: fields.get(1)?.parse().ok()?,
        started: fields.get(19)?.to_string(),
        args: split_nul(cmdline),
    })
}

#[cfg(any(target_os = "linux", test))]
fn split_nul(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|arg| !arg.is_empty())
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect()
}

#[cfg(target_os = "macos")]
fn process_info(pid: u32) -> Option<ProcessInfo> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` is a writable buffer of `size` bytes.
    let written = unsafe {
        libc::proc_pidinfo(
            libc::c_int::try_from(pid).ok()?,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    if written != size || info.pbi_status == libc::SZOMB {
        return None;
    }
    Some(ProcessInfo {
        parent: info.pbi_ppid,
        started: format!("{}.{:06}", info.pbi_start_tvsec, info.pbi_start_tvusec),
        args: macos_process_args(pid).unwrap_or_default(),
    })
}

/// Exact argument vector of a process from `KERN_PROCARGS2`.
#[cfg(target_os = "macos")]
fn macos_process_args(pid: u32) -> Option<Vec<String>> {
    let mut mib = [
        libc::CTL_KERN,
        libc::KERN_PROCARGS2,
        libc::c_int::try_from(pid).ok()?,
    ];
    let mut size: libc::size_t = 0;
    // SAFETY: a null buffer queries the required size.
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 || size == 0 {
        return None;
    }
    let mut buffer = vec![0u8; size];
    // SAFETY: `buffer` is writable for `size` bytes.
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return None;
    }
    buffer.truncate(size);
    parse_procargs2(&buffer)
}

/// Parse a `KERN_PROCARGS2` buffer: `argc`, the executable path, NUL
/// padding, then `argc` NUL-terminated arguments.
#[cfg(any(target_os = "macos", test))]
fn parse_procargs2(buffer: &[u8]) -> Option<Vec<String>> {
    let argc = usize::try_from(i32::from_ne_bytes(buffer.get(..4)?.try_into().ok()?)).ok()?;
    let rest = buffer.get(4..)?;
    let after_path = rest.iter().position(|byte| *byte == 0)?;
    let rest = &rest[after_path..];
    let start = rest.iter().position(|byte| *byte != 0)?;
    Some(
        rest[start..]
            .split(|byte| *byte == 0)
            .take(argc)
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect(),
    )
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_info(pid: u32) -> Option<ProcessInfo> {
    let output = std::process::Command::new("ps")
        .args([
            "-ww",
            "-o",
            "ppid=,stat=,lstart=,args=",
            "-p",
            &pid.to_string(),
        ])
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_ps(&String::from_utf8_lossy(&output.stdout))
}

/// Parse `ps -o ppid=,stat=,lstart=,args=` output for one process. `lstart`
/// is five words in the C locale, such as `Sun Dec  6 10:00:37 2026`.
/// Arguments are split on whitespace, so paths with spaces split too.
#[cfg(any(not(any(target_os = "linux", target_os = "macos")), test))]
fn parse_ps(output: &str) -> Option<ProcessInfo> {
    let mut fields = output.split_whitespace();
    let parent = fields.next()?.parse().ok()?;
    if fields.next()?.starts_with('Z') {
        return None;
    }
    let started = fields.by_ref().take(5).collect::<Vec<_>>();
    if started.len() != 5 {
        return None;
    }
    Some(ProcessInfo {
        parent,
        started: started.join(" "),
        args: fields.map(str::to_string).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn command_shells_are_skipped() {
        assert!(is_command_shell(&args(
            "/bin/sh -c workmux set-window-status done"
        )));
        assert!(is_command_shell(&args(
            "/opt/homebrew/bin/zsh -c source snap.sh"
        )));
        assert!(is_command_shell(&args("bash -lc workmux")));
        assert!(is_command_shell(&args("bash --rcfile rc -c workmux")));
        assert!(is_command_shell(&args("fish --command workmux")));
        assert!(is_command_shell(&args("-zsh -c workmux")));
    }

    #[test]
    fn agents_scripts_and_interactive_shells_are_invokers() {
        assert!(!is_command_shell(&args(
            "/Users/me/.local/bin/claude -p hi"
        )));
        assert!(!is_command_shell(&args("node /usr/local/bin/gemini -c x")));
        assert!(!is_command_shell(&args("-zsh")));
        assert!(!is_command_shell(&args("bash --login")));
        assert!(!is_command_shell(&args("zsh -onoclobber")));
        assert!(!is_command_shell(&args("zsh -o noclobber script.zsh -c x")));
        assert!(!is_command_shell(&args("/bin/sh /tmp/agent.sh -c x")));
        assert!(!is_command_shell(&[]));
    }

    #[test]
    fn parse_ps_output() {
        assert_eq!(
            parse_ps("  40780 S    Sun Dec  6 10:00:37 2026     claude --model haiku\n"),
            Some(ProcessInfo {
                parent: 40780,
                started: "Sun Dec 6 10:00:37 2026".to_string(),
                args: args("claude --model haiku"),
            })
        );
        assert_eq!(parse_ps("40780 Z Sun Dec 6 10:00:37 2026 claude"), None);
        assert_eq!(parse_ps(""), None);
        assert_eq!(parse_ps("12 S Sun Dec"), None);
    }

    #[test]
    fn parse_proc_files() {
        let stat = "4321 (my (odd) cmd) S 1234 4321 4321 0 -1 4194560 100 0 0 0 1 2 0 0 \
                    20 0 1 0 987654 1000 100 18446744073709551615";
        assert_eq!(
            parse_proc(stat, b"/bin/zsh\0-c\0claude -p hi\0"),
            Some(ProcessInfo {
                parent: 1234,
                started: "987654".to_string(),
                args: vec!["/bin/zsh".into(), "-c".into(), "claude -p hi".into()],
            })
        );
        assert_eq!(parse_proc(&stat.replace(") S ", ") Z "), b""), None);
        assert_eq!(parse_proc("garbage", b""), None);
    }

    #[test]
    fn parse_procargs2_buffer() {
        let mut buffer = 3i32.to_ne_bytes().to_vec();
        buffer.extend_from_slice(b"/bin/zsh\0\0\0\0/bin/zsh\0-c\0a b\0FOO=env\0");
        assert_eq!(
            parse_procargs2(&buffer),
            Some(vec!["/bin/zsh".into(), "-c".into(), "a b".into()])
        );
        assert_eq!(parse_procargs2(b"\x01"), None);
    }

    #[test]
    fn current_process_is_alive_and_stale_start_is_not() {
        let me = std::process::id();
        let info = process_info(me).expect("own process info");
        assert!(info.args.first().is_some_and(|arg| !arg.is_empty()));
        let owner = AgentOwner {
            pid: me,
            started: info.started,
        };
        assert!(owner.is_alive());
        assert!(
            !AgentOwner {
                started: "never".to_string(),
                ..owner
            }
            .is_alive()
        );
    }
}
