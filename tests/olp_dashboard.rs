//! Integration tests for `octoscode olp dashboard`
//! (spec: `specs/task-olp-dashboard.spec.md`).

#[path = "support/olp_env.rs"]
mod olp_env;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use octoscode::olp::log::{Draft, Log};
use serde_json::{Value, json};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_octoscode")
}

struct DashboardProc {
    child: Child,
    addr: String,
}

impl DashboardProc {
    fn spawn(args: &[&str], envs: &[(&str, &str)]) -> Self {
        let mut cmd = Command::new(bin());
        cmd.arg("olp").arg("dashboard").args(args);
        cmd.env_remove("OLP_DASHBOARD_AUTH");
        cmd.env_remove("OLP_OUTER_AGENT");
        cmd.env_remove("OLP_UNITS_DIR");
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn octoscode olp dashboard");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let n = reader.read_line(&mut line).expect("read startup URL line");
        assert!(n > 0, "dashboard exited before printing startup URL");
        let url = line.trim();
        let addr = url
            .strip_prefix("http://")
            .and_then(|s| s.strip_suffix('/'))
            .unwrap_or_else(|| panic!("unexpected startup URL: {url:?}"))
            .to_string();
        Self { child, addr }
    }
}

impl Drop for DashboardProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct HttpResp {
    status_line: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl HttpResp {
    fn status_code(&self) -> u16 {
        self.status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn http_request(addr: &str, method: &str, path: &str, extra_headers: &[(&str, &str)]) -> HttpResp {
    let mut stream = TcpStream::connect(addr).expect("connect to dashboard");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    stream.flush().unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8(raw).expect("utf-8 HTTP response");
    let (head, body) = text
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("malformed HTTP response: {text:?}"));
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default().to_string();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    HttpResp {
        status_line,
        headers,
        body: body.to_string(),
    }
}

fn b64(input: &str) -> String {
    octoscode::olp::dashboard::base64_encode(input.as_bytes())
}

fn dir_snapshot(root: &Path) -> BTreeSet<PathBuf> {
    let mut out = BTreeSet::new();
    fn walk(base: &Path, cur: &Path, out: &mut BTreeSet<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(cur) else {
            return;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if let Ok(rel) = p.strip_prefix(base) {
                out.insert(rel.to_path_buf());
            }
            if p.is_dir() {
                walk(base, &p, out);
            }
        }
    }
    walk(root, root, &mut out);
    out
}

fn seed_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let log_dir = dir.path().join("log");
    let units_dir = dir.path().join("units");
    std::fs::create_dir_all(&log_dir).unwrap();
    std::fs::create_dir_all(units_dir.join("heartbeat")).unwrap();

    // Seed unit registry + one healthy heartbeat.
    std::fs::write(
        units_dir.join("registry.tsv"),
        "# unit\thostname\tmac\thostkey\tserial\tenabled\tnote\n\
         m01\tbox1\taa:bb:cc:dd:ee:01\t\t\tyes\tprimary\n\
         m02\tbox2\taa:bb:cc:dd:ee:02\t\t\tyes\tno-hb\n",
    )
    .unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let hb = json!({
        "unit": "m01",
        "hostname": "box1",
        "macs": ["aa:bb:cc:dd:ee:01"],
        "received_at": now,
        "permission": "full",
        "backends": ["codex"],
        "agents": [{"kind": "codex", "pane": "p1", "status": "idle"}],
        "reviewers": [{"kind": "claude", "installed": true, "logged_in": true}],
        "checks": [
            {"name": "agent", "ok": true},
            {"name": "disk", "ok": true},
            {"name": "full", "ok": true}
        ]
    });
    std::fs::write(units_dir.join("heartbeat/m01.json"), hb.to_string()).unwrap();

    // Seed two cards: #1 open (claimed + blocked) and #2 settled (accepted + usage).
    let log = Log::at(&log_dir);
    log.append(Draft {
        kind: "dispatched".into(),
        card: Some(1),
        actor: "外环(hub)".into(),
        unit: Some("m01".into()),
        data: json!({
            "title": "Harden SSE framing",
            "impl": "codex",
            "review": ["claude"],
            "parent": {"card": 42}
        }),
        ..Default::default()
    })
    .unwrap();
    log.append(Draft {
        kind: "progress".into(),
        card: Some(1),
        actor: "单元(m01)".into(),
        unit: Some("m01".into()),
        data: json!({"node": "claimed"}),
        ..Default::default()
    })
    .unwrap();
    log.append(Draft {
        kind: "ack".into(),
        card: Some(1),
        actor: "单元(m01)".into(),
        unit: Some("m01".into()),
        data: json!({"result": "blocked", "text": "waiting for upstream"}),
        ..Default::default()
    })
    .unwrap();

    log.append(Draft {
        kind: "dispatched".into(),
        card: Some(2),
        actor: "外环(hub)".into(),
        unit: Some("m01".into()),
        data: json!({
            "title": "Add metrics endpoint",
            "impl": "claude",
            "review": ["codex"]
        }),
        ..Default::default()
    })
    .unwrap();
    log.append(Draft {
        kind: "progress".into(),
        card: Some(2),
        actor: "单元(m01)".into(),
        unit: Some("m01".into()),
        data: json!({"node": "claimed"}),
        ..Default::default()
    })
    .unwrap();
    log.append(Draft {
        kind: "usage".into(),
        card: Some(2),
        actor: "单元(m01)".into(),
        unit: Some("m01".into()),
        data: json!({
            "input_tokens": 1200,
            "output_tokens": 350,
            "cost_usd": 0.12,
            "seconds": 45
        }),
        ..Default::default()
    })
    .unwrap();
    log.append(Draft {
        kind: "pushed".into(),
        card: Some(2),
        actor: "单元(m01)".into(),
        unit: Some("m01".into()),
        data: json!({"branch": "task/2", "sha": "abcdef0123456789"}),
        ..Default::default()
    })
    .unwrap();
    log.append(Draft {
        kind: "ack".into(),
        card: Some(2),
        actor: "单元(m01)".into(),
        unit: Some("m01".into()),
        data: json!({"result": "done", "text": "verified"}),
        ..Default::default()
    })
    .unwrap();
    log.append(Draft {
        kind: "accepted".into(),
        card: Some(2),
        actor: "外环(hub)".into(),
        unit: Some("m01".into()),
        data: json!({"text": "LGTM"}),
        ..Default::default()
    })
    .unwrap();

    // Remove lock file left by test fixture creation so we can prove dashboard is strictly read-only.
    let _ = std::fs::remove_file(log_dir.join("events.lock"));

    (dir, log_dir, units_dir)
}

#[test]
fn serves_html_and_snapshot_read_only() {
    let (_dir, log_dir, units_dir) = seed_fixture();
    let log_before = dir_snapshot(&log_dir);
    let units_before = dir_snapshot(&units_dir);

    let srv = DashboardProc::spawn(
        &[
            "--log",
            log_dir.to_str().unwrap(),
            "--units-dir",
            units_dir.to_str().unwrap(),
            "--bind",
            "127.0.0.1:0",
            "--interval",
            "1",
        ],
        &[],
    );

    // 1. GET /
    let html = http_request(&srv.addr, "GET", "/", &[]);
    assert_eq!(html.status_code(), 200);
    assert!(
        html.header("content-type")
            .unwrap_or_default()
            .contains("text/html")
    );
    assert_eq!(html.header("cache-control"), Some("no-store"));
    assert!(html.body.contains("<!doctype html>") || html.body.contains("<html"));

    // 2. GET /api/snapshot
    let snap_resp = http_request(&srv.addr, "GET", "/api/snapshot", &[]);
    assert_eq!(snap_resp.status_code(), 200);
    assert!(
        snap_resp
            .header("content-type")
            .unwrap_or_default()
            .contains("application/json")
    );
    assert_eq!(snap_resp.header("cache-control"), Some("no-store"));

    let snap: Value = serde_json::from_str(&snap_resp.body).expect("valid snapshot JSON");
    assert_eq!(snap["head_seq"], 9);
    assert!(snap["duty"].is_null());
    assert_eq!(snap["outer"]["agent"], "hub");
    assert_eq!(snap["outer"]["source"], "log");
    assert!(snap["outer"]["pid"].is_null());
    assert_eq!(snap["counts"]["total_cards"], 2);
    assert_eq!(snap["counts"]["inbox"], 1);
    assert_eq!(snap["counts"]["settled"], 1);
    assert_eq!(snap["counts"]["blocked"], 1);
    assert_eq!(snap["counts"]["units_total"], 2);
    assert_eq!(snap["counts"]["units_healthy"], 1);
    assert_eq!(snap["counts"]["units_stale"], 1);

    // Verify units enrichment.
    let units = snap["units"].as_array().expect("units array");
    let m01 = units.iter().find(|u| u["unit"] == "m01").expect("m01 unit");
    assert_eq!(m01["state"], "healthy");
    assert_eq!(m01["open_cards"], 1);
    assert_eq!(m01["open_card_numbers"], json!([1]));

    // Verify cards array & fields.
    let cards = snap["cards"].as_array().expect("cards array");
    assert_eq!(cards.len(), 2);
    let c1 = cards.iter().find(|c| c["number"] == 1).expect("card #1");
    assert_eq!(c1["impl_by"], "codex");
    assert_eq!(c1["parent"], 42);
    assert_eq!(c1["partition"], "inbox");
    assert_eq!(c1["claimed"], true);
    assert_eq!(c1["blocked"], true);
    assert_eq!(c1["timeline"].as_array().unwrap().len(), 3);

    let c2 = cards.iter().find(|c| c["number"] == 2).expect("card #2");
    assert_eq!(c2["partition"], "settled");
    assert_eq!(c2["pushed"], true);
    assert_eq!(c2["metrics"]["usage"]["input_tokens"], 1200);
    assert_eq!(c2["metrics"]["usage"]["output_tokens"], 350);

    // Verify events newest-first.
    let events = snap["events"].as_array().expect("events array");
    assert_eq!(events.len(), 9);
    assert_eq!(events[0]["seq"], 9);
    assert_eq!(events[8]["seq"], 1);

    // Verify metrics structure.
    assert_eq!(snap["metrics"]["summary"]["cards"], 2);
    assert_eq!(snap["metrics"]["summary"]["accepted"], 1);
    assert!(snap["metrics"]["by_unit"]["m01"].is_object());
    assert!(snap["metrics"]["by_cluster"].is_object());

    // Strictly read-only: no files or locks created in --log or --units-dir.
    assert_eq!(dir_snapshot(&log_dir), log_before);
    assert_eq!(dir_snapshot(&units_dir), units_before);
    assert!(!log_dir.join("events.lock").exists());
    assert!(!units_dir.join("registry.tsv.lock").exists());
}

#[test]
fn sse_stream_pushes_initial_and_live_updates() {
    let (_dir, log_dir, units_dir) = seed_fixture();
    let srv = DashboardProc::spawn(
        &[
            "--log",
            log_dir.to_str().unwrap(),
            "--units-dir",
            units_dir.to_str().unwrap(),
            "--bind",
            ":0",
            "--interval",
            "1",
        ],
        &[],
    );

    let mut stream = TcpStream::connect(&srv.addr).expect("connect SSE");
    stream
        .set_read_timeout(Some(Duration::from_secs(6)))
        .unwrap();
    stream
        .write_all(
            format!(
                "GET /api/stream HTTP/1.1\r\nHost: {}\r\nAccept: text/event-stream\r\n\r\n",
                srv.addr
            )
            .as_bytes(),
        )
        .unwrap();
    stream.flush().unwrap();

    let mut reader = BufReader::new(stream);
    let mut header_block = String::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).expect("read SSE header");
        if line == "\r\n" || line.is_empty() {
            break;
        }
        header_block.push_str(&line);
    }
    assert!(header_block.starts_with("HTTP/1.1 200 OK"));
    assert!(
        header_block
            .to_ascii_lowercase()
            .contains("text/event-stream")
    );

    // Read one SSE event frame (`event: snapshot\ndata: {...}\n\n`).
    let read_sse_snapshot = |r: &mut BufReader<TcpStream>| -> Value {
        let mut event_name = String::new();
        let mut data = String::new();
        loop {
            let mut line = String::new();
            let n = r.read_line(&mut line).expect("read SSE frame line");
            assert!(n > 0, "unexpected EOF on SSE stream");
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                if !data.is_empty() {
                    assert_eq!(event_name, "snapshot");
                    return serde_json::from_str(&data).expect("valid JSON in SSE data");
                }
                continue;
            }
            if trimmed.starts_with(':') {
                continue;
            }
            if let Some(ev) = trimmed.strip_prefix("event:") {
                event_name = ev.trim().to_string();
            } else if let Some(d) = trimmed.strip_prefix("data:") {
                data.push_str(d.trim());
            }
        }
    };

    let first = read_sse_snapshot(&mut reader);
    assert_eq!(first["head_seq"], 9);

    // Append a new event to the log and verify SSE pushes the updated snapshot.
    Log::at(&log_dir)
        .append(Draft {
            kind: "note".into(),
            card: Some(1),
            actor: "外环(hub)".into(),
            data: json!({"text": "unblocked upstream"}),
            ..Default::default()
        })
        .unwrap();

    let updated = read_sse_snapshot(&mut reader);
    assert_eq!(updated["head_seq"], 10);
    assert_eq!(updated["events"][0]["seq"], 10);
}

#[test]
fn basic_auth_flag_protects_all_routes() {
    let (_dir, log_dir, units_dir) = seed_fixture();
    let srv = DashboardProc::spawn(
        &[
            "--log",
            log_dir.to_str().unwrap(),
            "--units-dir",
            units_dir.to_str().unwrap(),
            "--bind",
            "127.0.0.1:0",
            "--auth",
            "admin:s3cr3t:pass",
        ],
        &[],
    );

    let wrong_hdr = format!("Basic {}", b64("admin:wrong"));
    let good_hdr = format!("basic {}", b64("admin:s3cr3t:pass"));

    for path in ["/", "/api/snapshot", "/api/stream"] {
        // Missing Authorization -> 401 + WWW-Authenticate: Basic
        let r_none = http_request(&srv.addr, "GET", path, &[]);
        assert_eq!(r_none.status_code(), 401, "missing auth on {path}");
        assert!(
            r_none
                .header("www-authenticate")
                .unwrap_or_default()
                .starts_with("Basic "),
            "missing WWW-Authenticate on {path}"
        );
        assert_eq!(r_none.header("cache-control"), Some("no-store"));

        // Wrong password -> 401
        let r_wrong = http_request(&srv.addr, "GET", path, &[("Authorization", &wrong_hdr)]);
        assert_eq!(r_wrong.status_code(), 401, "wrong auth on {path}");
    }

    // Valid credentials -> 200 on / and /api/snapshot
    let r_html = http_request(&srv.addr, "GET", "/", &[("authorization", &good_hdr)]);
    assert_eq!(r_html.status_code(), 200);
    let r_json = http_request(
        &srv.addr,
        "GET",
        "/api/snapshot",
        &[("Authorization", &good_hdr)],
    );
    assert_eq!(r_json.status_code(), 200);

    // Valid credentials -> 200 on /api/stream
    let mut stream = TcpStream::connect(&srv.addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .write_all(
            format!(
                "GET /api/stream HTTP/1.1\r\nHost: {}\r\nAuthorization: {}\r\n\r\n",
                srv.addr, good_hdr
            )
            .as_bytes(),
        )
        .unwrap();
    let mut first_line = String::new();
    BufReader::new(stream).read_line(&mut first_line).unwrap();
    assert!(first_line.starts_with("HTTP/1.1 200 OK"), "{first_line:?}");
}

#[test]
fn basic_auth_env_fallback_protects_routes() {
    let (_dir, log_dir, units_dir) = seed_fixture();
    let srv = DashboardProc::spawn(
        &[
            "--log",
            log_dir.to_str().unwrap(),
            "--units-dir",
            units_dir.to_str().unwrap(),
            "--bind",
            "127.0.0.1:0",
        ],
        &[("OLP_DASHBOARD_AUTH", "viewer:token123")],
    );

    let unauth = http_request(&srv.addr, "GET", "/api/snapshot", &[]);
    assert_eq!(unauth.status_code(), 401);
    assert!(
        unauth
            .header("www-authenticate")
            .unwrap_or_default()
            .starts_with("Basic ")
    );

    let good = format!("Basic {}", b64("viewer:token123"));
    let ok = http_request(
        &srv.addr,
        "GET",
        "/api/snapshot",
        &[("Authorization", &good)],
    );
    assert_eq!(ok.status_code(), 200);
}

#[test]
fn unknown_path_404_and_non_get_405() {
    let (_dir, log_dir, units_dir) = seed_fixture();
    let srv = DashboardProc::spawn(
        &[
            "--log",
            log_dir.to_str().unwrap(),
            "--units-dir",
            units_dir.to_str().unwrap(),
            "--bind",
            "127.0.0.1:0",
        ],
        &[],
    );

    let r404 = http_request(&srv.addr, "GET", "/does-not-exist", &[]);
    assert_eq!(r404.status_code(), 404);

    let r405 = http_request(&srv.addr, "POST", "/api/snapshot", &[]);
    assert_eq!(r405.status_code(), 405);
    assert_eq!(r405.header("allow"), Some("GET"));
}

#[test]
fn cli_validation_and_help_exit_codes() {
    let dir = tempfile::tempdir().unwrap();
    let log_dir = dir.path().to_str().unwrap();

    // --help exits 0
    let help = Command::new(bin())
        .args(["olp", "dashboard", "--help"])
        .output()
        .unwrap();
    assert_eq!(help.status.code(), Some(0));

    // Missing --log exits 2
    let no_log = Command::new(bin())
        .args(["olp", "dashboard"])
        .env_remove("OLP_DASHBOARD_AUTH")
        .output()
        .unwrap();
    assert_eq!(no_log.status.code(), Some(2));

    // Invalid --auth exits 2
    for bad_auth in ["onlyuser", ":nopass", "nouser:"] {
        let out = Command::new(bin())
            .args(["olp", "dashboard", "--log", log_dir, "--auth", bad_auth])
            .env_remove("OLP_DASHBOARD_AUTH")
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for --auth {bad_auth:?}"
        );
    }

    // Invalid --interval exits 2
    let bad_int = Command::new(bin())
        .args(["olp", "dashboard", "--log", log_dir, "--interval", "0"])
        .env_remove("OLP_DASHBOARD_AUTH")
        .output()
        .unwrap();
    assert_eq!(bad_int.status.code(), Some(2));
}

#[test]
fn outer_agent_cli_flag_and_env_override_log_inference() {
    let (_dir, log_dir, units_dir) = seed_fixture();

    // Explicit --outer-agent flag overrides log inference
    let srv_flag = DashboardProc::spawn(
        &[
            "--log",
            log_dir.to_str().unwrap(),
            "--units-dir",
            units_dir.to_str().unwrap(),
            "--bind",
            "127.0.0.1:0",
            "--outer-agent",
            "Claude Code (Opus)",
        ],
        &[("OLP_OUTER_AGENT", "env-fallback")],
    );
    let r1 = http_request(&srv_flag.addr, "GET", "/api/snapshot", &[]);
    assert_eq!(r1.status_code(), 200);
    let s1: Value = serde_json::from_str(&r1.body).unwrap();
    assert_eq!(s1["outer"]["agent"], "Claude Code (Opus)");
    assert_eq!(s1["outer"]["source"], "configured");
    assert!(s1["outer"]["pid"].is_null());

    // OLP_OUTER_AGENT env fallback when --outer-agent is omitted
    let srv_env = DashboardProc::spawn(
        &[
            "--log",
            log_dir.to_str().unwrap(),
            "--units-dir",
            units_dir.to_str().unwrap(),
            "--bind",
            "127.0.0.1:0",
        ],
        &[("OLP_OUTER_AGENT", "Gemini Outer")],
    );
    let r2 = http_request(&srv_env.addr, "GET", "/api/snapshot", &[]);
    assert_eq!(r2.status_code(), 200);
    let s2: Value = serde_json::from_str(&r2.body).unwrap();
    assert_eq!(s2["outer"]["agent"], "Gemini Outer");
    assert_eq!(s2["outer"]["source"], "configured");
}
