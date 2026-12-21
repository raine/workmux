use anyhow::{Context, Result};
use jsonc_parser::{ParseOptions, cst::CstRootNode, json};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use super::{StatusCheck, UpdatePreview};

const HOOKS: &[(&str, &str)] = &[
    ("SessionStart", "workmux register-agent"),
    ("UserPromptSubmit", "workmux set-window-status working"),
    ("PostToolUse", "workmux set-window-status working"),
    ("Stop", "workmux set-window-status done"),
];

fn config_dir() -> Option<PathBuf> {
    home::home_dir().map(|home| home.join(".config/devin"))
}

pub fn detect() -> Option<&'static str> {
    if config_dir().is_some_and(|dir| dir.is_dir()) {
        Some("found ~/.config/devin/")
    } else if which::which("devin").is_ok() {
        Some("found devin in PATH")
    } else {
        None
    }
}

fn write(path: &Path, content: &str) -> Result<()> {
    let path = match fs::canonicalize(path) {
        Ok(path) => path,
        Err(err) if err.kind() == ErrorKind::NotFound && !path.is_symlink() => path.to_path_buf(),
        Err(err) => {
            return Err(err).with_context(|| format!("Failed to resolve {}", path.display()));
        }
    };
    crate::util::write_atomic(&path, content.as_bytes())
}

fn read(path: &Path) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(source) => Ok(source),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok("{}\n".to_string()),
        Err(err) => Err(err).with_context(|| format!("Failed to read {}", path.display())),
    }
}

fn is_workmux_hook_command(command: &str) -> bool {
    command.contains("workmux set-window-status") || command.contains("workmux register-agent")
}

fn edit(source: &str, install: bool) -> Result<String> {
    let options = ParseOptions {
        allow_loose_object_property_names: false,
        allow_missing_commas: false,
        allow_single_quoted_strings: false,
        allow_hexadecimal_numbers: false,
        allow_unary_plus_numbers: false,
        allow_bare_decimal_point_numbers: false,
        allow_non_finite_numbers: false,
        allow_extended_string_escapes: false,
        ..Default::default()
    };
    let root = CstRootNode::parse(source, &options).context("Invalid Devin config.json")?;
    if !install && root.value().is_none() {
        return Ok(source.to_string());
    }
    let config = root
        .object_value_or_create()
        .context("Devin config.json must contain an object")?;
    if !install && config.get("hooks").is_none() {
        return Ok(source.to_string());
    }
    let events = config
        .object_value_or_create("hooks")
        .context("Devin hooks must be an object")?;
    if !install {
        let mut removed = false;
        for prop in events.properties() {
            let Some(groups) = prop.value().and_then(|v| v.as_array()) else {
                continue;
            };
            let mut event_changed = false;
            for group in groups.elements() {
                let Some(commands) = group.as_object().and_then(|o| o.array_value("hooks")) else {
                    continue;
                };
                let mut group_changed = false;
                for hook in commands.elements() {
                    if hook.to_serde_value().is_some_and(|hook| {
                        hook["type"] == "command"
                            && hook["command"]
                                .as_str()
                                .is_some_and(is_workmux_hook_command)
                    }) {
                        hook.remove();
                        group_changed = true;
                        event_changed = true;
                        removed = true;
                    }
                }
                if group_changed && commands.elements().is_empty() {
                    group.remove();
                }
            }
            if event_changed && groups.elements().is_empty() {
                prop.remove();
            }
        }
        if removed
            && events.properties().is_empty()
            && let Some(property) = config.get("hooks")
        {
            property.remove();
        }
        return Ok(root.to_string());
    }
    for &(event, command) in HOOKS {
        let groups = events
            .array_value_or_create(event)
            .with_context(|| format!("Devin hooks.{event} must be an array"))?;
        let mut found = false;
        for group in groups.elements() {
            let Some(object) = group.as_object() else {
                continue;
            };
            if object.get("matcher").is_some_and(|matcher| {
                matcher
                    .to_serde_value()
                    .as_ref()
                    .and_then(serde_json::Value::as_str)
                    != Some("")
            }) {
                continue;
            }
            let Some(commands) = object.array_value("hooks") else {
                continue;
            };
            for hook in commands.elements() {
                if hook.to_serde_value().is_some_and(|hook| {
                    hook["type"] == "command"
                        && hook["command"]
                            .as_str()
                            .is_some_and(|cmd| cmd.contains(command))
                }) {
                    found = true;
                }
            }
        }
        if !found {
            groups.append(json!({ "hooks": [{ "type": "command", "command": command }] }));
        }
    }
    Ok(root.to_string())
}

pub fn check() -> Result<StatusCheck> {
    config_dir().map_or(Ok(StatusCheck::NotInstalled), |dir| check_dir(&dir))
}

pub(crate) fn check_dir(dir: &Path) -> Result<StatusCheck> {
    let source = read(&dir.join("config.json"))?;
    if edit(&source, true)? == source {
        Ok(StatusCheck::Installed)
    } else if edit(&source, false)? != source {
        Ok(StatusCheck::UpdateAvailable)
    } else {
        Ok(StatusCheck::NotInstalled)
    }
}

pub(crate) fn update_preview() -> Result<Option<UpdatePreview>> {
    let Some(path) = config_dir()
        .map(|dir| dir.join("config.json"))
        .filter(|path| path.exists())
    else {
        return Ok(None);
    };
    let installed = read(&path)?;
    Ok(Some(UpdatePreview {
        label: path.display().to_string(),
        bundled: edit(&installed, true)?,
        installed,
    }))
}

pub fn install() -> Result<String> {
    install_dir(&config_dir().context("Could not determine home directory")?)
}

pub(crate) fn install_dir(dir: &Path) -> Result<String> {
    let path = dir.join("config.json");
    let source = read(&path)?;
    let updated = edit(&source, true)?;
    if updated != source {
        fs::create_dir_all(dir)?;
        write(&path, &updated)?;
    }
    Ok(format!("Installed hooks to {}", path.display()))
}

pub fn uninstall() -> Result<String> {
    let path = config_dir()
        .context("Could not determine home directory")?
        .join("config.json");
    let source = read(&path)?;
    let updated = edit(&source, false)?;
    if updated == source {
        return Ok("No workmux hooks found in Devin config.json".to_string());
    }
    write(&path, &updated)?;
    Ok(format!("Removed workmux hooks from {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const JSONC: &str = "// top comment\n{\n  \"theme\": \"dark\",\n  \"hooks\": {\n    // keep my hook\n    \"Stop\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"echo done\"}]}],\n  },\n}\n";

    #[test]
    fn test_devin_hooks_round_trip_jsonc() {
        let installed = edit(JSONC, true).unwrap();
        assert!(installed.contains("// top comment"));
        assert!(installed.contains("// keep my hook"));
        assert!(installed.contains("echo done"));
        assert!(installed.contains("workmux set-window-status done"));
        assert!(installed.contains("workmux register-agent"));
        assert_eq!(edit(&installed, true).unwrap(), installed);

        let removed = edit(&installed, false).unwrap();
        assert!(removed.contains("// top comment"));
        assert!(removed.contains("// keep my hook"));
        assert!(removed.contains("\"theme\": \"dark\""));
        assert!(removed.contains("echo done"));
        assert!(!removed.contains("workmux"));
        assert_eq!(edit(&removed, false).unwrap(), removed);

        let matcher_and_variant = "// comment\n{\n  \"hooks\": {\n    \"PostToolUse\": [{\"matcher\": \"exec\", \"hooks\": [{\"type\": \"command\", \"command\": \"workmux set-window-status working\"}]}],\n    \"Stop\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"workmux set-window-status done >/dev/null 2>&1 || true\"}]}],\n  },\n}\n";
        let installed_variant = edit(matcher_and_variant, true).unwrap();
        assert_eq!(
            installed_variant
                .matches("workmux set-window-status done")
                .count(),
            1
        );
        let cleaned = edit(&installed_variant, false).unwrap();
        assert!(!cleaned.contains("workmux"));
        assert!(cleaned.contains("// comment"));
    }

    #[test]
    fn test_check_and_install_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert!(matches!(
            check_dir(dir.path()).unwrap(),
            StatusCheck::NotInstalled
        ));
        let installed = edit(JSONC, true).unwrap();
        let partial = installed.replace("\"workmux register-agent\"", "\"echo stale\"");
        fs::write(&path, &partial).unwrap();
        assert!(matches!(
            check_dir(dir.path()).unwrap(),
            StatusCheck::UpdateAvailable
        ));
        install_dir(dir.path()).unwrap();
        assert!(matches!(
            check_dir(dir.path()).unwrap(),
            StatusCheck::Installed
        ));
        fs::write(&path, "{\"hooks\": []}").unwrap();
        assert!(install_dir(dir.path()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"hooks\": []}");
        fs::write(&path, "{\"a\": 1 \"b\": 2}").unwrap();
        assert!(install_dir(dir.path()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"a\": 1 \"b\": 2}");
    }
}
