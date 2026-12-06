//! Dynamic user slash commands loaded from `.octos/commands/*.md` (project)
//! and `~/.octos/commands/*.md` (global user).
//!
//! Each Markdown file defines a reusable slash command named after its stem
//! (e.g. `.octos/commands/review-pr.md` → `/review-pr`) with optional YAML
//! frontmatter (`description: ...`) and `$ARGUMENTS` / `$1`..`$9` expansion.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomCommand {
    pub name: String,
    pub description: String,
    pub template: String,
    pub source_path: PathBuf,
    pub is_project: bool,
}

/// Discover custom slash commands from `~/.octos/commands/*.md` and
/// `<project_root>/.octos/commands/*.md` (project entries override user entries
/// with the same name).
pub fn discover_custom_commands(project_root: &Path) -> Vec<CustomCommand> {
    let mut by_name: BTreeMap<String, CustomCommand> = BTreeMap::new();

    if let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
    {
        load_dir(&home.join(".octos").join("commands"), false, &mut by_name);
    }
    load_dir(
        &project_root.join(".octos").join("commands"),
        true,
        &mut by_name,
    );

    by_name.into_values().collect()
}

/// Look up a single custom command by name (case-insensitive, without leading `/`).
pub fn find_custom_command(project_root: &Path, name: &str) -> Option<CustomCommand> {
    let needle = name.trim().trim_start_matches('/').to_ascii_lowercase();
    if needle.is_empty() {
        return None;
    }
    discover_custom_commands(project_root)
        .into_iter()
        .find(|cmd| cmd.name.eq_ignore_ascii_case(&needle))
}

fn load_dir(dir: &Path, is_project: bool, out: &mut BTreeMap<String, CustomCommand>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let name = stem.trim().to_ascii_lowercase();
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let (description, template) = split_frontmatter(&raw);
        if template.trim().is_empty() {
            continue;
        }
        out.insert(
            name.clone(),
            CustomCommand {
                name,
                description: description.unwrap_or_else(|| {
                    if is_project {
                        "Project custom command".to_string()
                    } else {
                        "User custom command".to_string()
                    }
                }),
                template,
                source_path: path,
                is_project,
            },
        );
    }
}

fn split_frontmatter(raw: &str) -> (Option<String>, String) {
    let trimmed = raw.trim_start_matches('\u{feff}');
    if let Some(rest) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
        && let Some((fm, body)) = rest
            .split_once("\n---\n")
            .or_else(|| rest.split_once("\r\n---\r\n"))
    {
        let mut description = None;
        for line in fm.lines() {
            if let Some(val) = line.trim().strip_prefix("description:") {
                let cleaned = val.trim().trim_matches('"').trim_matches('\'').to_string();
                if !cleaned.is_empty() {
                    description = Some(cleaned);
                }
            }
        }
        return (description, body.trim().to_string());
    }
    (None, trimmed.trim().to_string())
}

/// Expand `$ARGUMENTS` and positional `$1`..`$9` placeholders inside a command template.
pub fn expand_template(template: &str, args: &str) -> String {
    let trimmed_args = args.trim();
    let mut expanded = template.replace("$ARGUMENTS", trimmed_args);
    let parts: Vec<&str> = trimmed_args.split_whitespace().collect();
    for idx in (1..=9).rev() {
        let token = format!("${idx}");
        let replacement = parts.get(idx - 1).copied().unwrap_or("");
        expanded = expanded.replace(&token, replacement);
    }
    if !trimmed_args.is_empty()
        && !template.contains("$ARGUMENTS")
        && !(1..=9).any(|i| template.contains(&format!("${i}")))
    {
        expanded.push_str("\n\n");
        expanded.push_str(trimmed_args);
    }
    expanded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_markdown_command_with_frontmatter_and_expands_args() {
        let dir = tempfile::tempdir().unwrap();
        let cmd_dir = dir.path().join(".octos").join("commands");
        std::fs::create_dir_all(&cmd_dir).unwrap();
        std::fs::write(
            cmd_dir.join("review-pr.md"),
            "---\ndescription: \"Review a pull request\"\n---\nReview PR #$1 thoroughly: $ARGUMENTS\n",
        )
        .unwrap();

        let found = find_custom_command(dir.path(), "review-pr").expect("found custom command");
        assert_eq!(found.description, "Review a pull request");
        assert!(found.is_project);
        let expanded = expand_template(&found.template, "42 focus on security");
        assert_eq!(expanded, "Review PR #42 thoroughly: 42 focus on security");
    }
}
