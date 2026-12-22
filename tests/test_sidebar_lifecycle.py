"""Sidebar lifecycle notifications through real tmux hooks."""

import os
import shlex
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

from .conftest import TmuxEnvironment, poll_until
from .test_popup_navigation import attached_client

pytestmark = pytest.mark.tmux_only


def test_quick_server_restart_registers_surviving_daemon(
    mux_server: TmuxEnvironment, workmux_exe_path: Path
):
    env = mux_server
    env.env["TMPDIR"] = "/tmp"

    def enable():
        env.tmux(["set-environment", "-g", "TMPDIR", "/tmp"])
        env.env["TMUX"] = f"{env.socket_path},0,0"
        assert env.runner_pane_id is not None
        env.env["TMUX_PANE"] = env.runner_pane_id
        env.run_command([str(workmux_exe_path), "sidebar", "on"])

    def daemon_pid():
        return env.tmux(
            ["show-option", "-gqv", "@workmux_sidebar_daemon_pid"]
        ).stdout.strip()

    enable()
    pid = daemon_pid()
    assert pid.isdecimal()
    env.stop_server()
    env.env.pop("TMUX")
    env.env.pop("TMUX_PANE")
    env.start_server()
    assert not daemon_pid()
    try:
        enable()
        assert poll_until(lambda: daemon_pid() == pid, timeout=4)
    finally:
        env.run_command([str(workmux_exe_path), "sidebar", "off"])


@pytest.mark.parametrize("event", ["last-pane-exit", "split-pane-exit", "pane-focus"])
def test_pane_event_wakes_sidebar_daemon(
    mux_server: TmuxEnvironment, workmux_exe_path: Path, event: str
):
    env = mux_server
    # Unix sidebar sockets must fit macOS sockaddr_un, unlike pytest paths.
    env.env["TMPDIR"] = "/tmp"
    env.tmux(["set-environment", "-g", "TMPDIR", "/tmp"])
    env.env["TMUX"] = f"{env.socket_path},0,0"
    assert env.runner_pane_id is not None
    env.env["TMUX_PANE"] = env.runner_pane_id
    config = env.home_path / ".config/workmux/config.yaml"
    config.parent.mkdir(parents=True, exist_ok=True)
    config.write_text("sidebar:\n  git_status: false\n")
    window, content = env.tmux(
        [
            "new-window",
            "-d",
            "-P",
            "-F",
            "#{window_id} #{pane_id}",
            "/bin/sh",
        ]
    ).stdout.split()
    survivor = None
    if event != "last-pane-exit":
        survivor = env.tmux(
            ["split-window", "-d", "-t", content, "-P", "-F", "#{pane_id}"]
        ).stdout.strip()

    def cli(action: str):
        env.run_command([str(workmux_exe_path), "sidebar", action])

    def pane_ids():
        return env.tmux(["list-panes", "-a", "-F", "#{pane_id}"]).stdout.split()

    with attached_client(env):
        cli("on")
        daemon_pid = env.tmux(
            ["show-option", "-gqv", "@workmux_sidebar_daemon_pid"]
        ).stdout.strip()
        try:
            sidebar = next(
                line.split()[0]
                for line in env.tmux(
                    ["list-panes", "-t", window, "-F", "#{pane_id} #{@workmux_role}"]
                ).stdout.splitlines()
                if line.endswith(" sidebar")
            )
            assert poll_until(
                lambda: (
                    "No agents"
                    in env.tmux(["capture-pane", "-p", "-t", sidebar]).stdout
                ),
                timeout=10,
            )

            # Forward one actual hook signal to the daemon. Waiting for the signal,
            # rather than timing a sidebar update, cannot pass via fallback polling.
            with subprocess.Popen(
                [
                    sys.executable,
                    "-c",
                    (
                        "import os, signal, sys; "
                        "signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGUSR1}); "
                        "print('ready', flush=True); "
                        "signal.sigwait({signal.SIGUSR1}); "
                        "os.kill(int(sys.argv[1]), signal.SIGUSR1)"
                    ),
                    daemon_pid,
                ],
                stdout=subprocess.PIPE,
                text=True,
            ) as relay:
                try:
                    assert relay.stdout is not None
                    assert relay.stdout.readline().strip() == "ready"
                    env.tmux(
                        [
                            "set-option",
                            "-g",
                            "@workmux_sidebar_daemon_pid",
                            str(relay.pid),
                        ]
                    )
                    # The affected window is in the background: do not mistake the
                    # active pane/window for the one whose content is exiting.
                    if event == "pane-focus":
                        assert survivor is not None
                        env.tmux(["select-pane", "-t", survivor])
                    else:
                        env.send_keys(content, "exit")
                    assert relay.wait(timeout=5) == 0
                finally:
                    env.tmux(
                        ["set-option", "-g", "@workmux_sidebar_daemon_pid", daemon_pid]
                    )
                    if relay.poll() is None:
                        relay.kill()

            if event == "pane-focus":
                assert content in pane_ids()
            else:
                assert poll_until(lambda: content not in pane_ids())
            if survivor is None:
                assert poll_until(lambda: window not in env.list_window_ids())
            else:
                assert {sidebar, survivor}.issubset(pane_ids())
            assert env.runner_pane_id in pane_ids()
        finally:
            cli("off")
        hooks = env.tmux(["show-hooks", "-g"]).stdout
        assert "pane-exited[98]" not in hooks
        assert "window-pane-changed[98]" not in hooks


# Between a hook firing and its `run-shell -b` command reaching tmux, a
# short-lived window can close. The wrapper makes that deterministic: on the
# command's first `list-panes -t WINDOW` it either closes WINDOW first (the
# race) or fails while WINDOW still exists (a real error).
@pytest.mark.parametrize("command", ["_sidebar-sync", "_sidebar-reflow"])
@pytest.mark.parametrize("fault", ["window-closes", "real-error"])
def test_hook_command_ignores_only_a_window_that_closed(
    mux_server: TmuxEnvironment, workmux_exe_path: Path, command: str, fault: str
):
    env = mux_server
    env.env["TMPDIR"] = "/tmp"
    env.tmux(["set-environment", "-g", "TMPDIR", "/tmp"])
    env.env["TMUX"] = f"{env.socket_path},0,0"
    assert env.runner_pane_id is not None
    env.env["TMUX_PANE"] = env.runner_pane_id
    config = env.home_path / ".config/workmux/config.yaml"
    config.parent.mkdir(parents=True, exist_ok=True)
    config.write_text("sidebar:\n  git_status: false\n")

    def cli(action: str):
        env.run_command([str(workmux_exe_path), "sidebar", action])

    cli("on")
    try:
        window = env.tmux(
            ["new-window", "-d", "-P", "-F", "#{window_id}", "sleep 600"]
        ).stdout.strip()
        assert poll_until(
            lambda: (
                "sidebar"
                in env.tmux(
                    ["list-panes", "-t", window, "-F", "#{@workmux_role}"]
                ).stdout.split()
            ),
            timeout=5,
        )

        real_tmux = shutil.which("tmux", path=os.environ.get("PATH", ""))
        assert real_tmux is not None, "tmux binary not found"
        tmux = shlex.quote(real_tmux)
        target = shlex.quote(window)
        on_list_panes = (
            f"{tmux} -S {shlex.quote(str(env.socket_path))} kill-window -t {target}"
            if fault == "window-closes"
            else "echo 'injected failure' >&2; exit 1"
        )
        wrapper = env.fake_bin_dir / "tmux"
        env.install_script(
            wrapper,
            "#!/bin/sh\n"
            'case " $* " in\n'
            f'  *" list-panes"*" -t {target} "*) {on_list_panes} ;;\n'
            "esac\n"
            f'exec {tmux} "$@"\n',
        )
        try:
            result = env.run_command(
                [str(workmux_exe_path), command, "--window", window], check=False
            )
        finally:
            wrapper.unlink()

        if fault == "window-closes":
            assert window not in env.list_window_ids()
            assert (result.returncode, result.stderr) == (0, "")
        else:
            assert window in env.list_window_ids()
            assert result.returncode == 1
            assert "injected failure" in result.stderr
    finally:
        cli("off")
