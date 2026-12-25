"""Sidebar lifecycle notifications through real tmux hooks."""

import os
import shlex
import shutil
import signal
import subprocess
import sys
from pathlib import Path

import pytest

from .conftest import TmuxEnvironment, poll_until
from .test_popup_navigation import attached_client

pytestmark = pytest.mark.tmux_only


def process_exists(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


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


def test_unknown_window_size_leaves_sidebars_alone(
    mux_server: TmuxEnvironment, workmux_exe_path: Path, tmp_path: Path
):
    env = mux_server
    env.env["TMPDIR"] = "/tmp"
    env.tmux(["set-environment", "-g", "TMPDIR", "/tmp"])
    env.env["TMUX"] = f"{env.socket_path},0,0"
    assert env.runner_pane_id is not None
    env.env["TMUX_PANE"] = env.runner_pane_id
    window = env.tmux(
        ["display-message", "-p", "-t", env.runner_pane_id, "#{window_id}"]
    ).stdout.strip()

    real_tmux = shutil.which("tmux", path=env.env["PATH"])
    assert real_tmux is not None
    shim_dir = tmp_path / "bin"
    shim_dir.mkdir()
    shim = shim_dir / "tmux"
    shim.write_text(
        "#!/bin/sh\n"
        'for arg in "$@"; do [ "$arg" = "#{window_width}" ] && exit 1; done\n'
        f'exec {shlex.quote(real_tmux)} "$@"\n'
    )
    shim.chmod(0o755)

    def sidebar_widths(target: str):
        panes = env.tmux(
            ["list-panes", "-t", target, "-F", "#{@workmux_role} #{pane_width}"]
        ).stdout.splitlines()
        return [int(pane.split()[1]) for pane in panes if pane.startswith("sidebar ")]

    def run_without_window_width(*args: str):
        path = env.env["PATH"]
        env.env["PATH"] = f"{shim_dir}{os.pathsep}{path}"
        try:
            env.run_command([str(workmux_exe_path), *args])
        finally:
            env.env["PATH"] = path

    env.run_command([str(workmux_exe_path), "sidebar", "on"])
    try:
        env.tmux(["set-option", "-g", "@workmux_sidebar_width", "30"])
        env.run_command([str(workmux_exe_path), "_sidebar-reflow", "--window", window])
        assert sidebar_widths(window) == [30]

        run_without_window_width("_sidebar-reflow", "--window", window)
        assert sidebar_widths(window) == [30]

        # Only the sync below may place a sidebar in the new window.
        env.tmux(["set-hook", "-gu", "after-new-window[99]"])
        new_window = env.tmux(
            ["new-window", "-d", "-P", "-F", "#{window_id}", "/bin/sh"]
        ).stdout.strip()
        run_without_window_width("_sidebar-sync", "--window", new_window)
        assert sidebar_widths(new_window) == []
        env.run_command(
            [str(workmux_exe_path), "_sidebar-sync", "--window", new_window]
        )
        assert sidebar_widths(new_window) == [30]
    finally:
        env.run_command([str(workmux_exe_path), "sidebar", "off"])


@pytest.mark.parametrize("scope", ["session", "global"])
@pytest.mark.parametrize("stop", ["kill-session", "kill-pane", "sigterm"])
def test_sidebar_scope_survives_daemon_exit(
    mux_server: TmuxEnvironment, workmux_exe_path: Path, scope: str, stop: str
):
    env = mux_server
    env.env["TMPDIR"] = "/tmp"
    env.tmux(["set-environment", "-g", "TMPDIR", "/tmp"])
    env.env["TMUX"] = f"{env.socket_path},0,0"
    other_pane = env.runner_pane_id
    assert other_pane is not None
    sidebar_session, sidebar_session_pane = env.tmux(
        ["new-session", "-d", "-P", "-F", "#{session_id} #{pane_id}", "/bin/sh"]
    ).stdout.split()

    def cli(pane: str, *args: str):
        env.env["TMUX_PANE"] = pane
        env.run_command([str(workmux_exe_path), *args])

    def option(name: str):
        return env.tmux(["show-option", "-gqv", name]).stdout.strip()

    def daemon_pid():
        return option("@workmux_sidebar_daemon_pid")

    def sidebars(*target: str):
        panes = env.tmux(
            ["list-panes", *(target or ("-a",)), "-F", "#{pane_id} #{@workmux_role}"]
        ).stdout.splitlines()
        return [pane.split()[0] for pane in panes if pane.endswith(" sidebar")]

    def new_window(session_pane: str):
        session = env.tmux(
            ["display-message", "-p", "-t", session_pane, "#{session_id}"]
        ).stdout.strip()
        return env.tmux(
            ["new-window", "-d", "-t", f"{session}:", "-P", "-F", "#{window_id}"]
            + ["/bin/sh"]
        ).stdout.strip()

    def new_session():
        return env.tmux(
            ["new-session", "-d", "-P", "-F", "#{window_id}", "/bin/sh"]
        ).stdout.strip()

    flags = ["--session"] if scope == "session" else []
    cli(sidebar_session_pane, "sidebar", *flags, "on")
    try:
        expected_scope = sidebar_session if scope == "session" else "global"
        assert option("@workmux_sidebar_scope") == expected_scope
        assert sidebars("-t", sidebar_session_pane)
        assert bool(sidebars("-t", other_pane)) == (scope == "global")
        pid = daemon_pid()
        assert pid.isdecimal()

        if stop == "sigterm":
            os.kill(int(pid), signal.SIGTERM)
        else:
            if stop == "kill-session":
                env.tmux(["kill-session", "-t", sidebar_session])
            for pane in sidebars():
                env.tmux(["kill-pane", "-t", pane])
        # Without clients the daemon exits by itself after 10 seconds. Clearing
        # its PID is the first step of the cleanup, so wait for the process.
        assert poll_until(lambda: not process_exists(int(pid)), timeout=25)

        for window in (new_window(other_pane), new_session()):
            if scope == "global":
                assert poll_until(lambda: bool(sidebars("-t", window)), timeout=10)
            else:
                # The hook runs in the background; running its command again
                # shows what it decides.
                cli(other_pane, "_sidebar-sync", "--window", window)
                assert sidebars("-t", window) == []

        assert option("@workmux_sidebar_scope") == expected_scope

        if stop != "kill-session":
            window = new_window(sidebar_session_pane)
            assert poll_until(lambda: bool(sidebars("-t", window)), timeout=10)

        if scope == "session":
            # A leftover scope does not get in the way of another session.
            cli(other_pane, "sidebar", "--session", "on")
            assert sidebars("-t", other_pane)
            window = new_session()
            cli(other_pane, "_sidebar-sync", "--window", window)
            assert sidebars("-t", window) == []
            cli(other_pane, "sidebar", "on")
            assert option("@workmux_sidebar_scope") == "global"
            assert sidebars("-t", window)
    finally:
        cli(other_pane, "sidebar", "off")
    assert sidebars() == []
    assert option("@workmux_sidebar_scope") == ""
    assert option("@workmux_sidebar_enabled") == ""
