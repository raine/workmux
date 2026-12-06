"""Tests for `workmux remove --headless`."""

import json
import subprocess
from pathlib import Path
from typing import Optional

import pytest

from .conftest import (
    MuxEnvironment,
    TmuxEnvironment,
    run_workmux_command,
    write_workmux_config,
)


def run_outside_mux(
    env: MuxEnvironment,
    executable: Path,
    repo: Path,
    *args: str,
    tmux_socket: Optional[Path] = None,
) -> subprocess.CompletedProcess[str]:
    """Run workmux as a program outside any multiplexer pane would.

    An empty TMUX_TMPDIR keeps tmux away from any default server. Passing
    `tmux_socket` points tmux at the test's private server without a pane.
    """
    process_env = env.env.copy()
    process_env.pop("TMUX", None)
    process_env.pop("TMUX_PANE", None)
    tmux_tmpdir = env.tmp_path / "empty-tmux-tmpdir"
    tmux_tmpdir.mkdir(mode=0o700, exist_ok=True)
    process_env["TMUX_TMPDIR"] = str(tmux_tmpdir)
    if tmux_socket is not None:
        process_env["TMUX"] = f"{tmux_socket},0,0"
    return subprocess.run(
        [str(executable), *args],
        cwd=repo,
        env=process_env,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        check=False,
    )


def add_headless(
    env: MuxEnvironment, executable: Path, repo: Path, branch: str
) -> Path:
    result = run_outside_mux(
        env, executable, repo, "add", branch, "--headless", "--json"
    )
    assert result.returncode == 0, result.stderr
    return Path(json.loads(result.stdout)["worktree_path"])


def branch_exists(env: MuxEnvironment, repo: Path, branch: str) -> bool:
    result = env.run_command(
        ["git", "rev-parse", "--verify", "--quiet", f"refs/heads/{branch}"],
        cwd=repo,
        check=False,
    )
    return result.returncode == 0


def test_headless_remove_emits_receipt_and_ignores_uncommitted_changes(
    mux_server: MuxEnvironment,
    workmux_exe_path: Path,
    mux_repo_path: Path,
):
    branch = "headless-remove"
    write_workmux_config(
        mux_repo_path,
        pre_remove=["echo hook-stdout", "echo hook-stderr >&2"],
        env=mux_server,
    )
    worktree = add_headless(mux_server, workmux_exe_path, mux_repo_path, branch)
    (worktree / "uncommitted.txt").write_text("dirty\n")

    result = run_outside_mux(
        mux_server,
        workmux_exe_path,
        mux_repo_path,
        "remove",
        branch,
        "--headless",
        "--json",
    )

    assert result.returncode == 0, result.stderr
    receipt = json.loads(result.stdout)
    assert receipt == {
        "schema_version": 1,
        "ok": True,
        "handle": branch,
        "branch": branch,
        "worktree_path": str(worktree),
        "branch_deleted": True,
        "cleanup_scheduled": False,
        "hooks": [
            {
                "phase": "pre_remove",
                "command": "echo hook-stdout",
                "exit_code": 0,
                "output": "stderr",
            },
            {
                "phase": "pre_remove",
                "command": "echo hook-stderr >&2",
                "exit_code": 0,
                "output": "stderr",
            },
        ],
        "error": None,
    }
    assert "hook-stdout" in result.stderr
    assert "hook-stderr" in result.stderr
    assert not worktree.exists()
    assert not branch_exists(mux_server, mux_repo_path, branch)


def test_headless_remove_keep_branch(
    mux_server: MuxEnvironment,
    workmux_exe_path: Path,
    mux_repo_path: Path,
):
    branch = "headless-keep"
    worktree = add_headless(mux_server, workmux_exe_path, mux_repo_path, branch)

    result = run_outside_mux(
        mux_server,
        workmux_exe_path,
        mux_repo_path,
        "remove",
        branch,
        "--headless",
        "--json",
        "--keep-branch",
    )

    assert result.returncode == 0, result.stderr
    receipt = json.loads(result.stdout)
    assert receipt["ok"] is True
    assert receipt["branch"] == branch
    assert receipt["branch_deleted"] is False
    assert not worktree.exists()
    assert branch_exists(mux_server, mux_repo_path, branch)


def test_headless_remove_reports_failed_hook_and_keeps_worktree(
    mux_server: MuxEnvironment,
    workmux_exe_path: Path,
    mux_repo_path: Path,
):
    branch = "headless-hook-fails"
    write_workmux_config(
        mux_repo_path,
        pre_remove=["true", "echo failing; exit 3", "touch never-ran"],
        env=mux_server,
    )
    worktree = add_headless(mux_server, workmux_exe_path, mux_repo_path, branch)

    result = run_outside_mux(
        mux_server,
        workmux_exe_path,
        mux_repo_path,
        "remove",
        branch,
        "--headless",
        "--json",
    )

    assert result.returncode != 0
    receipt = json.loads(result.stdout)
    assert receipt["ok"] is False
    assert receipt["error"]["code"] == "hook_failed"
    assert "echo failing; exit 3" in receipt["error"]["message"]
    assert [(hook["command"], hook["exit_code"]) for hook in receipt["hooks"]] == [
        ("true", 0),
        ("echo failing; exit 3", 3),
    ]
    assert receipt["branch_deleted"] is False
    assert "failing" in result.stderr
    assert worktree.exists()
    assert not (worktree / "never-ran").exists()
    assert branch_exists(mux_server, mux_repo_path, branch)


def test_headless_remove_missing_worktree_has_stable_error(
    mux_server: MuxEnvironment,
    workmux_exe_path: Path,
    mux_repo_path: Path,
):
    result = run_outside_mux(
        mux_server,
        workmux_exe_path,
        mux_repo_path,
        "remove",
        "does-not-exist",
        "--headless",
        "--json",
    )

    assert result.returncode != 0
    receipt = json.loads(result.stdout)
    assert receipt["ok"] is False
    assert receipt["handle"] == "does-not-exist"
    assert receipt["worktree_path"] is None
    assert receipt["error"]["code"] == "worktree_not_found"


@pytest.mark.parametrize(
    "args",
    [
        ["remove", "--headless", "--json"],
        ["remove", "one", "two", "--headless", "--json"],
    ],
)
def test_headless_remove_requires_exactly_one_name(
    mux_server: MuxEnvironment,
    workmux_exe_path: Path,
    mux_repo_path: Path,
    args: list[str],
):
    result = run_outside_mux(mux_server, workmux_exe_path, mux_repo_path, *args)

    assert result.returncode != 0
    assert json.loads(result.stdout)["error"]["code"] == "invalid_arguments"


@pytest.mark.parametrize(
    "args",
    [
        ["remove", "x", "--json"],
        ["remove", "--all", "--headless"],
        ["remove", "--gone", "--headless"],
    ],
)
def test_headless_remove_rejects_invalid_flag_combinations(
    mux_server: MuxEnvironment,
    workmux_exe_path: Path,
    mux_repo_path: Path,
    args: list[str],
):
    result = run_outside_mux(mux_server, workmux_exe_path, mux_repo_path, *args)

    assert result.returncode == 2
    assert result.stdout == ""


@pytest.mark.tmux_only
def test_headless_remove_closes_window_of_mux_worktree(
    mux_server: MuxEnvironment,
    workmux_exe_path: Path,
    mux_repo_path: Path,
):
    assert isinstance(mux_server, TmuxEnvironment)
    branch = "headless-mux-window"
    write_workmux_config(mux_repo_path, pre_remove=["echo hook-ran"], env=mux_server)
    run_workmux_command(mux_server, workmux_exe_path, mux_repo_path, f"add {branch}")
    window = f"wm-{branch}"
    assert window in mux_server.list_windows()

    result = run_outside_mux(
        mux_server,
        workmux_exe_path,
        mux_repo_path,
        "remove",
        branch,
        "--headless",
        "--json",
        tmux_socket=mux_server.socket_path,
    )

    assert result.returncode == 0, result.stderr
    receipt = json.loads(result.stdout)
    assert receipt["ok"] is True
    assert receipt["branch_deleted"] is True
    assert receipt["hooks"][0]["exit_code"] == 0
    assert window not in mux_server.list_windows()
    assert not Path(receipt["worktree_path"]).exists()


def test_headless_remove_of_mux_worktree_without_running_mux(
    mux_server: MuxEnvironment,
    workmux_exe_path: Path,
    mux_repo_path: Path,
):
    """A worktree attached to a multiplexer is removable when none runs."""
    branch = "headless-mux-gone"
    worktree = add_headless(mux_server, workmux_exe_path, mux_repo_path, branch)
    mux_server.run_command(
        [
            "git",
            "config",
            "--local",
            f"workmux.worktree.{branch}.attachment",
            "multiplexer",
        ],
        cwd=mux_repo_path,
    )

    result = run_outside_mux(
        mux_server,
        workmux_exe_path,
        mux_repo_path,
        "remove",
        branch,
        "--headless",
        "--json",
    )

    assert result.returncode == 0, result.stderr
    assert json.loads(result.stdout)["ok"] is True
    assert not worktree.exists()
    assert not branch_exists(mux_server, mux_repo_path, branch)
