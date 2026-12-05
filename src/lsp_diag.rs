//! Workspace toolchain & LSP diagnostic scanner plus `/init` `AGENTS.md`
//! scaffolder.
//!
//! Runs lightweight compiler/linter checks (`cargo check --message-format=json`,
//! `tsc --noEmit`, `ruff check --output-format=json`) on demand or in a
//! background thread, surfacing error/warning counts in the status bar and
//! detailed items in `/diagnostics`.

use std::path::Path;
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::time::Instant;

use eyre::{Result, eyre};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagnosticSeverity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticEntry {
    pub severity: DiagnosticSeverity,
    pub file: String,
    pub line: Option<u32>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceDiagnostics {
    pub tool: String,
    pub errors: usize,
    pub warnings: usize,
    pub items: Vec<DiagnosticEntry>,
    pub scanned_at: Instant,
}

impl WorkspaceDiagnostics {
    pub fn badge(&self) -> Option<String> {
        if self.errors == 0 && self.warnings == 0 {
            return None;
        }
        Some(format!("diag: {}E/{}W", self.errors, self.warnings))
    }
}

/// Spawn a non-blocking background scan of the workspace toolchain diagnostics.
pub fn spawn_diagnostics_scan(root: std::path::PathBuf) -> Receiver<WorkspaceDiagnostics> {
    let (tx, rx) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("octoscode-diag".into())
        .spawn(move || {
            let result = scan_workspace_diagnostics(&root);
            let _ = tx.send(result);
        });
    rx
}

/// Synchronously probe the workspace toolchain and collect compiler/linter diagnostics.
pub fn scan_workspace_diagnostics(root: &Path) -> WorkspaceDiagnostics {
    if root.join("Cargo.toml").is_file()
        && let Ok(out) = Command::new("cargo")
            .args(["check", "--message-format=json", "--quiet"])
            .current_dir(root)
            .output()
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let items = parse_cargo_json_diagnostics(&stdout);
        return build_summary("cargo check", items);
    }

    if root.join("tsconfig.json").is_file()
        && let Ok(out) = Command::new("npx")
            .args(["--no-install", "tsc", "--noEmit", "--pretty", "false"])
            .current_dir(root)
            .output()
    {
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let items = parse_tsc_diagnostics(&combined);
        return build_summary("tsc --noEmit", items);
    }

    if (root.join("pyproject.toml").is_file() || root.join("ruff.toml").is_file())
        && let Ok(out) = Command::new("ruff")
            .args(["check", "--output-format=json", "."])
            .current_dir(root)
            .output()
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let items = parse_ruff_json_diagnostics(&stdout);
        return build_summary("ruff check", items);
    }

    WorkspaceDiagnostics {
        tool: "none".into(),
        errors: 0,
        warnings: 0,
        items: Vec::new(),
        scanned_at: Instant::now(),
    }
}

fn build_summary(tool: &str, items: Vec<DiagnosticEntry>) -> WorkspaceDiagnostics {
    let errors = items
        .iter()
        .filter(|i| i.severity == DiagnosticSeverity::Error)
        .count();
    let warnings = items
        .iter()
        .filter(|i| i.severity == DiagnosticSeverity::Warning)
        .count();
    WorkspaceDiagnostics {
        tool: tool.to_string(),
        errors,
        warnings,
        items,
        scanned_at: Instant::now(),
    }
}

/// Parse newline-delimited `cargo check --message-format=json` compiler messages.
pub fn parse_cargo_json_diagnostics(output: &str) -> Vec<DiagnosticEntry> {
    let mut items = Vec::new();
    for line in output.lines() {
        let Ok(val) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if val.get("reason").and_then(|v| v.as_str()) != Some("compiler-message") {
            continue;
        }
        let Some(msg) = val.get("message") else {
            continue;
        };
        let severity = match msg.get("level").and_then(|v| v.as_str()) {
            Some("error") => DiagnosticSeverity::Error,
            Some("warning") => DiagnosticSeverity::Warning,
            _ => continue,
        };
        let text = msg
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if text.is_empty() || text.starts_with("aborting due to") || text.contains("generated") {
            continue;
        }
        let primary = msg.get("spans").and_then(|v| v.as_array()).and_then(|arr| {
            arr.iter()
                .find(|s| s.get("is_primary").and_then(|b| b.as_bool()) == Some(true))
                .or_else(|| arr.first())
        });
        let file = primary
            .and_then(|s| s.get("file_name"))
            .and_then(|v| v.as_str())
            .unwrap_or("<crate>")
            .to_string();
        let line_no = primary
            .and_then(|s| s.get("line_start"))
            .and_then(|v| v.as_u64())
            .map(|n| n as u32);
        items.push(DiagnosticEntry {
            severity,
            file,
            line: line_no,
            message: text,
        });
    }
    items
}

/// Parse `tsc --noEmit --pretty false` diagnostic lines (`path(line,col): error TSxxxx: msg`).
pub fn parse_tsc_diagnostics(output: &str) -> Vec<DiagnosticEntry> {
    let mut items = Vec::new();
    for line in output.lines() {
        let Some((loc, rest)) = line.split_once("): ") else {
            continue;
        };
        let Some((file, coords)) = loc.rsplit_once('(') else {
            continue;
        };
        let line_no = coords.split(',').next().and_then(|s| s.parse::<u32>().ok());
        let severity = if rest.starts_with("error ") {
            DiagnosticSeverity::Error
        } else if rest.starts_with("warning ") {
            DiagnosticSeverity::Warning
        } else {
            continue;
        };
        items.push(DiagnosticEntry {
            severity,
            file: file.trim().to_string(),
            line: line_no,
            message: rest.trim().to_string(),
        });
    }
    items
}

/// Parse `ruff check --output-format=json` array output.
pub fn parse_ruff_json_diagnostics(output: &str) -> Vec<DiagnosticEntry> {
    let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(output) else {
        return Vec::new();
    };
    arr.into_iter()
        .filter_map(|item| {
            let file = item.get("filename")?.as_str()?.to_string();
            let message = item.get("message")?.as_str()?.to_string();
            let line = item
                .get("location")
                .and_then(|l| l.get("row"))
                .and_then(|v| v.as_u64())
                .map(|n| n as u32);
            Some(DiagnosticEntry {
                severity: DiagnosticSeverity::Warning,
                file,
                line,
                message,
            })
        })
        .collect()
}

/// Scaffold a starter `AGENTS.md` for `/init` by inspecting project manifests.
/// Refuses to overwrite an existing `AGENTS.md` unless `force` is true.
pub fn scaffold_agents_md(root: &Path, force: bool) -> Result<std::path::PathBuf> {
    let target = root.join("AGENTS.md");
    if target.exists() && !force {
        return Err(eyre!(
            "{} already exists (pass `/init --force` to overwrite)",
            target.display()
        ));
    }

    let project_name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "project".into());

    let mut stack = Vec::new();
    let mut verify_cmds = Vec::new();
    if root.join("Cargo.toml").is_file() {
        stack.push("Rust (Cargo)");
        verify_cmds.push("`cargo fmt --all -- --check`");
        verify_cmds.push("`cargo clippy --workspace --all-targets -- -D warnings`");
        verify_cmds.push("`cargo test --workspace`");
    }
    if root.join("package.json").is_file() {
        stack.push("Node.js / TypeScript");
        verify_cmds.push("`npm test`");
    }
    if root.join("pyproject.toml").is_file() {
        stack.push("Python");
        verify_cmds.push("`pytest`");
    }
    if root.join("go.mod").is_file() {
        stack.push("Go");
        verify_cmds.push("`go test ./...`");
    }
    if stack.is_empty() {
        stack.push("General workspace");
    }
    if verify_cmds.is_empty() {
        verify_cmds.push("Run the repository's primary build and test command before finishing.");
    }

    let content = format!(
        "# {project_name} — Agent Guidelines\n\n\
         ## Project Stack\n\
         - Detected: {}\n\n\
         ## Verification Commands\n\
         {}\n\n\
         ## Editing Discipline\n\
         - Keep diffs focused and preserve existing tests and public contracts.\n\
         - Never commit secrets, API keys, or untracked temporary artifacts.\n\
         - Add targeted unit tests for every bug fix or new behavior.\n",
        stack.join(", "),
        verify_cmds
            .into_iter()
            .map(|c| format!("- {c}"))
            .collect::<Vec<_>>()
            .join("\n"),
    );

    std::fs::write(&target, content)?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsers_extract_cargo_tsc_and_ruff_diagnostics() {
        let cargo_out = concat!(
            "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"error\",\"message\":\"cannot find value `x`\",\"spans\":[{\"file_name\":\"src/main.rs\",\"line_start\":42,\"is_primary\":true}]}}\n",
            "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"warning\",\"message\":\"unused variable: `y`\",\"spans\":[{\"file_name\":\"src/lib.rs\",\"line_start\":7,\"is_primary\":true}]}}\n"
        );
        let parsed = parse_cargo_json_diagnostics(cargo_out);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].severity, DiagnosticSeverity::Error);
        assert_eq!(parsed[0].file, "src/main.rs");
        assert_eq!(parsed[0].line, Some(42));
        assert_eq!(parsed[1].severity, DiagnosticSeverity::Warning);

        let tsc_out =
            "src/index.ts(12,5): error TS2322: Type 'string' is not assignable to type 'number'.\n";
        let tsc = parse_tsc_diagnostics(tsc_out);
        assert_eq!(tsc.len(), 1);
        assert_eq!(tsc[0].file, "src/index.ts");
        assert_eq!(tsc[0].line, Some(12));

        let ruff_out =
            "[{\"filename\":\"app.py\",\"message\":\"Unused import\",\"location\":{\"row\":3}}]";
        let ruff = parse_ruff_json_diagnostics(ruff_out);
        assert_eq!(ruff.len(), 1);
        assert_eq!(ruff[0].file, "app.py");
        assert_eq!(ruff[0].line, Some(3));
    }

    #[test]
    fn scaffold_agents_md_detects_stack_and_protects_existing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname=\"demo\"\n").unwrap();
        let created = scaffold_agents_md(dir.path(), false).unwrap();
        let body = std::fs::read_to_string(&created).unwrap();
        assert!(body.contains("Rust (Cargo)"));
        assert!(body.contains("cargo test --workspace"));
        assert!(scaffold_agents_md(dir.path(), false).is_err());
        assert!(scaffold_agents_md(dir.path(), true).is_ok());
    }
}
