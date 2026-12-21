---
title: "Configuration"
description: Configure workmux with global defaults and project-specific settings
---

workmux loads settings in order of increasing priority.

- **Global** (`~/.config/workmux/config.yaml`): Personal defaults for all projects. Run `workmux config edit` to open it in your editor.
- **Personal project** (optional) — a file selected by the global `projects` mapping
- **Project** (`.workmux.yaml`): Project-specific overrides

Project settings override global settings. When you run workmux from a subdirectory, it walks upward to find the nearest `.workmux.yaml`, allowing nested configs for monorepos. See [Monorepos](/guide/monorepos/#nested-configuration) for details. For hook lists (`post_create`, `pre_merge`, `pre_remove`) and file operation lists (`files.copy`, `files.symlink`, `remote_files.copy`, `remote_files.symlink`), you can use `"<global>"` to include global values alongside project-specific ones. Other settings like `panes` are replaced entirely when defined in the project config.

## Personal project settings

To keep a layout or setup command out of a shared repository, map the main checkout to a file in your global config.

```yaml
# ~/.config/workmux/config.yaml
projects:
  "~/workspace/web-app": projects/web-app.yaml
```

```yaml
# ~/.config/workmux/projects/web-app.yaml
agent: codex
post_create:
  - "<global>"
  - bin/setup
```

Use an absolute checkout path or `~/`. Workmux resolves symlinks and uses the same mapping for all linked worktrees. Relative file paths start in the directory containing the global config. Absolute paths and `~/` also work. A missing or invalid file causes an error for the matching checkout.

The personal file follows project config rules. Global-only settings, including `projects`, belong in the global file. In a repository hook or file list, `"<global>"` includes the combined global and personal list. The most specific `panes` or `windows` layout wins. The personal file never changes the working directory.

With `workmux add --config` or `workmux open --config`, the specified file replaces both personal and repository settings for that invocation. Global defaults still apply.

## XDG Base Directory support

workmux respects the [XDG Base Directory Specification](https://specifications.freedesktop.org/basedir/latest/):

| Purpose       | Environment variable | Default          |
| ------------- | -------------------- | ---------------- |
| Configuration | `XDG_CONFIG_HOME`    | `~/.config`      |
| Cache         | `XDG_CACHE_HOME`     | `~/.cache`       |
| State         | `XDG_STATE_HOME`     | `~/.local/state` |

All workmux files live under a `workmux/` subdirectory within these base directories. If you have an existing config at the default location and later set a custom `XDG_CONFIG_HOME`, workmux will fall back to reading from `~/.config/workmux/` if no config exists at the new location.

## Logging

workmux writes host logs to `$XDG_STATE_HOME/workmux/workmux.log` (default `~/.local/state/workmux/workmux.log`). At 10 MiB it renames the file to `workmux.log.1`, replacing the previous backup. An existing oversized log moves intact to that backup, so it can exceed 10 MiB until the next rotation.

Set `log_level` in your global `~/.config/workmux/config.yaml` to control logging across all projects, including commands run by widgets. Project settings are ignored.

```yaml
log_level: warn
```

Choose `off`, `error`, `warn`, `info` (default), `debug`, or `trace`. Use `debug` to see command starts, successful exits, and stale pane observations. Deferred worktree cleanup failures are always recorded, even with logging off.

A valid `RUST_LOG` filter overrides the global setting for that process. For example, a status bar can keep warnings and errors or silence routine logging entirely.

```bash
RUST_LOG=warn workmux status --all --json
RUST_LOG=off workmux status --all --json
```

For sandbox network-proxy rejections, see [Debugging blocked requests](/guide/sandbox/features/#debugging-blocked-requests).

## Global configuration example

`~/.config/workmux/config.yaml`:

```yaml
nerdfont: true # Enable nerdfont icons (prompted on first run)
merge_strategy: rebase # Make workmux merge do rebase by default
merge_keep: true # Keep worktree, window, and branch after merge by default
agent: claude

panes:
  - command: <agent> # Start the configured agent (e.g., claude)
    focus: true
  - split: horizontal # Second pane with default shell
```

## Project configuration example

`.workmux.yaml`:

```yaml
post_create:
  - "<global>"
  - mise use

files:
  symlink:
    - "<global>" # Include global symlinks (node_modules)
    - .pnpm-store # Add project-specific symlink

panes:
  - command: pnpm install
    focus: true
  - command: <agent>
    split: horizontal
  - command: pnpm run dev
    split: vertical
```

For a real-world example, see [workmux's own `.workmux.yaml`](https://github.com/raine/workmux/blob/main/.workmux.yaml).

## Configuration options

Most options have sensible defaults. You only need to configure what you want to customize.

### Basic options

| Option             | Description                                                                            | Default                     |
| ------------------ | -------------------------------------------------------------------------------------- | --------------------------- |
| `main_branch`      | Branch to merge into                                                                   | Auto-detected               |
| `base_branch`      | Default base ref for new worktrees, or `auto` for the effective main branch            | Current branch              |
| `worktree_dir`     | Directory for worktrees (absolute or relative). Supports `~` and `{project}`.          | `<project>__worktrees/`     |
| `nerdfont`         | Enable nerdfont icons (prompted on first run)                                          | Prompted                    |
| `window_prefix`    | Override tmux window/session prefix. Supports `{project}`.                             | Icon or `wm-`               |
| `window_placement` | New window/tab placement. See [window placement](#window-placement).                   | `after_current`             |
| `agent`            | Default agent for `<agent>` placeholder                                                | `claude`                    |
| `agents`           | Named agent commands (global-only). See [named agents](/guide/agents/#named-agents).   | `{}`                        |
| `prompt_file_only` | Write prompt files without injecting into agent commands                               | `false`                     |
| `merge_strategy`   | Default merge strategy (`merge`, `rebase`, `squash`)                                   | `merge`                     |
| `merge_keep`       | Keep resources after `workmux merge` by default                                        | `false`                     |
| `theme`            | Dashboard color scheme (see [themes](#themes))                                         | `default` (auto dark/light) |
| `mode`             | Tmux mode (`window` or `session`). See [session mode](/guide/session-mode/).           | `window`                    |
| `default_session`  | Session to return to when a workmux session closes (session mode)                      | Previous session            |
| `placement`        | Where `workmux add` creates agents: `local` or a remote name. See [remotes](#remotes). | `local`                     |

Set `base_branch: auto` to create new branches from the effective main branch,
regardless of the currently checked-out branch. Workmux uses configured
`main_branch`, then the local `origin/HEAD`, `main`, or `master`. Detection uses
local Git state and does not fetch. An explicit `workmux add --base` takes
precedence. When `base_branch` is omitted, new branches use the checked-out
branch.

### Window placement

`window_placement` controls where `workmux add` creates its tmux window in window mode:

| Value           | New window position                                                  |
| --------------- | -------------------------------------------------------------------- |
| `after_current` | Right after the window you ran the command from (default)            |
| `rightmost`     | After the last window in the current session                         |
| `after:N`       | Right after window index `N` in the current session (e.g. `after:4`) |

On Zellij only `after_current` is honored: the new tab goes right after the tab you ran the command from. `rightmost` and `after:N` append it at the end of the tab bar.

`after:N` keeps a block of fixed windows at the start of the session and puts workmux windows right after it:

```yaml
window_placement: after:4
```

Each new window takes index `N+1`, and the windows after it shift right until tmux reaches a free index. The newest workmux window is therefore always at `N+1`. If no window `N` exists, tmux creates the new window at index `N`.

Placement only applies to tmux in window mode. Other backends ignore it, and so does tmux with `mode: session`, `--session`, and `--parent-session`.

### Project names and worktree paths

In `window_prefix` and `worktree_dir`, `{project}` resolves to the same name
from any checkout of a repository. Regular repositories use the main checkout's
directory name. For bare repositories, a dot-prefixed directory uses its parent's
name; other directory names have one trailing `.git` removed.

| Repository                         | `{project}`  | Relative `worktree_dir` base  |
| ---------------------------------- | ------------ | ----------------------------- |
| Regular `/repos/my-project`        | `my-project` | `/repos/my-project`           |
| Bare `/repos/my-project`           | `my-project` | `/repos/my-project`           |
| Bare `/repos/my-project/.bare`     | `my-project` | `/repos/my-project/.bare`     |
| Bare `/repos/my-project/.anything` | `my-project` | `/repos/my-project/.anything` |
| Bare `/repos/my-project/.git`      | `my-project` | `/repos/my-project`           |
| Bare `/repos/my-project.git`       | `my-project` | `/repos/my-project.git`       |

Git reports a bare directory named `.git` using its parent as the main
worktree anchor. Other bare directories are their own anchors. For example,
`worktree_dir: "../"` places checkouts beside `.bare`, but alongside
`my-project` for the `my-project/.git` layout.

Regular checkouts named `.my-project` or `my-project.git` keep those names.
A bare `my-project.git/.bare` uses its parent name `my-project.git` verbatim.
Without an explicit `worktree_dir`, the default directory is a sibling of
the anchor, named `<anchor-directory-name>__worktrees`.

Changing a resolved prefix does not rename existing windows or sessions;
close them before changing the prefix and reopen them afterward. Changing a
templated worktree directory affects new worktrees, not existing ones.

### Remotes

`remotes` defines the SSH servers that can run agents. See [remote servers](/guide/remote/) for setup and usage.

```yaml
# ~/.config/workmux/config.yaml
remotes:
  devbox:
    host: devbox
    path: ~/.workmux-node
    # isolation: container # optional: force Docker regardless of sandbox.enabled

placement: devbox
```

| Option                     | Description                                                                                                            | Default                   |
| -------------------------- | ---------------------------------------------------------------------------------------------------------------------- | ------------------------- |
| `remotes.<name>.host`      | SSH destination: an alias from `~/.ssh/config` or `user@host`                                                          | required                  |
| `remotes.<name>.path`      | Node root on the remote: `~`, a path starting with `~/` (expanded on the remote), or an absolute path                  | `~/.workmux-node`         |
| `remotes.<name>.isolation` | `container` forces Docker; `none` forces host execution. See [server or Docker](/guide/remote/setup/#server-or-docker) | follows `sandbox.enabled` |
| `remotes.<name>.binary`    | Local path to a Linux `workmux` binary to install instead of the matching release                                      | none                      |

`remotes` is global-only: in a project's `.workmux.yaml` it is ignored with a warning. Unknown keys under a remote are an error.

`placement` sets where `workmux add` creates agents when neither `--remote` nor `--local` is given. It can be set globally or per project; the project value wins. It can only name a remote from the global `remotes`, and it is ignored when no remotes are configured.

### Themes

The dashboard supports 12 color schemes, each with dark and light variants. Dark/light mode is auto-detected from your terminal background.

Press `T` (shift+t) in the dashboard to cycle through schemes. The selection persists to your global config (`~/.config/workmux/config.yaml`).

Available schemes: `default`, `emberforge`, `glacier-signal`, `obsidian-pop`, `slate-garden`, `phosphor-arcade`, `lasergrid`, `mossfire`, `night-sorbet`, `graphite-code`, `festival-circuit`, `teal-drift`.

```yaml
# Just a scheme name (auto-detect dark/light)
theme: emberforge

# Force a specific mode
theme:
  scheme: emberforge
  mode: light
```

#### Custom colors

You can override individual palette colors using the `custom` block. Custom colors are applied on top of the base scheme, so you can start from any built-in theme and tweak specific colors. Values can be hex colors (`"#51afef"`), named colors (`red`, `cyan`), or terminal color indices (`42`):

```yaml
theme:
  custom:
    bg: "#282c34"
    fg: "#bbc2cf"
    accent: "#51afef"
    success: "#98be65"
    warning: "#ECBE7B"
    error: "#ff6c6b"
```

You can also combine custom colors with a specific scheme and mode:

```yaml
theme:
  scheme: emberforge
  mode: dark
  custom:
    accent: "#51afef"
    danger: "#ff6c6b"
```

**Shorthand aliases:** `bg` for `current_row_bg`, `fg` for `text`, `error` for `danger`.

**All palette fields:** `current_row_bg`, `highlight_row_bg`, `current_worktree_fg`, `dimmed`, `text`, `border`, `help_border`, `help_muted`, `header`, `keycap`, `info`, `success`, `warning`, `danger`, `accent`.

Custom colors persist when cycling themes with `T`.

### Naming options

| Option            | Description                                 | Default |
| ----------------- | ------------------------------------------- | ------- |
| `worktree_naming` | How to derive names from branches           | `full`  |
| `worktree_prefix` | Prefix for worktree directories and windows | none    |

`worktree_naming` strategies:

- `full`: Use the full branch name (slashes become dashes)
- `basename`: Use only the part after the last `/` (e.g., `prj-123/feature` → `feature`)

### Panes

Define your multiplexer pane layout with the `panes` array. For multiple windows in session mode, use [windows](#windows) instead (they are mutually exclusive).

```yaml
panes:
  - command: <agent>
    name: agent
    focus: true
  - command: npm run dev
    name: dev
    split: horizontal
    size: 15
```

Each pane supports:

| Option       | Description                                                          | Default          |
| ------------ | -------------------------------------------------------------------- | ---------------- |
| `name`       | Pane display name (currently applied by the Zellij backend)          | ---              |
| `command`    | Command to run (see [agent placeholders](#agent-placeholders) below) | Shell            |
| `focus`      | Whether this pane receives focus                                     | `false`          |
| `zoom`       | Zoom pane to fullscreen (implies `focus: true`)                      | `false`          |
| `split`      | Split direction (`horizontal`, `vertical`, or Zellij-only `stacked`) | ---              |
| `size`       | Absolute size in lines/cells                                         | 50%              |
| `percentage` | Size as percentage (1-100)                                           | 50%              |
| `target`     | 0-based pane index to split from; defaults to most recent pane       | most recent pane |

Use `target` when a new pane should split from an earlier pane instead of the
one that was just created. This is useful for layouts with two panes across the
top and one full-width pane on the bottom.

```yaml
panes:
  - command: nvim
    focus: true
  - command: pnpm install && pnpm run dev
    split: vertical
    size: 15
  - command: <agent>
    split: horizontal
    target: 0
```

The example places `nvim` at the top left, the agent to its right, and the dev
server across the bottom. `target` must refer to a pane that already exists in
the same layout. For example, pane `2` can target `0` or `1`, but not `2` or any
later pane.

`size` is supported by tmux. Kitty and WezTerm do not provide a fixed-cell split operation. `percentage` is supported by tmux and WezTerm, and by Kitty when using the `splits` layout.

`split: stacked` is supported only with the Zellij backend. It creates the pane in a Zellij stack with the previous pane, or with the pane selected by `target`.

#### Agent placeholders

- `<agent>`: resolves to the configured agent (from `agent` config or `--agent` flag)
- `<agent:name>`: resolves to a named agent profile from global config

Named agent profiles can provide structured `command`, `args`, `env`, and `type` fields, including `env` values loaded with `from_env`. See [named agents](/guide/agents/#named-agents) for the full profile schema.

Built-in agents (`claude`, `gemini`, `agy`, `codex`, `copilot`, `opencode`, `kiro-cli`, `vibe`, `pi`, `omp`, `grok`, `devin`) are auto-detected when used as literal commands and receive prompt injection automatically, without needing the `<agent>` placeholder or a matching `agent` config:

```yaml
panes:
  - command: "claude --dangerously-skip-permissions"
    focus: true
  - command: "codex --yolo"
    split: vertical
```

Each agent receives the prompt (via `-p`/`-P`/`-e`) using the correct format for that agent. Auto-detection matches the executable name regardless of flags or path.

Antigravity CLI support covers command detection, prompt injection, and status tracking through lifecycle hooks installed by `workmux setup`.

### Named layouts

Define reusable pane arrangements in the `layouts` map and select one at add-time with `-l/--layout`:

```yaml
layouts:
  design:
    panes:
      - command: <agent>
        focus: true
      - command: <agent:codex>
        split: vertical
  review:
    panes:
      - command: <agent>
```

```bash
workmux add my-feature -l design
```

When `-l` is used, the layout's `panes` replace the top-level `panes` for that worktree. All other config (hooks, files, agent, etc.) comes from the top-level as usual. The `-l` flag cannot be combined with `--agent`.

### Windows

When using [session mode](/guide/session-mode/), you can configure multiple windows per session using the `windows` array. This is mutually exclusive with the top-level `panes` config. See [multiple windows per session](/guide/session-mode/#multiple-windows-per-session) for full details.

```yaml
mode: session
windows:
  - name: editor
    panes:
      - command: <agent>
        focus: true
      - split: horizontal
        size: 20
  - name: tests
    panes:
      - command: just test --watch
```

### File operations

New worktrees are clean checkouts with no gitignored files (`.env`, `node_modules`, etc.). Use `files` to automatically copy or symlink what each local worktree needs:

```yaml
files:
  copy:
    - .env
  symlink:
    - .next/cache # Share build cache across worktrees
```

Both `copy` and `symlink` accept glob patterns.

Remote workspaces use independent `remote_files.copy` and `remote_files.symlink` lists, with no fallback to `files`. By default, only the Git checkout is transferred. Explicitly select any supplemental files you need remotely:

```yaml
remote_files:
  copy:
    - .env
    - CLAUDE.local.md
```

These lists follow the same config-relative path and `"<global>"` merge rules as `files`. Remote symlink sources are uploaded once and shared, not synchronized. See [Remote supplemental files](/guide/remote/setup/#supplemental-files) for cache behavior and disabling inherited transfers.

To re-apply file operations to existing worktrees (e.g., after updating the config), use [`workmux sync-files`](/reference/commands/sync-files/).

### Lifecycle hooks

Run commands at specific points in the worktree lifecycle, such as installing dependencies or running database migrations. All hooks run with the **worktree directory** as the working directory (or the nested config directory for [nested configs](/guide/monorepos/#nested-configuration)) and receive environment variables: `WM_HANDLE`, `WM_WORKTREE_PATH`, `WM_PROJECT_ROOT`, `WM_CONFIG_DIR`.

`hook_shell` is an argv list containing the executable followed by its arguments. Workmux appends each hook command as the final argument. It defaults to `["bash", "-c"]` for compatibility. To select a specific Bash installation on macOS, set the machine-specific path in your global configuration:

```yaml
hook_shell: ["/opt/homebrew/bin/bash", "-c"]
```

A project can override the complete `hook_shell` argv in `.workmux.yaml`; when omitted, it inherits the global value. The argv must contain a non-empty executable. Workmux reports the configured executable when it cannot be launched. Shell flags such as error handling or login behavior are applied only when included explicitly in `hook_shell` or the hook command. Remote workspaces run hooks with `bash -c` when `hook_shell` names an absolute path, since that path refers to a local program; see [What the server uses from your config](/guide/remote/setup/#what-the-server-uses-from-your-config).

| Hook          | When it runs                                      | Additional env vars                  |
| ------------- | ------------------------------------------------- | ------------------------------------ |
| `post_create` | After worktree creation, before tmux window opens | -                                    |
| `pre_merge`   | Before merging (aborts on failure)                | `WM_BRANCH_NAME`, `WM_TARGET_BRANCH` |
| `pre_remove`  | Before worktree removal (aborts on failure)       | -                                    |

`WM_PROJECT_ROOT` points to the repository's main worktree, regardless of where the selected config is stored. `WM_CONFIG_DIR` points to the corresponding config directory in the new worktree, which may differ from `WM_WORKTREE_PATH` when using nested configs.

Example:

```yaml
post_create:
  - direnv allow

pre_merge:
  - just check
```

In Node.js projects, `pre_remove` defaults to a fast `node_modules` cleanup, and defining your own commands replaces that default. Use `"<cleanup-node-modules>"` to keep it alongside them:

```yaml
pre_remove:
  - cp -r test-results/ "$WM_PROJECT_ROOT/artifacts/$WM_HANDLE/"
  - "<cleanup-node-modules>"
```

### Agent status icons

Customize the icons shown in tmux window names:

```yaml
status_icons:
  working: "🤖" # Agent is processing
  waiting: "💬" # Agent needs input (auto-clears on focus)
  done: "✅" # Agent finished (auto-clears on focus)
```

You can use tmux style codes for colored icons in both the tmux status bar and the dashboard:

```yaml
status_icons:
  done: "#[fg=#a6e3a1]󰄴#[fg=default]"
```

Supported tmux style attributes: `fg=`, `bg=`, `default`. Colors can be hex (`#a6e3a1`), named (`red`, `green`, etc.), or indexed (`colour196`).

Set `status_format: false` to disable automatic tmux format modification.

### Desktop notifications

Show a desktop notification when an agent needs input or finishes:

```yaml
# ~/.config/workmux/config.yaml
notifications:
  desktop: [waiting, done]
  delay_seconds: 1
```

| Option                        | Description                                                                 | Default |
| ----------------------------- | --------------------------------------------------------------------------- | ------- |
| `notifications.desktop`       | Events that notify: `waiting`, `done`, or both. Empty sends none.           | `[]`    |
| `notifications.delay_seconds` | Seconds an agent must stay in that state first. `0` is immediate. Max 3600. | `1`     |

`notifications` is global-only: in a project's `.workmux.yaml` it is ignored with a warning. See [desktop notifications](/guide/status-tracking/#desktop-notifications) for when they fire.

### Auto-name configuration

Configure LLM-based branch name generation for the `--auto-name` (`-A`) flag:

```yaml
auto_name:
  command: "claude -p" # Use a custom command instead of the inferred default
  model: "gemini-2.5-flash-lite"
  background: true
  system_prompt: "Generate a kebab-case git branch name."
```

The command used for branch name generation is resolved in this order:

1. `auto_name.command` is set: uses that command as-is
2. `agent` is a known agent (`claude`, `gemini`, `agy`, `codex`, `opencode`, `kiro-cli`, `vibe`, `pi`, `omp`): uses the agent's CLI with a fast/cheap model automatically
3. Neither: falls back to the `llm` CLI (requires installation)

To override back to `llm` when an agent is configured, set `auto_name.command: "llm"`.

| Option          | Description                                                      | Default                    |
| --------------- | ---------------------------------------------------------------- | -------------------------- |
| `command`       | Command for branch name generation (overrides agent profile)     | Agent profile or `llm` CLI |
| `model`         | LLM model to use with the `llm` CLI (ignored when `command` set) | `llm`'s default            |
| `background`    | Always run in background when using `--auto-name`                | `false`                    |
| `system_prompt` | Custom system prompt for branch name generation                  | Built-in prompt            |

See [`workmux add --auto-name`](/reference/commands/add/#automatic-branch-name-generation) for usage details.

## Default behavior

- Worktrees are created in `<project>__worktrees` as a sibling directory to your project by default
- If no `panes` configuration is defined, workmux provides opinionated defaults:
  - For projects with a `CLAUDE.md` file: Opens the configured agent (see `agent` option) in the first pane, defaulting to `claude` if none is set.
  - For all other projects: Opens your default shell.
  - Both configurations include a second pane split horizontally
- `post_create` commands are optional and only run if you configure them

## Automatic setup with panes

Use the `panes` configuration to automate environment setup. Unlike `post_create` hooks which must finish before the tmux window opens, pane commands execute immediately _within_ the new window.

This can be used for:

- **Installing dependencies**: Run `npm install` or `cargo build` in a focused pane to monitor progress.
- **Starting services**: Launch dev servers, database containers, or file watchers automatically.
- **Running agents**: Initialize AI agents with specific context.

Since these run in standard tmux panes, you can interact with them (check logs, restart servers) just like a normal terminal session.

:::tip
Running dependency installation (like `pnpm install`) in a pane command rather than `post_create` has a key advantage: you get immediate access to the tmux window while installation runs in the background. With `post_create`, you'd have to wait for the install to complete before the window even opens. This also means AI agents can start working immediately in their pane while dependencies install in parallel.
:::

```yaml
panes:
  # Pane 1: Install dependencies, then start dev server
  - command: pnpm install && pnpm run dev

  # Pane 2: AI agent
  - command: <agent>
    split: horizontal
    focus: true
```
