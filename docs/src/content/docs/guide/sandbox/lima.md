---
title: "Lima VM backend"
description: Run agents in isolated Lima virtual machines
---

workmux can use [Lima](https://lima-vm.io/) VMs for sandboxing, where each project runs in its own virtual machine with a separate kernel.

## Setup

### 1. Install Lima

```bash
brew install lima
```

### 2. Enable in config

```yaml
# ~/.config/workmux/config.yaml or .workmux.yaml
sandbox:
  enabled: true
  backend: lima
```

Lima uses broad writable host mounts. On first use, workmux explains that Lima
cannot isolate Git control files from writable Git data and asks for explicit
acceptance. For unattended startup, set the acceptance in trusted config:

```yaml
sandbox:
  backend: lima
  lima:
    accept_reduced_git_metadata_isolation: true
```

Docker, Podman, and Apple Container enforce a stronger boundary around host Git
control files.

## Configuration

Lima-specific settings are nested under `sandbox.lima`:

```yaml
sandbox:
  enabled: true
  backend: lima
  env_passthrough:
    - GITHUB_TOKEN
    - ANTHROPIC_API_KEY
  env:
    GH_TOKEN: ghp_xxxxxxxxxxxx
  lima:
    isolation: project # default: one VM per git repository
    cpus: 8
    memory: 8GiB
    provision: |
      sudo apt-get install -y ripgrep fd-find jq
```

| Option                                       | Default            | Description                                                                                                                 |
| -------------------------------------------- | ------------------ | --------------------------------------------------------------------------------------------------------------------------- |
| `backend`                                    | `container`        | Set to `lima` for VM sandboxing                                                                                             |
| `lima.isolation`                             | `project`          | `project` (one VM per repo) or `shared` (single global VM)                                                                  |
| `lima.projects_dir`                          | -                  | Required for `shared` isolation: parent directory of all projects                                                           |
| `image`                                      | Debian 13          | Custom qcow2 image URL or `file://` path. **Global config only.**                                                           |
| `lima.skip_default_provision`                | `false`            | Skip built-in provisioning (system deps + tool install)                                                                     |
| `lima.accept_reduced_git_metadata_isolation` | `false`            | Accept Lima's reduced Git metadata guarantee without an interactive prompt                                                  |
| `lima.cpus`                                  | `4`                | Number of CPUs for Lima VMs                                                                                                 |
| `lima.memory`                                | `4GiB`             | Memory for Lima VMs                                                                                                         |
| `lima.disk`                                  | `100GiB`           | Disk size for Lima VMs                                                                                                      |
| `lima.provision`                             | -                  | Custom user-mode shell script run once at VM creation after built-in steps                                                  |
| `toolchain`                                  | `auto`             | Toolchain mode: `auto` (detect devbox.json/devenv.nix/flake.nix), `off`, `devbox`, `devenv`, or `flake`                     |
| `host_commands`                              | `[]`               | Commands to proxy from guest to host via RPC (see [shared features](/guide/sandbox/features/#host-command-proxying))        |
| `env_passthrough`                            | `["GITHUB_TOKEN"]` | Environment variables to pass through to the VM. **Global config only.**                                                    |
| `env`                                        | `{}`               | Environment variables to set with explicit values (unlike `env_passthrough` which reads from host). **Global config only.** |
| `extra_mounts`                               | `[]`               | Additional host paths to mount (see [shared features](/guide/sandbox/features/#extra-mounts)). **Global config only.**      |

VM resource and provisioning settings (`isolation`, `projects_dir`, `cpus`, `memory`, `disk`, `provision`, `skip_default_provision`) are nested under `lima`. Settings shared by both backends (`toolchain`, `host_commands`, `env_passthrough`, `env`, `image`, `target`) remain at the `sandbox` level. Container-specific settings (`runtime`) are nested under `container`.

## Git metadata boundary

Lima mounts project directories writable into a VM whose guest user can gain
root privileges. Lima's mount model cannot make selected Git policy files
read-only while leaving refs, objects, indexes, and worktree files writable with
a boundary that guest root cannot undo. The guest can therefore modify common
Git config, hooks, linked-worktree pointers, config includes, and submodule Git
metadata that host Git may later consume. Configured content filters, merge
drivers, and credential helpers can execute as the host user during those Git
operations.

Workmux requires explicit acceptance once per Lima VM. The acknowledgement lives
in the host-only
`~/.local/state/workmux/lima-acknowledgements/git-metadata-isolation-v1/`
directory, outside paths mounted into the guest. Non-interactive startup fails unless
`lima.accept_reduced_git_metadata_isolation` is true. Use Docker, Podman, or
Apple Container when host Git metadata must be protected from the guest.

## How it works

When using the Lima backend, each sandboxed pane runs a supervisor process (`workmux sandbox run`) that:

1. Ensures the Lima VM is running (creates it on first use)
2. Starts a TCP RPC server on a random port
3. Runs the agent command inside the VM via `limactl shell`
4. Handles RPC requests from the guest workmux binary

The guest VM connects back to the host via `host.lima.internal` (Lima's built-in hostname) to send RPC requests like status updates and agent spawning.

### VM naming scheme

VMs are named deterministically based on the isolation level:

- **Project isolation** (default): `wm-<project>-<hash>` (e.g., `wm-myproject-a1b2c3d4`). The project name (up to 18 characters) is included for readability in `limactl list`.
- **Shared isolation**: `wm-<hash>` (e.g., `wm-5f6g7h8i`). A single global VM is used for all projects.

### Auto-start behavior

VMs are created on first use and started automatically when needed. If a VM already exists but is stopped, workmux restarts it. You don't need to manage VM lifecycle manually during normal use.

## Provisioning

### Default provisioning

When a VM is first created, workmux runs two built-in provisioning steps:

**System provision** (as root):

- Installs `curl`, `ca-certificates`, `git`, `xz-utils`

**User provision:**

- Installs the configured agent CLI (based on the `agent` setting)
- Installs [workmux](https://github.com/raine/workmux)
- Installs [Nix](https://nixos.org/) and [Devbox](https://www.jetify.com/devbox) or [devenv](https://devenv.sh/) (only when the project has `devbox.json`, `devenv.nix` or `flake.nix`, or `toolchain` is explicitly set to `devbox`, `devenv` or `flake`). devenv is installed instead of Devbox when the project uses devenv.

The agent CLI installed depends on your `agent` configuration:

| Agent              | What gets installed                        |
| ------------------ | ------------------------------------------ |
| `claude` (default) | Claude Code CLI via `claude.ai/install.sh` |
| `codex`            | Codex package from GitHub releases         |
| `gemini`           | Node.js + Gemini CLI via npm               |
| `opencode`         | OpenCode binary via `opencode.ai/install`  |
| `pi`               | Pi CLI via npm                             |
| `omp`              | Oh My Pi CLI via Bun + Python              |

Codex needs the whole Codex package, which VMs created by older workmux versions don't have. Codex also needs to be 0.156 or newer (see [Agent flags](/guide/sandbox/features/#agent-flags)). Recreate such a VM with `workmux sandbox prune`.

Changing the `agent` setting after VM creation has no effect on existing VMs. Recreate the VM with `workmux sandbox prune` to provision with a different agent.

### Authentication

Agent credentials are shared between the host and VM. See [Credentials](/guide/sandbox/features/#credentials) for the per-agent mount table.

**Lima-specific notes:**

- Claude stores auth in macOS Keychain, which is not accessible from the Linux VM. You need to authenticate Claude separately inside the VM.
- Gemini, Codex, and OpenCode use file-based credentials that work automatically if you've authenticated on the host.
- workmux seeds a minimal `~/.claude.json` inside the VM with onboarding marked as complete. This is stored per-VM in `~/.local/state/workmux/lima/<vm-name>/` and prevents the onboarding flow from triggering on each VM creation.
- The credential mount is determined by the `agent` setting at VM creation time. If you switch agents, recreate the VM with `workmux sandbox prune` to get the correct mount.

### Custom provisioning

The `provision` field accepts a shell script that runs as a third provisioning step during VM creation, after the built-in steps. Use it to customize the VM environment for your project.

The script runs in `user` mode. Use `sudo` for system-level commands.

```yaml
sandbox:
  backend: lima
  lima:
    provision: |
      # Install extra CLI tools
      sudo apt-get install -y ripgrep fd-find jq

      # Install Node.js via nvm
      curl -o- https://raw.githubusercontent.com/nvm-sh/nvm/v0.40.3/install.sh | bash
      export NVM_DIR="$HOME/.nvm"
      . "$NVM_DIR/nvm.sh"
      nvm install 22
```

**Important:**

- Provisioning only runs when the VM is first created. Changing the `agent` setting or provision script has no effect on existing VMs. Recreate the VM with `workmux sandbox prune` to apply changes.
- With `lima.isolation: shared`, only the first project to create the VM gets its agent installed and provision script run. Use `lima.isolation: project` (default) if different projects use different agents or need different provisioning.
- The built-in system step runs `apt-get update` before the custom script, so package lists are already available.

### Custom images

You can use a pre-built qcow2 image to skip provisioning entirely, reducing VM creation time from minutes to seconds. This is useful when you want every VM to start from an identical, known-good state.

```yaml
sandbox:
  backend: lima
  image: file:///Users/me/.lima/images/workmux-golden.qcow2
  lima:
    skip_default_provision: true
```

When `image` is set, it replaces the default Debian 13 genericcloud image. The value can be a `file://` path to a local qcow2 image or an HTTP(S) URL.

When `skip_default_provision` is true, the built-in provisioning steps are skipped:

- System provision (apt-get install of curl, ca-certificates, git)
- User provision (agent CLI, workmux, Nix/Devbox/devenv)

Custom `provision` scripts still run even when `skip_default_provision` is true, so you can layer additional setup on top of a pre-built image.

#### Creating a pre-built image

1. Create a VM with default provisioning and let it fully provision:

   ```yaml
   sandbox:
     backend: lima
     lima:
       provision: |
         sudo apt-get install -y ripgrep fd-find jq
   ```

2. After the VM is running, stop it:

   ```bash
   limactl stop wm-yourproject-abc12345
   ```

3. Export the disk image (flattens base + changes into a single file):

   ```bash
   mkdir -p ~/.lima/images
   qemu-img convert -O qcow2 \
     ~/.lima/wm-yourproject-abc12345/diffdisk \
     ~/.lima/images/workmux-golden.qcow2
   ```

4. Update your config to use the pre-built image:

   ```yaml
   sandbox:
     backend: lima
     image: file:///Users/me/.lima/images/workmux-golden.qcow2
     lima:
       skip_default_provision: true
   ```

New VMs will now boot from the snapshot with everything pre-installed.

## Nix, Devbox and devenv toolchain

The Lima backend has built-in support for [Nix](https://nixos.org/), [Devbox](https://www.jetify.com/devbox) and [devenv](https://devenv.sh/) to provide declarative, cached toolchain management inside VMs. For the container backend, use a [custom Dockerfile](/guide/sandbox/container/#custom-images) to install project-specific tools, or use [`host_commands`](/guide/sandbox/features/#host-command-proxying) to proxy commands from the container to the host's toolchain environment.

By default (`toolchain: auto`), workmux checks for `devbox.json`, `devenv.nix` or `flake.nix` in the project root and wraps agent commands in the appropriate environment:

- **Devbox**: Commands run via `devbox run -- <command>`
- **devenv**: Commands run via `devenv shell -- bash -c '<command>'`
- **Nix flakes**: Commands run via `nix develop --command bash -c '<command>'`

If several exist, the priority is Devbox, then devenv, then Nix flakes. For devenv, workmux also looks for `devenv.nix` in parent directories, up to the root of the Git checkout, so a project in a monorepo subdirectory works when the agent starts below it.

### Example: Rust project with Devbox

Add a `devbox.json` to your project root:

```json
{
  "packages": ["rustc@latest", "cargo@latest", "just@latest", "ripgrep@latest"]
}
```

When workmux creates a sandbox, the agent automatically has access to `rustc`, `cargo`, `just`, and `rg` without any provisioning scripts.

### Example: Node.js project with Devbox

```json
{
  "packages": ["nodejs@22", "yarn@latest"],
  "shell": {
    "init_hook": ["echo 'Node.js environment ready'"]
  }
}
```

### Example: Rust project with devenv

Add a `devenv.nix` to your project root:

```nix
{ pkgs, ... }:
{
  languages.rust.enable = true;
  packages = [ pkgs.just pkgs.ripgrep ];
}
```

When workmux creates a sandbox, the agent runs inside `devenv shell`. The first session in a worktree evaluates the environment, which can take a while; later sessions reuse it. The devenv TUI is turned off for these sessions (`DEVENV_TUI=false`) so it doesn't compete with the agent for the terminal.

devenv keeps its per-project state in `.devenv/` inside the project, and the VM sees the same files as the host. To keep the VM's Linux state away from the host's own `.devenv`, workmux mounts a VM-local directory (`~/.cache/workmux/devenv/<hash>`, one per project path) over `.devenv` inside the VM when a session starts. This needs `sudo` in the VM, which Lima VMs provide by default. If the mount fails, the session does not start. The host sees an empty `.devenv` directory.

### Disabling toolchain integration

To disable auto-detection (e.g., if your project has a `devbox.json` that should not be used in the sandbox):

```yaml
sandbox:
  backend: lima
  toolchain: off
```

This skips Nix, Devbox and devenv installation during provisioning and disables runtime toolchain wrapping.

To force a specific toolchain mode regardless of which config files exist:

```yaml
sandbox:
  backend: lima
  toolchain: devbox # or: devenv, flake
```

### How it works

Nix and Devbox (or devenv) are installed during VM provisioning only when needed (when `devbox.json`, `devenv.nix` or `flake.nix` exists in the project, or `toolchain` is explicitly set). Tools declared in these files are downloaded as pre-built binaries from the Nix binary cache, so no compilation is needed.

The `/nix/store` persists inside the VM across sessions, so subsequent activations are instant. If the VM is pruned with `workmux sandbox prune`, packages will be re-downloaded on next use.

### Toolchain vs provisioning

Use **toolchain** (`devbox.json`/`devenv.nix`/`flake.nix`) for project-specific development tools like compilers, linters, and build tools. Changes take effect on the next sandboxed session without recreating the VM.

Use **provisioning** for one-time VM setup like system packages, shell configuration, or services that need to run as root. Provisioning only runs on VM creation.

## VM management

### Cleaning up unused VMs

Use the `prune` command to delete unused Lima VMs created by workmux:

```bash
workmux sandbox prune
```

This command:

- Lists all Lima VMs with the `wm-` prefix (workmux VMs)
- Shows details for each VM: name, status, size, age, and last accessed time
- Displays total disk space used
- Prompts for confirmation before deletion

**Force deletion without confirmation:**

```bash
workmux sandbox prune --force
```

**Example output:**

```
Found 2 workmux Lima VM(s):

1. wm-myproject-bbeb2cbf (Running)
   Age: 2 hours ago
   Last accessed: 5 minutes ago

2. wm-another-proj-d1370a2a (Stopped)
   Age: 1 day ago
   Last accessed: 1 day ago

Delete all these VMs? [y/N]
```

Lima VMs are stored in `~/.lima/<name>/`.

### Stopping VMs

When using the Lima backend, you can stop running VMs to free up system resources:

```bash
# Interactive mode - shows list of running VMs
workmux sandbox stop

# Stop a specific VM
workmux sandbox stop wm-myproject-abc12345

# Stop all workmux VMs
workmux sandbox stop --all

# Skip confirmation (useful for scripts)
workmux sandbox stop --all --yes
```

This is useful when you want to:

- Free up CPU and memory resources
- Reduce battery usage on laptops
- Clean up after finishing work

The VMs will automatically restart when needed for new worktrees.
