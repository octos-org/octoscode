//! `octoscode config`: inspect, query, update, validate, and edit the client's
//! startup config (`~/.config/octoscode/config.json`).
//!
//! Subcommands:
//! - `show [--json]` (default): print the saved config (redacting secrets).
//! - `path`: print the resolved config file path.
//! - `get <KEY>`: print a single top-level JSON key (redacted if sensitive).
//! - `set <KEY> <VALUE>`: atomically update a key (parses bool/number/JSON or string)
//!   and validates the resulting schema against [`cli::CliFileConfig`].
//! - `unset <KEY>`: remove a key and write back cleanly.
//! - `validate`: parse and verify the config file against [`cli::CliFileConfig`].
//! - `edit`: open the config file in `$VISUAL` / `$EDITOR`.

use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};
use eyre::{Result, WrapErr, eyre};

use crate::cli;

/// Parsed `octoscode config …` invocation.
#[derive(Debug)]
pub struct ConfigArgs {
    pub action: ConfigAction,
    pub config: Option<PathBuf>,
    pub json: bool,
}

#[derive(Debug, Clone)]
pub enum ConfigAction {
    Show,
    Path,
    Get { key: String },
    Set { key: String, value: String },
    Unset { key: String },
    Validate,
    Edit,
}

#[derive(Debug, Parser)]
#[command(
    name = "octoscode config",
    about = "Inspect, get, set, unset, validate, or edit octoscode's saved config"
)]
pub struct ConfigCli {
    #[command(subcommand)]
    action: Option<ConfigActionCli>,
    /// Config file to read or edit (default: ~/.config/octoscode/config.json).
    #[arg(long = "config", value_name = "FILE", global = true)]
    config: Option<PathBuf>,
    /// Emit machine-readable JSON output where supported.
    #[arg(long = "json", global = true)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum ConfigActionCli {
    /// Print the current saved config (this is the default).
    Show,
    /// Print the resolved config file path.
    Path,
    /// Print one top-level config key.
    Get { key: String },
    /// Set one top-level config key and validate the schema.
    Set { key: String, value: String },
    /// Remove one top-level config key.
    Unset { key: String },
    /// Validate the config file against the CLI config schema.
    Validate,
    /// Open the config file in $VISUAL / $EDITOR.
    Edit,
}

impl ConfigCli {
    pub fn into_args(self) -> ConfigArgs {
        let action = match self.action {
            None | Some(ConfigActionCli::Show) => ConfigAction::Show,
            Some(ConfigActionCli::Path) => ConfigAction::Path,
            Some(ConfigActionCli::Get { key }) => ConfigAction::Get { key },
            Some(ConfigActionCli::Set { key, value }) => ConfigAction::Set { key, value },
            Some(ConfigActionCli::Unset { key }) => ConfigAction::Unset { key },
            Some(ConfigActionCli::Validate) => ConfigAction::Validate,
            Some(ConfigActionCli::Edit) => ConfigAction::Edit,
        };
        ConfigArgs {
            action,
            config: self.config,
            json: self.json,
        }
    }
}

/// Run `octoscode config`. Returns the process exit code.
pub fn run(args: ConfigArgs) -> Result<i32> {
    let path = match args.config {
        Some(path) => path,
        None => cli::default_config_path()
            .ok_or_else(|| eyre!("no home directory found; pass --config <FILE>"))?,
    };
    match args.action {
        ConfigAction::Path => {
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({ "path": path.display().to_string() })
                );
            } else {
                println!("{}", path.display());
            }
            Ok(0)
        }
        ConfigAction::Show => show(&path, args.json),
        ConfigAction::Get { key } => get_key(&path, &key, args.json),
        ConfigAction::Set { key, value } => set_key(&path, &key, &value),
        ConfigAction::Unset { key } => unset_key(&path, &key),
        ConfigAction::Validate => validate(&path, args.json),
        ConfigAction::Edit => edit(&path),
    }
}

fn load_json_object(path: &Path) -> Result<serde_json::Map<String, serde_json::Value>> {
    match std::fs::read_to_string(path) {
        Ok(contents) if contents.trim().is_empty() => Ok(serde_json::Map::new()),
        Ok(contents) => match serde_json::from_str::<serde_json::Value>(&contents)
            .wrap_err_with(|| format!("failed to parse {}", path.display()))?
        {
            serde_json::Value::Object(map) => Ok(map),
            _ => Err(eyre!("{} must contain a JSON object", path.display())),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(serde_json::Map::new()),
        Err(error) => Err(error).wrap_err_with(|| format!("failed to read {}", path.display())),
    }
}

fn write_validated_object(
    path: &Path,
    map: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let value = serde_json::Value::Object(map.clone());
    let serialized = serde_json::to_string_pretty(&value)?;
    // Validate against CliFileConfig before touching disk so unknown keys fail closed.
    let _: cli::CliFileConfig = serde_json::from_str(&serialized)
        .wrap_err("config schema validation failed (unknown key or invalid value)")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, format!("{serialized}\n"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn parse_cli_value(raw: &str) -> serde_json::Value {
    let trimmed = raw.trim();
    if trimmed == "true" {
        return serde_json::Value::Bool(true);
    }
    if trimmed == "false" {
        return serde_json::Value::Bool(false);
    }
    if trimmed == "null" {
        return serde_json::Value::Null;
    }
    if let Ok(n) = trimmed.parse::<i64>() {
        return serde_json::Value::Number(n.into());
    }
    let looks_json = (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']'))
        || (trimmed.starts_with('"') && trimmed.ends_with('"'));
    if looks_json && let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return v;
    }
    serde_json::Value::String(raw.to_string())
}

fn get_key(path: &Path, key: &str, as_json: bool) -> Result<i32> {
    let map = load_json_object(path)?;
    let Some(val) = map.get(key) else {
        if as_json {
            println!(
                "{}",
                serde_json::json!({ "key": key, "value": serde_json::Value::Null })
            );
        } else {
            eprintln!("Key `{key}` is not set in {}.", path.display());
        }
        return Ok(1);
    };
    let mut display_val = val.clone();
    if is_sensitive_config_key(key)
        && matches!(display_val, serde_json::Value::String(ref s) if !s.is_empty())
    {
        display_val = serde_json::Value::String("<redacted>".into());
    } else {
        redact_json_value(&mut display_val);
    }
    if as_json {
        println!(
            "{}",
            serde_json::json!({ "key": key, "value": display_val })
        );
    } else if let Some(s) = display_val.as_str() {
        println!("{s}");
    } else {
        println!("{display_val}");
    }
    Ok(0)
}

fn set_key(path: &Path, key: &str, value: &str) -> Result<i32> {
    let mut map = load_json_object(path)?;
    map.insert(key.to_string(), parse_cli_value(value));
    write_validated_object(path, &map)?;
    println!("Updated `{key}` in {}.", path.display());
    Ok(0)
}

fn unset_key(path: &Path, key: &str) -> Result<i32> {
    let mut map = load_json_object(path)?;
    let removed = map.remove(key).is_some();
    if removed {
        write_validated_object(path, &map)?;
        println!("Removed `{key}` from {}.", path.display());
        Ok(0)
    } else {
        println!("Key `{key}` was not present in {}.", path.display());
        Ok(0)
    }
}

fn validate(path: &Path, as_json: bool) -> Result<i32> {
    let result: Result<cli::CliFileConfig> = match std::fs::read_to_string(path) {
        Ok(contents) if contents.trim().is_empty() => Ok(cli::CliFileConfig::default()),
        Ok(contents) => serde_json::from_str(&contents)
            .wrap_err_with(|| format!("invalid config in {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(cli::CliFileConfig::default())
        }
        Err(error) => Err(error).wrap_err_with(|| format!("failed to read {}", path.display())),
    };
    match result {
        Ok(_) => {
            if as_json {
                println!(
                    "{}",
                    serde_json::json!({ "valid": true, "path": path.display().to_string() })
                );
            } else {
                println!("Config valid: {}", path.display());
            }
            Ok(0)
        }
        Err(err) => {
            if as_json {
                println!(
                    "{}",
                    serde_json::json!({ "valid": false, "path": path.display().to_string(), "error": err.to_string() })
                );
            } else {
                eprintln!("Config invalid: {err:#}");
            }
            Ok(1)
        }
    }
}

fn build_editor_command(editor: &str, path: &Path) -> Result<std::process::Command> {
    let tokens = crate::profiles::command_tokens(editor);
    let Some((program, extra_args)) = tokens.split_first() else {
        return Err(eyre!("configured editor command is empty"));
    };
    let mut cmd = std::process::Command::new(program);
    cmd.args(extra_args).arg(path);
    Ok(cmd)
}

fn edit(path: &Path) -> Result<i32> {
    if !path.exists() {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, "{}\n")?;
    }
    let editor = crate::composer::resolve_external_editor();
    let status = build_editor_command(&editor, path)?
        .status()
        .wrap_err_with(|| format!("failed to launch editor `{editor}`"))?;
    Ok(if status.success() { 0 } else { 1 })
}

fn show(path: &Path, as_json: bool) -> Result<i32> {
    match std::fs::read_to_string(path) {
        Ok(contents) if contents.trim().is_empty() => {
            if as_json {
                println!("{{}}");
            } else {
                println!("{} is empty.", path.display());
                print_edit_hint(path);
            }
            Ok(0)
        }
        Ok(contents) => {
            let redacted = redact_config_for_display(&contents);
            if as_json {
                println!("{redacted}");
            } else {
                println!("# {}", path.display());
                println!("{redacted}");
                print_edit_hint(path);
            }
            Ok(0)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if as_json {
                println!("{{}}");
            } else {
                println!("No config yet at {}.", path.display());
                print_edit_hint(path);
            }
            Ok(0)
        }
        Err(error) => Err(error).wrap_err_with(|| format!("failed to read {}", path.display())),
    }
}

fn is_sensitive_config_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("token")
        || lower.contains("secret")
        || lower.contains("password")
        || lower.contains("api_key")
        || lower.contains("api-key")
}

fn redact_json_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, val) in map.iter_mut() {
                if is_sensitive_config_key(key) {
                    if let serde_json::Value::String(s) = val
                        && !s.is_empty()
                    {
                        *val = serde_json::Value::String("<redacted>".to_owned());
                    }
                } else {
                    redact_json_value(val);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items.iter_mut() {
                redact_json_value(item);
            }
        }
        _ => {}
    }
}

fn redact_config_for_display(contents: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(contents) {
        Ok(mut parsed) => {
            redact_json_value(&mut parsed);
            serde_json::to_string_pretty(&parsed).unwrap_or_else(|_| contents.trim_end().to_owned())
        }
        Err(_) => contents.trim_end().to_owned(),
    }
}

fn print_edit_hint(path: &Path) {
    println!();
    println!(
        "Edit {} (or run `octoscode config set <key> <value>` / `octoscode config edit`).",
        path.display()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_config_masks_auth_tokens_and_preserves_other_fields() {
        let raw = r#"{"theme":"codex","auth-token":"sk-live-secret-123","readonly":false}"#;
        let out = redact_config_for_display(raw);
        assert!(out.contains("<redacted>"));
        assert!(!out.contains("sk-live-secret-123"));
        assert!(out.contains("codex"));
    }

    #[test]
    fn set_get_validate_and_unset_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert_eq!(set_key(&path, "theme", "claude").unwrap(), 0);
        assert_eq!(set_key(&path, "vim-mode", "true").unwrap(), 0);
        assert_eq!(validate(&path, false).unwrap(), 0);
        assert_eq!(get_key(&path, "theme", false).unwrap(), 0);
        // Reject unknown config key via schema validation
        assert!(set_key(&path, "totally-unknown-key", "foo").is_err());
        assert_eq!(unset_key(&path, "vim-mode").unwrap(), 0);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("vim-mode"));
        assert!(raw.contains("claude"));
    }
    #[test]
    fn build_editor_command_splits_multiword_editor_args() {
        let cmd = build_editor_command("code --wait --reuse-window", Path::new("/tmp/config.json"))
            .unwrap();
        assert_eq!(cmd.get_program(), "code");
        let args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
        assert_eq!(
            args,
            vec![
                std::ffi::OsStr::new("--wait"),
                std::ffi::OsStr::new("--reuse-window"),
                std::ffi::OsStr::new("/tmp/config.json"),
            ]
        );
        assert!(build_editor_command("   ", Path::new("/tmp/config.json")).is_err());
    }
}
