//! Running another program with an end in sight: one place for "run it,
//! give it this much time, take what it printed".
//!
//! Two things every caller needs and each used to get slightly differently:
//!
//! - a deadline for the whole run, not only for connecting (an ssh that
//!   connected and then stalls is killed at the deadline);
//! - not waiting on the pipes after the program has ended. A grandchild
//!   that inherited stdout or stderr keeps them open; what was printed up
//!   to a short grace after the exit is what the run printed.

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Maximum bytes retained from a child's stdout or stderr by [`run`].
/// Anything past this cap is still drained to EOF so the child never
/// blocks on a full pipe buffer.
pub const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

/// How long the pipes may stay open after the program itself has ended.
const PIPE_GRACE: Duration = Duration::from_secs(2);

/// A whole request to the other machine: connect, send, be answered.
const SSH_SECONDS: u64 = 60;

pub struct Ran {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Ran {
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

#[derive(Debug)]
pub enum RunError {
    Spawn(std::io::Error),
    Timeout,
}

/// The time one ssh request may take in all (`OLP_SSH_TIMEOUT` seconds,
/// default 60).
pub fn ssh_limit() -> Duration {
    let seconds = std::env::var("OLP_SSH_TIMEOUT")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(SSH_SECONDS);
    Duration::from_secs(seconds)
}

/// Deadline for local helper commands (`herdr`, `ps`). Tests can shorten
/// it via `OLP_CMD_TIMEOUT_MS` (milliseconds) without touching production
/// defaults.
pub(super) fn cmd_limit(default: Duration) -> Duration {
    std::env::var("OLP_CMD_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(default)
}

/// Atomically replace `path` with `bytes`: create parent directories if
/// needed, write to a sibling temp file, fsync, and persist over `path`.
pub(super) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_atomic_inner(path, bytes, None)
}

/// Like [`write_atomic`], setting Unix file permissions `mode` (e.g. `0o644`)
/// before renaming into place.
#[cfg_attr(not(unix), allow(unused_variables))]
pub(super) fn write_atomic_mode(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    write_atomic_inner(path, bytes, Some(mode))
}

fn write_atomic_inner(path: &Path, bytes: &[u8], mode: Option<u32>) -> std::io::Result<()> {
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

struct Pipe {
    bytes: Arc<Mutex<Vec<u8>>>,
    ended: mpsc::Receiver<()>,
}

fn drain(pipe: Option<impl Read + Send + 'static>, cap: usize) -> Pipe {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let (tx, ended) = mpsc::channel();
    let sink = Arc::clone(&bytes);
    std::thread::spawn(move || {
        if let Some(mut pipe) = pipe {
            let mut remaining = cap;
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let take = n.min(remaining);
                        if take > 0 {
                            if let Ok(mut held) = sink.lock() {
                                held.extend_from_slice(&chunk[..take]);
                            }
                            remaining -= take;
                        }
                    }
                }
            }
        }
        let _ = tx.send(());
    });
    Pipe { bytes, ended }
}

impl Pipe {
    /// What arrived, waiting until `until` at most for the pipe to close.
    fn take(self, until: Instant) -> Vec<u8> {
        let left = until.saturating_duration_since(Instant::now());
        let _ = self.ended.recv_timeout(left);
        self.bytes
            .lock()
            .map(|held| held.clone())
            .unwrap_or_default()
    }
}

#[cfg(unix)]
fn kill_tree(child: &mut Child) {
    if let Some(pid) = i32::try_from(child.id())
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    let _ = child.kill();
}

#[cfg(not(unix))]
fn kill_tree(child: &mut Child) {
    let _ = child.kill();
}

/// Run `cmd` to its end, or kill it at the deadline. `stdin` is written
/// from its own thread, so a program that never reads does not block the
/// caller; `None` gives it no stdin at all.
pub fn run(cmd: Command, stdin: Option<&[u8]>, limit: Duration) -> Result<Ran, RunError> {
    run_with_cap(cmd, stdin, limit, MAX_OUTPUT_BYTES)
}

/// Like [`run`], retaining at most `cap` bytes each of stdout and stderr
/// while continuing to drain the pipes to EOF.
pub fn run_with_cap(
    mut cmd: Command,
    stdin: Option<&[u8]>,
    limit: Duration,
    cap: usize,
) -> Result<Ran, RunError> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Own process group so a timeout kills grandchildren as well.
        cmd.process_group(0);
    }
    let mut child = cmd
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(RunError::Spawn)?;
    if let (Some(mut pipe), Some(input)) = (child.stdin.take(), stdin) {
        let input = input.to_vec();
        // A request refused before stdin is read closes the pipe first.
        std::thread::spawn(move || {
            let _ = pipe.write_all(&input);
        });
    }
    let out = drain(child.stdout.take(), cap);
    let err = drain(child.stderr.take(), cap);
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                kill_tree(&mut child);
                let _ = child.wait();
                return Err(RunError::Timeout);
            }
        }
    };
    let grace = Instant::now() + PIPE_GRACE;
    Ok(Ran {
        code: status.code(),
        stdout: out.take(grace),
        stderr: err.take(grace),
    })
}

/// One word for a POSIX shell line, quoted only when it has to be (the
/// form Python's `shlex.quote` gives, which the scripts printed).
pub fn quote(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\"'\"'"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_program_that_outlives_the_limit_is_killed() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30"]);
        let started = Instant::now();
        let ran = run(cmd, None, Duration::from_millis(200));
        assert!(matches!(ran, Err(RunError::Timeout)));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn a_grandchild_holding_the_pipes_does_not_hold_the_caller() {
        // The shell ends at once; the sleep it left behind keeps stdout
        // and stderr open for half a minute.
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo said; sleep 30 & exit 0"]);
        let started = Instant::now();
        let ran = run(cmd, None, Duration::from_secs(20)).expect("the shell ran");
        assert_eq!(ran.code, Some(0));
        assert_eq!(ran.stdout_text().trim(), "said");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn stdin_reaches_the_program_and_an_unread_stdin_does_not_block() {
        let mut cat = Command::new("cat");
        cat.arg("-");
        let ran = run(cat, Some(b"hello"), Duration::from_secs(10)).expect("cat ran");
        assert_eq!(ran.stdout, b"hello");
        let mut deaf = Command::new("sh");
        deaf.args(["-c", "exit 3"]);
        let big = vec![b'x'; 1 << 20];
        let ran = run(deaf, Some(&big), Duration::from_secs(10)).expect("sh ran");
        assert_eq!(ran.code, Some(3));
    }

    #[test]
    fn quoting_leaves_plain_words_alone() {
        assert_eq!(quote("a/b-c.d"), "a/b-c.d");
        assert_eq!(quote("two words"), "'two words'");
        assert_eq!(quote("it's"), "'it'\"'\"'s'");
        assert_eq!(quote(""), "''");
    }

    #[cfg(unix)]
    #[test]
    fn output_is_capped_without_deadlocking_the_child() {
        // 256 KiB exceeds typical OS pipe buffers (64 KiB) so the child
        // would deadlock if the reader stopped draining after the cap.
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "dd if=/dev/zero bs=1024 count=256 2>/dev/null | tr '\\0' 'a'",
        ]);
        let ran = run_with_cap(cmd, None, Duration::from_secs(10), 1024).expect("sh ran");
        assert_eq!(ran.code, Some(0));
        assert_eq!(ran.stdout.len(), 1024);
        assert!(ran.stdout.iter().all(|&b| b == b'a'));
    }

    #[cfg(unix)]
    #[test]
    fn process_group_is_killed_on_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            &format!("sleep 30 & echo $! > '{}'; wait", pid_file.display()),
        ]);
        let ran = run(cmd, None, Duration::from_millis(500));
        assert!(matches!(ran, Err(RunError::Timeout)));
        let pid_text = std::fs::read_to_string(&pid_file).expect("grandchild pid written");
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
        assert!(gone, "grandchild pid {gpid} is still alive after timeout");
    }

    #[test]
    fn write_atomic_replaces_without_stray_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("nested").join("state.json");
        write_atomic(&target, b"{\"v\":1}").expect("first write");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{\"v\":1}");
        write_atomic(&target, b"{\"v\":2}").expect("second write");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{\"v\":2}");
        let entries: Vec<String> = std::fs::read_dir(target.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["state.json"]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let plist = dir.path().join("job.plist");
            write_atomic_mode(&plist, b"<plist/>", 0o644).expect("mode write");
            let mode = std::fs::metadata(&plist).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o644);
        }
    }
}
