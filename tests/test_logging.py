"""Host logging across independent CLI invocations."""

import os
import subprocess
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


def test_log_filter_and_rotation(workmux_exe_path: Path, tmp_path: Path):
    env = dict(
        PATH=os.environ["PATH"], HOME=str(tmp_path), XDG_STATE_HOME=str(tmp_path)
    )
    env["XDG_CONFIG_HOME"] = str(tmp_path / "config")
    config = tmp_path / "config/workmux/config.yaml"
    config.parent.mkdir(parents=True)
    log = tmp_path / "workmux/workmux.log"

    def run(*args: str):
        subprocess.run(
            [workmux_exe_path, *args], env=env, cwd=tmp_path, check=True, timeout=5
        )

    subprocess.run(["git", "init", "-q"], cwd=tmp_path, env=env, check=True)
    (tmp_path / ".workmux.yaml").write_text("log_level: debug\n")
    run("config", "path")
    assert "workmux start" not in log.read_text()
    assert "log_level in project config is ignored" in log.read_text()

    config.write_text("log_level: debug\n")
    run("config", "path")
    assert "workmux start" in log.read_text()
    assert "workmux finished successfully" in log.read_text()

    log.write_text("")
    env["RUST_LOG"] = "workmux=invalid_level"
    run("config", "path")
    assert "workmux start" in log.read_text()
    del env["RUST_LOG"]

    log.write_text("")
    config.write_text("log_level: off\n")
    run("config", "path")
    assert log.stat().st_size == 0

    with log.open("ab") as file:
        file.truncate(10 * 1024 * 1024 + 1)
    env["RUST_LOG"] = "warn,workmux=debug"
    with ThreadPoolExecutor(max_workers=4) as pool:
        jobs = [pool.submit(run, "config", "path") for _ in range(8)]
        for job in jobs:
            job.result()
    assert log.with_name("workmux.log.1").stat().st_size == 10 * 1024 * 1024 + 1
    assert log.stat().st_size < 10 * 1024 * 1024
    assert log.read_text().count("workmux start") == 8
    assert log.read_text().count("workmux finished successfully") == 8

    del env["RUST_LOG"]
    config.write_text("log_level: [\n")
    env["VISUAL"] = "true"
    run("--help")
    run("config", "edit")
