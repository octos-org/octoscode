//! External policies: a decision this tool makes by a fixed rule can be
//! asked of a program outside it instead, so the rule can change without
//! rebuilding the tool.
//!
//! The caller stays in charge. It gathers the facts, hands them over as
//! one JSON document on stdin, reads one JSON object from stdout, checks
//! that answer against what a policy is allowed to say, and falls back to
//! its own rule when the policy fails, runs out of time or answers out of
//! bounds. A policy never touches the log, a lock or a gate.
//!
//! A policy is any command. With the `relax` cargo feature it can also be
//! a Rust package run straight from source by the Relax JIT
//! (<https://github.com/makepad/relax>), which is what makes editing one
//! a matter of seconds. Relax is an external program found at run time,
//! never a dependency of this crate.

#[cfg(feature = "relax")]
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

/// How long a policy given as a command may take.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
/// A package run by Relax compiles itself on its first run.
#[cfg(feature = "relax")]
const RELAX_TIMEOUT: Duration = Duration::from_secs(180);
/// More output than this is not a decision.
const MAX_OUTPUT: u64 = 1 << 20;
/// Maximum diagnostic stderr characters included in an error message.
const STDERR_TAIL_CHARS: usize = 400;

pub enum Source {
    /// A command line, split the way a shell would; no shell runs it.
    Command(String),
    /// A Rust package directory, run by Relax.
    #[cfg(feature = "relax")]
    Package(PathBuf),
}

/// `--policy-crate <目录>`: a policy written as a Rust package.
#[cfg(feature = "relax")]
pub fn package(dir: &str) -> Result<Source, String> {
    let dir = PathBuf::from(dir);
    package_name(&dir)?;
    Ok(Source::Package(dir))
}

#[cfg(not(feature = "relax"))]
pub fn package(_dir: &str) -> Result<Source, String> {
    Err(
        "这个构建没有带 Relax 支持:用 `cargo build --features relax` 构建,或把策略做成命令交给 --policy"
            .to_string(),
    )
}

/// The `name` of the `[package]` table of `<dir>/Cargo.toml`.
#[cfg(feature = "relax")]
fn package_name(dir: &std::path::Path) -> Result<String, String> {
    let manifest = dir.join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest)
        .map_err(|e| format!("读不了 {}: {e}", manifest.display()))?;
    let mut in_package = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if in_package && key.trim() == "name" {
            let name = value.trim().trim_matches('"');
            let plain = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            if plain {
                return Ok(name.to_string());
            }
        }
    }
    Err(format!("{} 里没有 [package] 的 name", manifest.display()))
}

fn invocation(source: &Source) -> Result<(Command, Duration), String> {
    match source {
        Source::Command(line) => {
            let words = shlex::split(line)
                .filter(|w| !w.is_empty())
                .ok_or("命令写法不对")?;
            let mut command = Command::new(&words[0]);
            command.args(&words[1..]);
            Ok((command, COMMAND_TIMEOUT))
        }
        #[cfg(feature = "relax")]
        Source::Package(dir) => {
            let name = package_name(dir)?;
            let relax = std::env::var("OLP_RELAX")
                .ok()
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| "relax".to_string());
            // --unattended: a panic or a compile error ends the run instead
            // of waiting for somebody to attach.
            let mut command = Command::new(relax);
            command
                .args(["run", "--unattended", "--quiet", &name])
                .current_dir(dir);
            Ok((command, RELAX_TIMEOUT))
        }
    }
}

/// Last `STDERR_TAIL_CHARS` characters of `stderr`, normalized to a single
/// trimmed line. Returns `None` when empty.
fn stderr_tail(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let single: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.is_empty() {
        return None;
    }
    let count = single.chars().count();
    if count <= STDERR_TAIL_CHARS {
        Some(single)
    } else {
        let tail: String = single.chars().skip(count - STDERR_TAIL_CHARS).collect();
        Some(format!("…{tail}"))
    }
}

/// Runs the policy on `input` and returns the JSON object it printed (the
/// last line of stdout that opens one). `Err` says why there is none.
pub fn ask(source: &Source, input: Vec<u8>) -> Result<String, String> {
    ask_with_timeout(source, input, None)
}

fn ask_with_timeout(
    source: &Source,
    input: Vec<u8>,
    timeout_override: Option<Duration>,
) -> Result<String, String> {
    let (command, default_timeout) = invocation(source)?;
    let timeout = timeout_override.unwrap_or(default_timeout);
    let opts = super::proc::Options {
        max_output: Some(MAX_OUTPUT as usize),
        isolate_group: true,
    };
    let ran = match super::proc::run_with_detailed(command, Some(&input), timeout, opts) {
        Ok(ran) => ran,
        Err(super::proc::DetailedRunError::Spawn(e)) => return Err(format!("起不来: {e}")),
        Err(super::proc::DetailedRunError::Timeout { stderr }) => {
            return Err(match stderr_tail(&stderr) {
                Some(tail) => format!("超过 {} 秒没有结束: {tail}", timeout.as_secs()),
                None => format!("超过 {} 秒没有结束", timeout.as_secs()),
            });
        }
    };
    if ran.code != Some(0) {
        let code = ran.code.unwrap_or(-1);
        return Err(match stderr_tail(&ran.stderr) {
            Some(tail) => format!("退出码 {code}: {tail}"),
            None => format!("退出码 {code}"),
        });
    }
    if ran.truncated {
        return Err("输出超过 1 MiB,不算决定".to_string());
    }
    let text = ran.stdout_text();
    text.lines()
        .rev()
        .find(|line| line.trim_start().starts_with('{'))
        .map(str::to_string)
        .ok_or_else(|| "输出里没有 JSON".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn non_zero_policy_exit_surfaces_bounded_single_line_stderr_tail() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fail-policy.sh");
        let long_prefix = "x".repeat(600);
        std::fs::write(
            &script,
            format!("#!/bin/sh\nprintf '%s\\nfinal-cause-marker\\n' '{long_prefix}' >&2\nexit 2\n"),
        )
        .unwrap();
        let source = Source::Command(format!("sh {}", script.display()));
        let err = ask(&source, b"{}".to_vec()).unwrap_err();
        assert!(err.starts_with("退出码 2: …"), "{err}");
        assert!(err.contains("final-cause-marker"), "{err}");
        assert!(!err.contains('\n'), "stderr must be single-line: {err}");
        assert!(err.chars().count() <= STDERR_TAIL_CHARS + 32, "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_policy_process_group_and_reports_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let script = dir.path().join("slow-policy.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho 'policy-hung-hint' >&2\nsleep 30 & echo $! > '{}'; wait\n",
                pid_file.display()
            ),
        )
        .unwrap();
        let source = Source::Command(format!("sh {}", script.display()));
        let err = ask_with_timeout(&source, b"{}".to_vec(), Some(Duration::from_millis(400)))
            .unwrap_err();
        assert!(err.contains("超过"), "{err}");
        assert!(err.contains("policy-hung-hint"), "{err}");
        let pid_text = std::fs::read_to_string(&pid_file).expect("grandchild pid recorded");
        let gpid: i32 = pid_text.trim().parse().expect("valid pid");
        let pid = rustix::process::Pid::from_raw(gpid).expect("positive pid");
        let mut gone = false;
        for _ in 0..40 {
            if rustix::process::test_kill_process(pid).is_err() {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            gone,
            "policy grandchild pid {gpid} is still alive after timeout"
        );
    }

    #[cfg(unix)]
    #[test]
    fn oversize_policy_output_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("huge-policy.sh");
        // Emit valid JSON line plus >1 MiB of padding so `ran.truncated` is true.
        std::fs::write(
            &script,
            "#!/bin/sh\necho '{\"stalled\":false,\"alerts\":[]}'\ndd if=/dev/zero bs=1024 count=1050 2>/dev/null | tr '\\0' 'a'\n",
        )
        .unwrap();
        let source = Source::Command(format!("sh {}", script.display()));
        let err = ask(&source, b"{}".to_vec()).unwrap_err();
        assert!(err.contains("输出超过 1 MiB"), "{err}");
    }
}
