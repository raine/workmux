//! Lima configuration YAML generation.

use anyhow::Result;
use serde_yaml::Value;

use super::mounts::Mount;
use crate::config::SandboxConfig;
use crate::sandbox::toolchain::DetectedToolchain;

/// Install Nix (needs root for /nix). Prerequisite for the Devbox and devenv installs.
const NIX_INSTALL: &str = r#"
# Install Nix via Determinate Systems installer (needs root for /nix)
if ! command -v nix >/dev/null 2>&1; then
    curl --proto '=https' --tlsv1.2 -sSf -L https://install.determinate.systems/nix | \
      sudo sh -s -- install linux --init none --no-confirm
    # Single-user VM: make nix store writable by the user so nix/devbox
    # can install packages without root
    sudo chown -R "$(id -u):$(id -g)" /nix
fi

# Source nix profile for this script and future login shells
if [ -f /nix/var/nix/profiles/default/etc/profile.d/nix-daemon.sh ]; then
    . /nix/var/nix/profiles/default/etc/profile.d/nix-daemon.sh
fi
if ! grep -q 'nix-daemon.sh' ~/.profile 2>/dev/null; then
    echo '. /nix/var/nix/profiles/default/etc/profile.d/nix-daemon.sh' >> ~/.profile
fi
"#;

const DEVBOX_INSTALL: &str = r#"
# Install Devbox (needs root for /usr/local/bin)
if ! command -v devbox >/dev/null 2>&1; then
    curl -fsSL https://get.jetify.com/devbox | sudo bash -s -- -f
    # Launcher script has execute-only perms; bash needs read permission
    sudo chmod +r /usr/local/bin/devbox
    # Trigger download of the real binary during provisioning
    devbox version
fi
"#;

/// Install devenv as a GC-rooted build linked into ~/.local/bin, which is on
/// the PATH of agent sessions (see `run_lima`). Not `nix profile install`: that
/// would depend on where the profile's bin directory ends up on PATH.
const DEVENV_INSTALL: &str = r#"
# Install devenv
if ! command -v devenv >/dev/null 2>&1; then
    mkdir -p "$HOME/.local/bin" "$HOME/.local/share/workmux"
    nix build nixpkgs#devenv --out-link "$HOME/.local/share/workmux/devenv"
    ln -sfn "$HOME/.local/share/workmux/devenv/bin/devenv" "$HOME/.local/bin/devenv"
    "$HOME/.local/bin/devenv" version
fi
"#;

/// Generate the shell commands to install a specific agent in a Lima VM.
///
/// Each agent has different install requirements mirroring the container
/// Dockerfiles. Unknown agents get a no-op comment.
fn lima_install_script_for_agent(agent: &str) -> String {
    match agent {
        "claude" => r#"# Install Claude Code CLI
curl -fsSL https://claude.ai/install.sh | bash

# Symlink Claude config from mounted state directory (seeded from host)
# This preserves onboarding state, tips history, etc. across VM recreations
ln -sfn "$HOME/.workmux-state/.claude.json" "$HOME/.claude.json"
"#
        .to_string(),

        "codex" => r#"# Install the Codex package from GitHub releases (use musl for glibc
# compatibility). Codex needs the whole package next to its binary (helper
# binaries, codex-package.json). It goes outside ~/.codex, which is mounted
# from the host.
ARCH=$(uname -m)
if [ "$ARCH" != "aarch64" ]; then ARCH="x86_64"; fi
TAG=$(curl -fsSLI -o /dev/null -w '%{url_effective}' https://github.com/openai/codex/releases/latest)
BASE="https://github.com/openai/codex/releases/download/${TAG##*/}"
ASSET="codex-package-${ARCH}-unknown-linux-musl.tar.gz"
CODEX_TMP=$(mktemp -d)
curl -fsSLo "$CODEX_TMP/$ASSET" "$BASE/$ASSET"
curl -fsSLo "$CODEX_TMP/SHA256SUMS" "$BASE/codex-package_SHA256SUMS"
grep -E "^[0-9a-f]{64}  ${ASSET}\$" "$CODEX_TMP/SHA256SUMS" > "$CODEX_TMP/expected"
(cd "$CODEX_TMP" && sha256sum -c expected)
mkdir -p "$HOME/.local/share/codex" "$HOME/.local/bin"
tar xzf "$CODEX_TMP/$ASSET" -C "$HOME/.local/share/codex"
rm -rf "$CODEX_TMP"
ln -sfn "$HOME/.local/share/codex/bin/codex" "$HOME/.local/bin/codex"
"$HOME/.local/bin/codex" --version
"#
        .to_string(),

        "gemini" => r#"# Install Node.js (required for Gemini CLI)
curl -fsSL https://deb.nodesource.com/setup_22.x | sudo -E bash -
sudo apt-get install -y --no-install-recommends nodejs

# Install Gemini CLI
sudo npm install -g @google/gemini-cli
"#
        .to_string(),

        "opencode" => r#"# Install OpenCode
curl -fsSL https://opencode.ai/install | bash
mkdir -p "$HOME/.local/bin"
[ -x "$HOME/.opencode/bin/opencode" ] && ln -sfn "$HOME/.opencode/bin/opencode" "$HOME/.local/bin/opencode"
"#
        .to_string(),

        "pi" => r#"# Install Node.js (required for pi coding agent CLI)
curl -fsSL https://deb.nodesource.com/setup_22.x | sudo -E bash -
sudo apt-get install -y --no-install-recommends nodejs

# Install pi coding agent CLI to /usr/local (avoids sudo permission issues)
sudo mkdir -p /usr/local/bin /usr/local/lib/node_modules
npm config set prefix /usr/local
npm install -g --ignore-scripts @earendil-works/pi-coding-agent
"#
        .to_string(),

        "omp" => r#"# Install Python and Bun (required for oh-my-pi)
sudo apt-get install -y --no-install-recommends python3 python3-pip python3-venv unzip
export BUN_INSTALL="$HOME/.bun"
curl -fsSL https://bun.sh/install | bash -s "bun-v1.3.14"
export PATH="$BUN_INSTALL/bin:$PATH"
sudo ln -sfn "$BUN_INSTALL/bin/bun" /usr/local/bin/bun

# Install oh-my-pi CLI
bun install -g @oh-my-pi/pi-coding-agent
sudo ln -sfn "$BUN_INSTALL/bin/omp" /usr/local/bin/omp
"#
        .to_string(),

        other => format!("# No built-in install script for agent: {other}\n\
                          # Use sandbox.lima.provision to install it manually.\n"),
    }
}

/// Generate Lima configuration YAML.
///
/// The `agent` parameter determines which CLI tool is installed during
/// provisioning (e.g. "claude", "codex", "gemini", "opencode").
///
/// The `toolchain` determines which Nix-based tools are installed: nothing for
/// `None`, Nix and devenv for `Devenv`, Nix and Devbox otherwise.
pub fn generate_lima_config(
    _instance_name: &str,
    mounts: &[Mount],
    sandbox_config: &SandboxConfig,
    agent: &str,
    toolchain: &DetectedToolchain,
) -> Result<String> {
    let mut config = serde_yaml::Mapping::new();

    // Use custom image if configured, otherwise default to minimal Debian 13
    // Debian genericcloud images are ~330MB vs Ubuntu's ~600MB
    let arch = std::env::consts::ARCH;
    let image_arch = if arch == "aarch64" || arch == "arm64" {
        "aarch64"
    } else {
        "x86_64"
    };

    let mut image_config = serde_yaml::Mapping::new();
    if let Some(custom_image) = &sandbox_config.image {
        image_config.insert("location".into(), custom_image.as_str().into());
    } else {
        let default_url = if image_arch == "aarch64" {
            "https://cloud.debian.org/images/cloud/trixie/latest/debian-13-genericcloud-arm64.qcow2"
        } else {
            "https://cloud.debian.org/images/cloud/trixie/latest/debian-13-genericcloud-amd64.qcow2"
        };
        image_config.insert("location".into(), default_url.into());
        image_config.insert("arch".into(), image_arch.into());
    }

    config.insert("images".into(), vec![Value::Mapping(image_config)].into());

    // Use VZ backend on macOS (fastest), QEMU on Linux
    #[cfg(target_os = "macos")]
    {
        config.insert("vmType".into(), "vz".into());

        // Enable Rosetta for x86 binaries on ARM (use new nested format)
        if arch == "aarch64" || arch == "arm64" {
            let mut rosetta = serde_yaml::Mapping::new();
            rosetta.insert("enabled".into(), true.into());
            rosetta.insert("binfmt".into(), true.into());

            let mut vz = serde_yaml::Mapping::new();
            vz.insert("rosetta".into(), rosetta.into());

            let mut vm_opts = serde_yaml::Mapping::new();
            vm_opts.insert("vz".into(), vz.into());

            config.insert("vmOpts".into(), vm_opts.into());
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        config.insert("vmType".into(), "qemu".into());
    }

    // Resource allocation
    config.insert(
        "cpus".into(),
        Value::Number(sandbox_config.lima.cpus().into()),
    );
    config.insert("memory".into(), sandbox_config.lima.memory().into());
    config.insert("disk".into(), sandbox_config.lima.disk().into());

    // CRITICAL: Disable containerd (saves 30-40 seconds boot time)
    let mut containerd = serde_yaml::Mapping::new();
    containerd.insert("system".into(), false.into());
    containerd.insert("user".into(), false.into());
    config.insert("containerd".into(), containerd.into());

    // Generate mounts
    let mount_list: Vec<Value> = mounts
        .iter()
        .map(|m| {
            let mut mount_config = serde_yaml::Mapping::new();
            mount_config.insert(
                "location".into(),
                m.host_path.to_string_lossy().to_string().into(),
            );
            mount_config.insert("writable".into(), (!m.read_only).into());

            if m.host_path != m.guest_path {
                mount_config.insert(
                    "mountPoint".into(),
                    m.guest_path.to_string_lossy().to_string().into(),
                );
            }

            Value::Mapping(mount_config)
        })
        .collect();
    config.insert("mounts".into(), mount_list.into());

    // Provision scripts (run on first VM creation only)
    let mut provisions = Vec::new();

    if !sandbox_config.lima.skip_default_provision() {
        let system_script = r#"#!/bin/bash
set -eux
apt-get update
apt-get install -y --no-install-recommends curl ca-certificates git xz-utils

# Ensure host-exec shim directory is on PATH for login shells.
# Agents like Codex run commands via login shell (bash -lc) which sources
# /etc/profile, resetting PATH and losing the shim directory.
cat > /etc/profile.d/workmux-shims.sh <<'PROFILESCRIPT'
if [ -d "$HOME/.workmux-state/shims/bin" ]; then
    PATH="$HOME/.workmux-state/shims/bin:$PATH"
    export PATH
fi
PROFILESCRIPT
"#;

        let agent_install = lima_install_script_for_agent(agent);

        // Only install Nix and its tools when the project actually needs them
        let nix_toolchain_install = match toolchain {
            DetectedToolchain::None => String::new(),
            DetectedToolchain::Devenv => format!("{NIX_INSTALL}{DEVENV_INSTALL}"),
            DetectedToolchain::Devbox | DetectedToolchain::Flake => {
                format!("{NIX_INSTALL}{DEVBOX_INSTALL}")
            }
        };

        let user_script = format!(
            r#"#!/bin/bash
set -eux
{agent_install}
curl -fsSL https://raw.githubusercontent.com/raine/workmux/main/scripts/install.sh | bash
# Ensure ~/.local/bin is on PATH for non-interactive shells
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.profile
{nix_toolchain_install}"#
        );

        let mut system_provision = serde_yaml::Mapping::new();
        system_provision.insert("mode".into(), "system".into());
        system_provision.insert("script".into(), system_script.into());

        let mut user_provision = serde_yaml::Mapping::new();
        user_provision.insert("mode".into(), "user".into());
        user_provision.insert("script".into(), user_script.into());

        provisions.push(Value::Mapping(system_provision));
        provisions.push(Value::Mapping(user_provision));
    }

    if let Some(script) = sandbox_config.lima.provision_script() {
        let mut custom_provision = serde_yaml::Mapping::new();
        custom_provision.insert("mode".into(), "user".into());
        custom_provision.insert("script".into(), script.into());
        provisions.push(Value::Mapping(custom_provision));
    }

    config.insert("provision".into(), provisions.into());

    Ok(serde_yaml::to_string(&config)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn default_test_mounts() -> Vec<Mount> {
        vec![Mount::rw(PathBuf::from("/tmp/test"))]
    }

    fn generate_test_yaml(sandbox_config: &SandboxConfig, agent: &str, with_nix: bool) -> String {
        generate_lima_config(
            "test-vm",
            &default_test_mounts(),
            sandbox_config,
            agent,
            &if with_nix {
                DetectedToolchain::Devbox
            } else {
                DetectedToolchain::None
            },
        )
        .unwrap()
    }

    struct ParsedLimaConfig {
        value: serde_yaml::Value,
    }

    impl ParsedLimaConfig {
        fn parse(yaml: &str) -> Self {
            Self {
                value: serde_yaml::from_str(yaml).unwrap(),
            }
        }

        fn provisions(&self) -> &serde_yaml::Sequence {
            self.value["provision"].as_sequence().unwrap()
        }

        fn images(&self) -> &serde_yaml::Sequence {
            self.value["images"].as_sequence().unwrap()
        }

        fn first_image(&self) -> &serde_yaml::Value {
            &self.images()[0]
        }
    }

    #[test]
    fn test_generate_lima_config() {
        let mounts = vec![
            Mount::rw(PathBuf::from("/Users/test/code")),
            Mount {
                host_path: PathBuf::from("/Users/test/.claude"),
                guest_path: PathBuf::from("/root/.claude"),
                read_only: false,
            },
        ];

        let sandbox_config = SandboxConfig::default();
        let yaml = generate_lima_config(
            "test-vm",
            &mounts,
            &sandbox_config,
            "claude",
            &DetectedToolchain::Devbox,
        )
        .unwrap();

        // Basic sanity checks
        assert!(yaml.contains("images:"));
        assert!(yaml.contains("mounts:"));
        assert!(yaml.contains("/Users/test/code"));
        assert!(yaml.contains("containerd:"));
        assert!(yaml.contains("provision:"));
        assert!(yaml.contains("cpus: 4"));
        assert!(yaml.contains("memory: 4GiB"));
        assert!(yaml.contains("disk: 100GiB"));
    }

    #[test]
    fn test_generate_lima_config_provision_scripts() {
        let sandbox_config = SandboxConfig::default();
        let yaml = generate_test_yaml(&sandbox_config, "claude", true);

        // System provision installs dependencies
        assert!(yaml.contains("mode: system"));
        assert!(yaml.contains("apt-get install"));
        assert!(yaml.contains("curl"));
        assert!(yaml.contains("git"));
        assert!(yaml.contains("xz-utils"));

        // User provision installs Claude Code and workmux
        assert!(yaml.contains("mode: user"));
        assert!(yaml.contains("claude.ai/install.sh"));
        assert!(yaml.contains("workmux/main/scripts/install.sh"));

        // User provision installs Nix and Devbox
        assert!(yaml.contains("install.determinate.systems/nix"));
        assert!(yaml.contains("get.jetify.com/devbox"));

        // User provision symlinks Claude config from state directory
        assert!(
            yaml.contains(r#"ln -sfn "$HOME/.workmux-state/.claude.json" "$HOME/.claude.json""#)
        );
    }

    #[test]
    fn test_generate_lima_config_default_provision_count() {
        let sandbox_config = SandboxConfig::default();
        let yaml = generate_test_yaml(&sandbox_config, "claude", true);
        let parsed = ParsedLimaConfig::parse(&yaml);
        let provisions = parsed.provisions();
        assert_eq!(provisions.len(), 2, "default should have 2 provision steps");
    }

    #[test]
    fn test_generate_lima_config_custom_provision() {
        let sandbox_config = SandboxConfig {
            lima: crate::config::LimaConfig {
                provision: Some("sudo apt-get install -y ripgrep\necho done".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let yaml = generate_test_yaml(&sandbox_config, "claude", true);
        let parsed = ParsedLimaConfig::parse(&yaml);
        let provisions = parsed.provisions();
        assert_eq!(
            provisions.len(),
            3,
            "should have 3 provision steps with custom script"
        );

        let custom = &provisions[2];
        assert_eq!(custom["mode"].as_str().unwrap(), "user");
        let script = custom["script"].as_str().unwrap();
        assert!(script.contains("sudo apt-get install -y ripgrep"));
        assert!(script.contains("echo done"));
    }

    #[test]
    fn test_generate_lima_config_custom_image() {
        let sandbox_config = SandboxConfig {
            image: Some("file:///Users/me/.lima/images/workmux-golden.qcow2".to_string()),
            ..Default::default()
        };
        let yaml = generate_test_yaml(&sandbox_config, "claude", true);
        let parsed = ParsedLimaConfig::parse(&yaml);
        let image = parsed.first_image();
        assert_eq!(
            image["location"].as_str().unwrap(),
            "file:///Users/me/.lima/images/workmux-golden.qcow2"
        );
        // Custom images should not have arch set (user provides arch-appropriate image)
        assert!(image["arch"].is_null());
    }

    #[test]
    fn test_generate_lima_config_default_image() {
        let sandbox_config = SandboxConfig::default();
        let yaml = generate_test_yaml(&sandbox_config, "claude", true);
        let parsed = ParsedLimaConfig::parse(&yaml);
        let image = parsed.first_image();
        let location = image["location"].as_str().unwrap();
        assert!(location.contains("debian-13-genericcloud"));
        assert!(image["arch"].as_str().is_some());
    }

    #[test]
    fn test_generate_lima_config_skip_default_provision() {
        let sandbox_config = SandboxConfig {
            lima: crate::config::LimaConfig {
                skip_default_provision: Some(true),
                ..Default::default()
            },
            ..Default::default()
        };
        let yaml = generate_test_yaml(&sandbox_config, "claude", true);
        let parsed = ParsedLimaConfig::parse(&yaml);
        let provisions = parsed.provisions();
        assert_eq!(
            provisions.len(),
            0,
            "should have no provision steps when skipping defaults"
        );
        assert!(!yaml.contains("apt-get"));
        assert!(!yaml.contains("claude.ai/install.sh"));
    }

    #[test]
    fn test_generate_lima_config_skip_default_provision_with_custom() {
        let sandbox_config = SandboxConfig {
            lima: crate::config::LimaConfig {
                skip_default_provision: Some(true),
                provision: Some("echo custom setup".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let yaml = generate_test_yaml(&sandbox_config, "claude", true);
        let parsed = ParsedLimaConfig::parse(&yaml);
        let provisions = parsed.provisions();
        assert_eq!(
            provisions.len(),
            1,
            "should have only custom provision step"
        );

        let custom = &provisions[0];
        assert_eq!(custom["mode"].as_str().unwrap(), "user");
        assert!(
            custom["script"]
                .as_str()
                .unwrap()
                .contains("echo custom setup")
        );
    }

    #[test]
    fn test_generate_lima_config_extra_mounts() {
        let mounts = vec![
            Mount::rw(PathBuf::from("/tmp/project")),
            // Simulate an extra mount: read-only with different guest path
            Mount {
                host_path: PathBuf::from("/tmp/notes"),
                guest_path: PathBuf::from("/mnt/notes"),
                read_only: true,
            },
        ];

        let sandbox_config = SandboxConfig::default();
        let yaml = generate_lima_config(
            "test-vm",
            &mounts,
            &sandbox_config,
            "claude",
            &DetectedToolchain::Devbox,
        )
        .unwrap();

        let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let mount_list = parsed["mounts"].as_sequence().unwrap();
        assert_eq!(mount_list.len(), 2);

        // First mount: read-write, same host/guest
        let m0 = &mount_list[0];
        assert_eq!(m0["location"].as_str().unwrap(), "/tmp/project");
        assert!(m0["writable"].as_bool().unwrap());
        assert!(m0["mountPoint"].is_null());

        // Second mount: read-only, different guest path
        let m1 = &mount_list[1];
        assert_eq!(m1["location"].as_str().unwrap(), "/tmp/notes");
        assert!(!m1["writable"].as_bool().unwrap());
        assert_eq!(m1["mountPoint"].as_str().unwrap(), "/mnt/notes");
    }

    #[test]
    fn test_generate_lima_config_codex_agent() {
        let mounts = vec![Mount::rw(PathBuf::from("/tmp/test"))];
        let sandbox_config = SandboxConfig::default();
        let yaml = generate_lima_config(
            "test-vm",
            &mounts,
            &sandbox_config,
            "codex",
            &DetectedToolchain::Devbox,
        )
        .unwrap();

        // Should install codex, not claude
        assert!(yaml.contains("codex"));
        assert!(yaml.contains("openai/codex/releases"));
        assert!(!yaml.contains("claude.ai/install.sh"));
        assert!(!yaml.contains(".claude.json"));

        // Common infrastructure should still be present
        assert!(yaml.contains("workmux/main/scripts/install.sh"));
        assert!(yaml.contains("install.determinate.systems/nix"));
        assert!(yaml.contains("get.jetify.com/devbox"));
    }

    #[test]
    fn test_generate_lima_config_gemini_agent() {
        let mounts = vec![Mount::rw(PathBuf::from("/tmp/test"))];
        let sandbox_config = SandboxConfig::default();
        let yaml = generate_lima_config(
            "test-vm",
            &mounts,
            &sandbox_config,
            "gemini",
            &DetectedToolchain::Devbox,
        )
        .unwrap();

        // Should install Node.js and Gemini CLI
        assert!(yaml.contains("nodesource.com"));
        assert!(yaml.contains("@google/gemini-cli"));
        assert!(!yaml.contains("claude.ai/install.sh"));
        assert!(!yaml.contains(".claude.json"));
    }

    #[test]
    fn test_generate_lima_config_opencode_agent() {
        let mounts = vec![Mount::rw(PathBuf::from("/tmp/test"))];
        let sandbox_config = SandboxConfig::default();
        let yaml = generate_lima_config(
            "test-vm",
            &mounts,
            &sandbox_config,
            "opencode",
            &DetectedToolchain::Devbox,
        )
        .unwrap();

        assert!(yaml.contains("opencode.ai/install"));
        assert!(!yaml.contains("claude.ai/install.sh"));
        assert!(!yaml.contains(".claude.json"));
    }

    #[test]
    fn test_generate_lima_config_pi_agent() {
        let mounts = vec![Mount::rw(PathBuf::from("/tmp/test"))];
        let sandbox_config = SandboxConfig::default();
        let yaml = generate_lima_config(
            "test-vm",
            &mounts,
            &sandbox_config,
            "pi",
            &DetectedToolchain::Devbox,
        )
        .unwrap();

        assert!(yaml.contains("@earendil-works/pi-coding-agent"));
        assert!(yaml.contains("npm install -g --ignore-scripts"));
        assert!(!yaml.contains("claude.ai/install.sh"));
        assert!(!yaml.contains(".claude.json"));
    }

    #[test]
    fn test_generate_lima_config_omp_agent() {
        let mounts = vec![Mount::rw(PathBuf::from("/tmp/test"))];
        let sandbox_config = SandboxConfig::default();
        let yaml = generate_lima_config(
            "test-vm",
            &mounts,
            &sandbox_config,
            "omp",
            &DetectedToolchain::Devbox,
        )
        .unwrap();

        assert!(yaml.contains("@oh-my-pi/pi-coding-agent"));
        assert!(yaml.contains("bun install -g"));
        assert!(yaml.contains("python3"));
        assert!(!yaml.contains("nodesource.com"));
        assert!(!yaml.contains("npm install -g --ignore-scripts"));
        assert!(!yaml.contains("@earendil-works/pi-coding-agent"));
        assert!(!yaml.contains("claude.ai/install.sh"));
        assert!(!yaml.contains(".claude.json"));
    }

    #[test]
    fn test_generate_lima_config_unknown_agent() {
        let mounts = vec![Mount::rw(PathBuf::from("/tmp/test"))];
        let sandbox_config = SandboxConfig::default();
        let yaml = generate_lima_config(
            "test-vm",
            &mounts,
            &sandbox_config,
            "custom-agent",
            &DetectedToolchain::Devbox,
        )
        .unwrap();

        // Should have a comment about no built-in script
        assert!(yaml.contains("No built-in install script for agent: custom-agent"));
        assert!(!yaml.contains("claude.ai/install.sh"));

        // Common infrastructure should still be present
        assert!(yaml.contains("workmux/main/scripts/install.sh"));
    }

    #[test]
    fn test_generate_lima_config_claude_includes_config_symlink() {
        let mounts = vec![Mount::rw(PathBuf::from("/tmp/test"))];
        let sandbox_config = SandboxConfig::default();
        let yaml = generate_lima_config(
            "test-vm",
            &mounts,
            &sandbox_config,
            "claude",
            &DetectedToolchain::Devbox,
        )
        .unwrap();

        // Claude agent should include config symlink
        assert!(
            yaml.contains(r#"ln -sfn "$HOME/.workmux-state/.claude.json" "$HOME/.claude.json""#)
        );
    }

    #[test]
    fn test_generate_lima_config_no_nix_when_not_needed() {
        let mounts = vec![Mount::rw(PathBuf::from("/tmp/test"))];
        let sandbox_config = SandboxConfig::default();
        let yaml = generate_lima_config(
            "test-vm",
            &mounts,
            &sandbox_config,
            "claude",
            &DetectedToolchain::None,
        )
        .unwrap();

        // Should NOT install Nix, Devbox or devenv
        assert!(!yaml.contains("install.determinate.systems/nix"));
        assert!(!yaml.contains("get.jetify.com/devbox"));
        assert!(!yaml.contains("nixpkgs#devenv"));

        // Should still install agent and workmux
        assert!(yaml.contains("claude.ai/install.sh"));
        assert!(yaml.contains("workmux/main/scripts/install.sh"));
    }

    #[test]
    fn test_generate_lima_config_devenv_installs_nix_and_devenv_only() {
        let mounts = vec![Mount::rw(PathBuf::from("/tmp/test"))];
        let sandbox_config = SandboxConfig::default();
        let yaml = generate_lima_config(
            "test-vm",
            &mounts,
            &sandbox_config,
            "claude",
            &DetectedToolchain::Devenv,
        )
        .unwrap();

        assert!(yaml.contains("install.determinate.systems/nix"));
        assert!(yaml.contains("nix build nixpkgs#devenv"));
        assert!(yaml.contains(r#"ln -sfn "$HOME/.local/share/workmux/devenv/bin/devenv""#));
        assert!(!yaml.contains("get.jetify.com/devbox"));
    }

    #[test]
    fn test_generate_lima_config_devbox_and_flake_install_nix_and_devbox() {
        let mounts = vec![Mount::rw(PathBuf::from("/tmp/test"))];
        let sandbox_config = SandboxConfig::default();
        for toolchain in [DetectedToolchain::Devbox, DetectedToolchain::Flake] {
            let yaml =
                generate_lima_config("test-vm", &mounts, &sandbox_config, "claude", &toolchain)
                    .unwrap();

            assert!(yaml.contains("install.determinate.systems/nix"));
            assert!(yaml.contains("get.jetify.com/devbox"));
            assert!(!yaml.contains("nixpkgs#devenv"));
        }
    }

    #[test]
    fn test_lima_install_script_for_agent_claude() {
        let script = lima_install_script_for_agent("claude");
        assert!(script.contains("claude.ai/install.sh"));
        assert!(script.contains(".claude.json"));
    }

    #[test]
    fn test_lima_install_script_for_agent_codex() {
        let script = lima_install_script_for_agent("codex");
        assert!(script.contains("openai/codex/releases"));
        assert!(script.contains("codex-package-${ARCH}-unknown-linux-musl.tar.gz"));
        assert!(script.contains("sha256sum -c"));
        assert!(script.contains("tar xz"));
    }

    #[test]
    fn test_lima_install_script_for_agent_gemini() {
        let script = lima_install_script_for_agent("gemini");
        assert!(script.contains("nodesource.com"));
        assert!(script.contains("@google/gemini-cli"));
    }

    #[test]
    fn test_lima_install_script_for_agent_opencode() {
        let script = lima_install_script_for_agent("opencode");
        assert!(script.contains("opencode.ai/install"));
    }

    #[test]
    fn test_lima_install_script_for_agent_pi() {
        let script = lima_install_script_for_agent("pi");
        assert!(script.contains("@earendil-works/pi-coding-agent"));
        assert!(script.contains("npm install -g --ignore-scripts"));
    }

    #[test]
    fn test_lima_install_script_for_agent_omp() {
        let script = lima_install_script_for_agent("omp");
        assert!(script.contains("@oh-my-pi/pi-coding-agent"));
        assert!(script.contains("bun install -g"));
        assert!(script.contains("python3"));
        assert!(!script.contains("nodesource.com"));
        assert!(!script.contains("npm install -g --ignore-scripts"));
        assert!(!script.contains("@earendil-works/pi-coding-agent"));
        assert!(!script.contains("claude.ai/install.sh"));
        assert!(!script.contains(".claude.json"));
    }

    #[test]
    fn test_lima_install_script_for_agent_unknown() {
        let script = lima_install_script_for_agent("my-custom-agent");
        assert!(script.contains("No built-in install script"));
        assert!(script.contains("my-custom-agent"));
    }
}
