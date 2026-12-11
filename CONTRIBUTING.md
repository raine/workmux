# Contributing to workmux

Thanks for your interest in contributing! This guide covers development setup,
testing, and the PR process.

## Before contributing

This is a small project maintained by one person. Reviewing and testing pull
requests often takes more time than implementing a feature from scratch. Please
don't be surprised if your PR is not accepted, even if the idea itself is good.
To avoid wasted effort, open an issue first to discuss your proposed change.

## Prerequisites

- Rust toolchain (stable)
- Python 3.10+ with a virtual environment at `tests/venv/`
- [just](https://github.com/casey/just) command runner
- tmux (required for tests)
- WezTerm (optional, for testing WezTerm backend)
- Zellij (optional, for testing Zellij backend)
- Rex (optional, for testing the Rex backend)

## Development setup

```bash
# Clone and build
git clone https://github.com/raine/workmux.git
cd workmux
cargo build

# Set up Python test environment
python -m venv tests/venv
source tests/venv/bin/activate
pip install -r tests/requirements.txt

# Install dev binary (symlinks to ~/.cargo/bin)
just install-dev
```

## Running tests

Tests are written in Python using pytest and run against an isolated multiplexer
environment.

```bash
# Run unit tests
just test

# Run integration tests (tmux backend, parallel)
just itest

# Run specific integration test file
just itest tests/test_workmux_add/test_basic.py

# Run with verbose output (shows backend in test names)
just itest tests/test_agent_state.py -vvv
```

### Testing different backends

By default, tests run against **tmux only**.

```bash
# Test with WezTerm (requires WezTerm to be running)
WORKMUX_TEST_BACKEND=wezterm just itest

# Test with Rex (each test starts a private Rex server)
just itest --backend=rex

# Test both backends
just itest --backend=tmux,wezterm

# Run a specific backend and test file
just itest --backend=wezterm tests/test_agent_state.py -vvv
```

When running with `-vvv`, test names show the backend:

```
test_state_file_has_correct_fields[wezterm] PASSED
test_state_file_has_correct_fields[tmux] PASSED
```

**Note:** WezTerm tests are slower due to GUI mux-server overhead and worker
throttling (8 workers vs unlimited for tmux).

### Marking tmux-only tests

Some tests only make sense for tmux. Use the marker:

```python
@pytest.mark.tmux_only
def test_tmux_specific_feature():
    ...
```

## Code quality

```bash
# Run static checks, Rust lints, docs checks, and unit tests
just check

# Run integration tests
just itest

# Individual commands
just format      # Format Rust and Python
just clippy      # Lint Rust code
just ruff-check  # Lint Python tests
just pyright     # Type check Python tests
```

### Run checks on a Linux worker

With rroute installed on both machines and a configured Linux worker, set
`RROUTE_HOST` to its SSH host or alias. The worker's non-login PATH must
provide Checkle, Rust with Clippy and rustfmt, Python with venv support, and
Node.js 22.12 or later with npm. The docs check also needs Node.js 22.12 or
later on the worker's Bash login-shell PATH.

Set up dependencies from the root of each worktree. If the default Rust
toolchain is unavailable, uncomment the `rustup override set` line and select
a toolchain installed on the worker.

```bash
export RROUTE_HOST=linux-builder
RROUTE=1 rroute exec --exclude history --exclude tests/venv \
  --exclude docs/node_modules --exclude .remote-check-logs -- bash -euc '
    # If needed, select a toolchain installed on this worker.
    # rustup override set 1.98.1
    python3 -m venv tests/venv
    tests/venv/bin/python -m pip install -r tests/requirements.txt pyright "ruff==0.14.4"
    bun_version=1.3.14
    if [[ $(tests/venv/bin/bun --version 2>/dev/null) != "$bun_version" ]]; then
      npm install --prefix tests/venv --no-save --ignore-scripts "bun@$bun_version"
      (cd tests/venv/node_modules/bun && node install.js)
      ln -sfn ../node_modules/.bin/bun tests/venv/bin/bun
    fi
    export PATH="$PWD/tests/venv/bin:$PATH"
    cd docs
    bun install --frozen-lockfile
  '
```

The check route preserves the Linux venv and docs dependencies across uploads.
Use the same exclusions for other uploads to this mirror. Repeat setup when
dependencies change or the mirror is recreated.

```bash
RROUTE=auto just check  # Default. Try the worker when RROUTE_HOST is set
RROUTE=0 just check     # Run locally
RROUTE=1 just check     # Require the worker
```

Remote checks require an up-to-date `Cargo.lock`. The route pulls only
`.remote-check-logs/` into the checkout, including when a check fails. If you
pass a different `--log-dir` to `rroute run check` after `--` on a remote run,
retrieve those logs from the worker yourself. If a run stops before a check
starts, its log can be from an earlier run. Local checks write to
`target/check-logs/` by default.

`just check-ci` runs the same checks and verifies tracked changes in the
original checkout. `just itest` runs locally.

## Pull request guidelines

1. **Discuss first**: For large or complex changes, open an issue or discussion
   before starting work.

2. **Keep PRs focused**: One feature or fix per PR. Smaller PRs are easier to
   review.

3. **Run checks locally**: Before pushing, run `just check` and `just itest` to
   catch issues early.

4. **Test multiple backends**: If your change affects multiplexer interaction,
   test with other backends:

   ```bash
   just itest --backend=tmux,wezterm
   ```

5. **Update docs**: If adding features, update relevant documentation in `docs/`
   or `README.md`.
