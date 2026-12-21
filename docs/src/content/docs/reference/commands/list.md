---
title: "list"
description: List all git worktrees with their agent, window, and merge status
---

Lists git worktrees with their agent status, multiplexer window status, and merge status. Alias: `ls`

```bash
workmux list [options] [worktree-or-branch...]
```

## Arguments

| Argument             | Description                                                                                     |
| -------------------- | ----------------------------------------------------------------------------------------------- |
| `worktree-or-branch` | Filter by worktree handle (directory name) or branch name. Multiple values supported. Optional. |

## Options

| Flag      | Description                                                                                                                                                                                    |
| --------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `--all`   | Include worktrees from every repository represented by a tracked agent in the current multiplexer instance. Repositories without tracked agents cannot be discovered.                          |
| `--pr`    | Show GitHub pull request or GitLab merge request status for each worktree. Requires an authenticated `gh` (GitHub) or `glab` 1.37 or newer (GitLab).                                           |
| `--forge` | Select `github` or `gitlab` for all listed repositories. Requires `--pr`.                                                                                                                      |
| `--json`  | Output as JSON. Produces a JSON array with `project`, `project_path`, `handle`, `branch`, `path`, `is_main`, `mode`, `has_uncommitted_changes`, `is_open`, `agent_statuses`, and `created_at`. |

## Examples

```bash
# List all worktrees
workmux list

# List with PR status
workmux list --pr

# List merge requests on a self-hosted GitLab instance
workmux list --pr --forge gitlab

# Detect the forge separately for each tracked project
workmux list --all --pr

# Output tracked projects as one JSON response
workmux list --all --json

# Filter to a specific worktree
workmux list my-feature

# Filter to multiple worktrees
workmux list feature-auth feature-api
```

## Pull and merge requests

With `--pr`, workmux checks each local repository's `origin`. It uses GitLab for `gitlab.com` and GitHub otherwise. For self-hosted GitLab, pass `--forge gitlab`. With `--all`, an explicit forge applies to every project.

The PR column shows GitHub numbers as `#42` and GitLab numbers as `!42`. The symbols are ● open, ○ draft, ◆ merged and × closed, or their Nerd Font equivalents. A dash means no match or an unavailable lookup. JSON output skips these lookups and keeps the same fields.

Workmux checks up to 200 recent merge requests targeting `origin`. When `workmux add --pr` creates a branch, it records the exact MR in the branch's local Git configuration. This also works for forks and custom names. A missing MR or conflicting upstream leaves the row blank (`-`).

For branches without a recorded MR, workmux matches the upstream branch, falling back to the local name when there is no upstream or it tracks the default branch on `origin`. Open requests take priority, followed by the highest MR number. For other upstream remotes on the same host, workmux looks up the source project once per remote to distinguish forks with identical branch names.

## Remote workspaces

Workspaces on [remote servers](/guide/remote/) are listed alongside local worktrees. Their path names the remote instead of a local directory, with a note while a workspace is still being set up, has a merge or cleanup in progress, or its remote can't be reached. AGENT and UNMERGED come from the remote's last known state, and AGENT says when the agent's session ended, for example `exited (host rebooted)`. In JSON output, they carry a `remote` field with the remote's name, `path` is the worktree's path on the remote, and `agent_statuses` and `has_uncommitted_changes` describe the remote worktree. Local worktrees have no `remote` field.

## Example output

```
BRANCH      AGE  AGENT  MUX  UNMERGED  PATH
main        -    -      -    -         ~/project
user-auth   2h   🤖     ✓    -         ~/project__worktrees/user-auth
bug-fix     3d   ✅     ✓    ●         ~/project__worktrees/bug-fix
api-work    1w   -      ✓    -         ~/project__worktrees/api-work
```

## Key

- AGE column shows how old the worktree is, based on directory creation time. Uses compact units: `m`, `h`, `d`, `w`, `mo`, `y`. Shows `-` for the main worktree or when creation time is unavailable.
- AGENT column shows the current agent status using [status icons](/guide/status-tracking/):
  - `🤖` = agent is working
  - `💬` = agent is waiting for user input
  - `✅` = agent finished
  - When multiple agents run in one worktree, shows a count (e.g., `2🤖 1✅`)
  - When stdout is piped (e.g., by a script or agent), text labels are used instead: `working`, `waiting`, `done`
- `✓` in MUX column = multiplexer window exists for this worktree
- `●` in UNMERGED column = branch has commits not merged into main
- `-` = not applicable
