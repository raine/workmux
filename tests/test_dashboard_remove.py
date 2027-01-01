"""Exercise dashboard selection against a private tmux server and real Git worktrees."""

import shlex
from pathlib import Path

import pytest

from .conftest import (
    TmuxEnvironment,
    create_commit,
    create_dirty_file,
    poll_until,
    setup_git_repo,
    write_workmux_config,
)
from .support.agent_state import build_status_cmd_with_marker, stabilize_tmux_pane
from .support.worktrees import (
    add_worktrees,
    assert_branches_deleted,
    assert_branches_present,
    assert_windows_closed,
    assert_worktrees_exist,
    assert_worktrees_removed,
)

pytestmark = pytest.mark.tmux_only


def dashboard(
    env: TmuxEnvironment, exe: Path, tab: str = "worktrees", ready: str = "experiment"
):
    pane = env.runner_pane_id
    assert pane
    env.tmux(["resize-window", "-t", pane, "-x", "114", "-y", "30"])
    env.send_keys(pane, f"{shlex.quote(str(exe))} dashboard --tab {tab}")

    def expect(*keys: str, text: str) -> str:
        if keys:
            env.tmux(["send-keys", "-t", pane, *keys])
        assert poll_until(lambda: text in (env.capture_pane(pane) or "")), (
            env.capture_pane(pane)
        )
        return env.capture_pane(pane) or ""

    expect(text=ready)
    return expect


@pytest.mark.parametrize("keep", [False, True])
def test_remove_selected_worktrees(
    mux_server: TmuxEnvironment, workmux_exe_path: Path, repo_path: Path, keep: bool
):
    env = mux_server
    write_workmux_config(repo_path)
    names = ["experiment", "prototype", "scratch"]
    trees = add_worktrees(env, workmux_exe_path, repo_path, names)
    create_commit(env, trees[0].path, "Try alternative layout")
    # A tag must not mask unmerged work relative to refs/heads/main.
    env.run_command(["git", "tag", "main"], cwd=trees[0].path)
    create_dirty_file(trees[2].path)
    expect = dashboard(env, workmux_exe_path)
    expect("Space", text="Main worktree")
    expect("j", "Space", "j", "Space", text="2 selected")
    expect("j", "Space", text="Uncommitted changes")
    expect("s", "/", "experiment", "Enter", text="1 hidden")
    modal = expect("r", text="including unmerged commits")
    assert "experiment  (unmerged)" in modal and "prototype" in modal
    expect("Escape", text="1 hidden")
    assert poll_until(
        lambda: "keep branches"
        not in (env.capture_pane(env.runner_pane_id or "") or "")
    )
    assert_worktrees_exist(trees)
    assert_branches_present(env, repo_path, names)
    assert all(t.window in env.list_windows() for t in trees)
    expect("r", text="keep branches")
    if keep:
        expect("k", text="All branches will be kept")
    expect("y", text="Removed 2 worktrees")
    assert_worktrees_removed(trees[:2])
    assert_windows_closed(env, trees[:2])
    (assert_branches_present if keep else assert_branches_deleted)(
        env, repo_path, names[:2]
    )
    assert_branches_present(env, repo_path, names[2:])
    assert trees[2].window in env.list_windows()
    assert (trees[2].path / "dirty.txt").read_text() == "uncommitted changes"


@pytest.mark.parametrize(
    "change",
    [
        "dirty",
        "switch",
        "commit",
        "lock",
        "hook",
        "rewind",
        "unknown",
        "replace",
        "nested",
        "branch-lock",
    ],
)
def test_changed_selection_stops_removal(
    mux_server: TmuxEnvironment, workmux_exe_path: Path, repo_path: Path, change: str
):
    env = mux_server
    hooks = {
        "hook": ["echo preserved > hook.txt"],
        "rewind": ["git update-ref refs/heads/main HEAD~1"],
    }.get(change)
    write_workmux_config(repo_path, pre_remove=hooks, env=env)
    names = ["experiment", "prototype"]
    trees = add_worktrees(env, workmux_exe_path, repo_path, names)
    path = trees[0].path
    expect = dashboard(env, workmux_exe_path)
    expect("j", "Space", "j", "Space", "r", text="keep branches")
    if change == "dirty":
        env.run_command(["git", "config", "status.showUntrackedFiles", "no"], cwd=path)
        create_dirty_file(path)
    elif change == "switch":
        env.run_command(["git", "switch", "-c", "replacement"], cwd=path)
    elif change == "commit":
        create_commit(env, path, "New work")
    elif change == "nested":
        (repo_path / ".git/info/exclude").write_text("inner/\n")
        env.run_command(["git", "worktree", "add", "-b", "inner", "inner"], cwd=path)
        create_dirty_file(path / "inner")
    elif change == "branch-lock":
        (repo_path / ".git/refs/heads/experiment.lock").touch()
    elif change == "unknown":
        (path / ".git").rename(path / "pointer")
    elif change == "replace":
        path.rename(path.with_name("original"))
        env.run_command(["git", "worktree", "prune"], cwd=repo_path)
        env.run_command(["git", "worktree", "add", str(path), names[0]], cwd=repo_path)
    elif change == "lock":
        env.run_command(["git", "worktree", "lock", str(path)], cwd=repo_path)

    expect("y", text="Completed 0. Stopped at experiment")
    assert_worktrees_exist(trees)
    assert_branches_present(env, repo_path, names)
    assert trees[1].window in env.list_windows()
    if change not in ("hook", "rewind"):
        assert trees[0].window in env.list_windows()
    if change == "hook":
        assert (path / "hook.txt").read_text().strip() == "preserved"
    elif change == "nested":
        assert (path / "inner/dirty.txt").read_text() == "uncommitted changes"
        assert_branches_present(env, repo_path, ["inner"])
    elif change == "dirty":
        assert (path / "dirty.txt").read_text() == "uncommitted changes"
    elif change == "switch":
        assert_branches_present(env, repo_path, ["replacement"])


def test_clear_selection_single_and_sweep(
    mux_server: TmuxEnvironment, workmux_exe_path: Path, repo_path: Path
):
    env = mux_server
    write_workmux_config(repo_path)
    trees = add_worktrees(env, workmux_exe_path, repo_path, ["experiment", "prototype"])
    create_commit(env, trees[0].path, "New design")
    expect = dashboard(env, workmux_exe_path)
    expect("j", "Space", text="1 selected")
    env.send_keys(env.runner_pane_id or "", "Escape", enter=False)
    assert poll_until(
        lambda: "1 selected" not in (env.capture_pane(env.runner_pane_id or "") or "")
    )
    expect("r", text="Remove experiment?")
    sweep = expect("n", "R", text="[x] prototype")
    assert "[x] experiment" not in sweep
    expect("Enter", text="Sweep complete")
    assert_windows_closed(env, trees[1:])
    assert_worktrees_removed(trees[1:])
    assert_branches_deleted(env, repo_path, ["prototype"])
    expect("r", text="Remove experiment?")
    expect("k", text="Branch will be kept")
    expect("y", text="Worktrees")
    assert poll_until(
        lambda: not trees[0].path.exists() and trees[0].window not in env.list_windows()
    )
    assert_branches_present(env, repo_path, ["experiment"])


def test_batch_partial_failure(
    mux_server: TmuxEnvironment, workmux_exe_path: Path, repo_path: Path
):
    env = mux_server
    write_workmux_config(repo_path)
    trees = add_worktrees(env, workmux_exe_path, repo_path, ["experiment", "prototype"])
    expect = dashboard(env, workmux_exe_path)
    expect("j", "Space", "j", "Space", text="2 selected")
    create_dirty_file(trees[1].path)
    expect("r", "y", text="Completed 1. Stopped at prototype: Uncommitted changes")
    assert_worktrees_removed(trees[:1])
    assert_windows_closed(env, trees[:1])
    assert_branches_deleted(env, repo_path, ["experiment"])
    assert_branches_present(env, repo_path, ["prototype"])
    assert trees[1].window in env.list_windows()
    assert (trees[1].path / "dirty.txt").read_text() == "uncommitted changes"


@pytest.mark.parametrize("agent_dir", ["", "src", "main", "duplicate"])
def test_remove_from_agent_in_other_repository(
    mux_server: TmuxEnvironment,
    workmux_exe_path: Path,
    repo_path: Path,
    tmp_path_factory: pytest.TempPathFactory,
    agent_dir: str,
):
    env = mux_server
    write_workmux_config(repo_path)
    other = tmp_path_factory.mktemp("other")
    setup_git_repo(other, env.env)
    write_workmux_config(other)
    trees = add_worktrees(env, workmux_exe_path, other, ["feature"])
    sibling = other / "aaa" / "feature"
    if agent_dir == "duplicate":
        # Git lists this same-named worktree before the agent's worktree.
        env.run_command(
            ["git", "worktree", "add", "-b", "unrelated", str(sibling)], cwd=other
        )
        create_dirty_file(sibling)
    if agent_dir == "main":
        cwd = other
    else:
        cwd = trees[0].path / agent_dir
        cwd.mkdir(exist_ok=True)
    marker = env.tmp_path / "agent-registered"
    env.send_keys(trees[0].window, f"cd {shlex.quote(str(cwd))}")
    env.send_keys(
        trees[0].window,
        build_status_cmd_with_marker(env, workmux_exe_path, "working", marker),
    )
    assert poll_until(marker.exists)
    stabilize_tmux_pane(env, trees[0].window)

    expect = dashboard(env, workmux_exe_path, tab="agents", ready="Preview:")
    if agent_dir == "main":
        expect("r", text="Cannot remove the main worktree")
        assert_worktrees_exist(trees)
        return
    expect("r", text="Remove feature?")
    env.send_keys(env.runner_pane_id or "", "y", enter=False)
    assert poll_until(
        lambda: not trees[0].path.exists() and trees[0].window not in env.list_windows()
    )
    assert_branches_deleted(env, other, ["feature"])
    if agent_dir == "duplicate":
        assert (sibling / "dirty.txt").read_text() == "uncommitted changes"
        assert_branches_present(env, other, ["unrelated"])
