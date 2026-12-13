"""`resurrect` resumes the conversation the agent recorded in its pane."""

import json
import re
import shlex
import sys
from pathlib import Path

import pytest

from .conftest import (
    TmuxEnvironment,
    get_window_name,
    get_worktree_path,
    make_env_script,
    poll_until,
    run_workmux_command,
    write_workmux_config,
)
from .support.agent_state import list_agent_state_files, read_agent_state

SESSION_ID = "0193a6f2-5c1d-7e4b-9a2f-3d8c1b7e6f40"


def write_claude_transcript(config_dir: Path, worktree: Path) -> None:
    encoded = re.sub(r"[^A-Za-z0-9-]", "-", str(worktree))
    project = config_dir / "projects" / encoded
    project.mkdir(parents=True)
    (project / f"{SESSION_ID}.jsonl").write_text("{}\n")


def write_codex_rollout(codex_home: Path, worktree: Path) -> None:
    day = codex_home / "sessions" / "2026" / "12" / "13"
    day.mkdir(parents=True)
    meta = {
        "type": "session_meta",
        "payload": {"id": SESSION_ID, "cwd": str(worktree), "source": "cli"},
    }
    rollout = day / f"rollout-2026-12-13T00-00-00-{SESSION_ID}.jsonl"
    rollout.write_text(json.dumps(meta) + "\n")


@pytest.mark.tmux_only
@pytest.mark.parametrize(
    ("agent", "conversation_exists", "resume_args"),
    [
        ("claude", True, lambda wt: ["--resume", SESSION_ID]),
        ("claude", False, lambda wt: ["--continue"]),
        ("codex", True, lambda wt: ["resume", "-C", str(wt), SESSION_ID]),
        ("codex", False, lambda wt: ["resume", "--last"]),
    ],
)
def test_resurrect_resumes_recorded_conversation(
    mux_server: TmuxEnvironment,
    workmux_exe_path: Path,
    mux_repo_path: Path,
    fake_agent_installer,
    tmp_path: Path,
    agent: str,
    conversation_exists: bool,
    resume_args,
):
    env = mux_server
    log = tmp_path / "launches.jsonl"
    fake_agent_installer.install(
        agent,
        f"#!{sys.executable}\n"
        "import json, sys\n"
        f"with open({str(log)!r}, 'a') as f:\n"
        "    f.write(json.dumps(sys.argv[1:]) + '\\n')\n",
    )
    write_workmux_config(mux_repo_path, panes=[{"command": "<agent>"}], agent=agent)
    claude_dir = tmp_path / "claude-config"
    codex_home = tmp_path / "codex-home"
    agent_env = {
        "CLAUDE_CONFIG_DIR": str(claude_dir),
        "CODEX_HOME": str(codex_home),
    }

    def workmux(command: str):
        return run_workmux_command(
            env, workmux_exe_path, mux_repo_path, command, pre_run_env=agent_env
        )

    workmux("add feature -b")
    assert poll_until(lambda: log.exists() and log.read_text().strip() != "")
    window = get_window_name("feature")
    worktree = get_worktree_path(mux_repo_path, "feature").resolve()

    # Report the conversation the way the agent's status hook does.
    marker = tmp_path / "registered"
    hook_input = json.dumps({"session_id": SESSION_ID})
    env.send_keys(
        window,
        make_env_script(
            env,
            f"printf %s {shlex.quote(hook_input)} | {workmux_exe_path} "
            f"set-window-status done; touch {shlex.quote(str(marker))}",
            {"XDG_STATE_HOME": env.env["XDG_STATE_HOME"]},
        ),
    )
    assert poll_until(marker.exists, timeout=5)
    [state_file] = list_agent_state_files(env)
    state = read_agent_state(state_file)
    assert state["agent_session_id"] == SESSION_ID
    # The fake agent exits at once, so the pane cannot identify it.
    state["agent_kind"] = agent
    state_file.write_text(json.dumps(state))

    if conversation_exists:
        if agent == "claude":
            write_claude_transcript(claude_dir, worktree)
        else:
            write_codex_rollout(codex_home, worktree)

    env.stop_server()
    env.start_server()
    log.unlink()
    result = workmux("resurrect")
    assert "Restored 1 worktree(s): feature" in result.stdout

    assert poll_until(lambda: log.exists() and log.read_text().strip() != "")
    [launch] = [json.loads(line) for line in log.read_text().splitlines()]
    expected = resume_args(worktree)
    assert launch[-len(expected) :] == expected
