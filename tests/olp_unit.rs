#![cfg(unix)]

//! Contract tests for `octoscode olp unit` (SDD spec:
//! `specs/task-olp-unit-registry.spec.md`): unit registration, heartbeats and
//! the health states the hub derives from them.

#[path = "support/olp_env.rs"]
mod olp_env;

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn tool() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_octoscode"))
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

struct Hub {
    dir: tempfile::TempDir,
}

impl Hub {
    fn new() -> Self {
        let hub = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        // A stand-in for herdr, so the developer's own herdr (and whatever
        // agents it runs) never leaks into a test. `agent list` prints
        // herdr/agents.json; `pane process-info --pane P` prints
        // herdr/proc-P.json. Missing files mean "no agents" / an error.
        let dir = hub.herdr_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let script = format!(
            "#!/bin/sh\nd='{d}'\ncase \"$1 $2\" in\n  'agent list') cat \"$d/agents.json\" 2>/dev/null || echo '{{\"result\":{{\"agents\":[]}}}}' ;;\n  'pane process-info') f=\"$d/proc-$(echo \"$4\" | tr : _).json\"; cat \"$f\" 2>/dev/null || echo '{{\"error\":{{\"code\":\"pane_not_found\"}}}}' ;;\n  *) exit 2 ;;\nesac\n",
            d = dir.display()
        );
        let fake = hub.dir.path().join("herdr");
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        hub
    }

    fn herdr_dir(&self) -> PathBuf {
        self.dir.path().join("herdr-state")
    }

    /// What the stand-in herdr reports: agents as (name, kind, status, pane),
    /// and for each pane the argv of its foreground process.
    fn set_agents(&self, agents: &[(&str, &str, &str, &str)], argvs: &[(&str, &[&str])]) {
        let list: Vec<serde_json::Value> = agents
            .iter()
            .map(|(name, kind, status, pane)| {
                serde_json::json!({"name": name, "agent": kind, "agent_status": status, "pane_id": pane})
            })
            .collect();
        std::fs::write(
            self.herdr_dir().join("agents.json"),
            serde_json::json!({"result": {"agents": list}}).to_string(),
        )
        .unwrap();
        for (pane, argv) in argvs {
            let name = std::path::Path::new(argv[0])
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            std::fs::write(
                self.herdr_dir()
                    .join(format!("proc-{}.json", pane.replace(':', "_"))),
                serde_json::json!({"result": {"process_info": {"foreground_processes": [
                    {"name": name, "argv0": name, "argv": argv, "pid": 1}
                ]}}})
                .to_string(),
            )
            .unwrap();
        }
    }

    fn units_dir(&self) -> PathBuf {
        self.dir.path().join("units")
    }

    fn checks_dir(&self) -> PathBuf {
        self.dir.path().join("checks")
    }

    fn cmd(&self) -> Command {
        let mut cmd = Command::new(tool());
        cmd.args(["olp", "unit"])
            .env("OLP_UNITS_DIR", self.units_dir())
            .env("OLP_UNIT_CHECKS_DIR", self.checks_dir())
            .env("OLP_PI_AGENT_DIR", self.dir.path().join("pi-agent"))
            .env("OLP_HERDR", self.dir.path().join("herdr"));
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }

    fn run_stdin(&self, args: &[&str], input: &[u8]) -> Output {
        let mut child = self
            .cmd()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The tool may reject and exit before reading everything.
        let _ = child.stdin.take().unwrap().write_all(input);
        child.wait_with_output().unwrap()
    }

    fn register(&self, unit: &str, hostname: &str, mac: &str) {
        let out = self.run(&["register", unit, "--hostname", hostname, "--mac", mac]);
        assert!(out.status.success(), "register {unit}: {}", stderr(&out));
    }

    fn receive(&self, beat: &serde_json::Value) -> Output {
        self.run_stdin(&["receive"], beat.to_string().as_bytes())
    }

    fn heartbeat_file(&self, unit: &str) -> PathBuf {
        self.units_dir()
            .join("heartbeat")
            .join(format!("{unit}.json"))
    }

    fn status(&self, extra: &[&str]) -> serde_json::Value {
        let mut args = vec!["status", "--json"];
        args.extend_from_slice(extra);
        let out = self.run(&args);
        assert!(out.status.success(), "status: {}", stderr(&out));
        serde_json::from_str(&stdout(&out)).unwrap()
    }

    fn state_of(&self, unit: &str, extra: &[&str]) -> (String, String) {
        let report = self.status(extra);
        let row = report["units"]
            .as_array()
            .unwrap()
            .iter()
            .find(|u| u["unit"] == unit)
            .unwrap_or_else(|| panic!("{unit} missing from {report}"))
            .clone();
        let reasons: Vec<String> = row["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_str().unwrap().to_string())
            .collect();
        (
            row["state"].as_str().unwrap().to_string(),
            reasons.join(";"),
        )
    }
}

fn fresh_nonce() -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    format!(
        "n{}",
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

fn now_utc_iso() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn beat(unit: &str, hostname: &str, macs: &[&str], checks: &[(&str, bool)]) -> serde_json::Value {
    serde_json::json!({
        "v": 1,
        "unit": unit,
        "hostname": hostname,
        "macs": macs,
        "sent_at": now_utc_iso(),
        "nonce": fresh_nonce(),
        "checks": checks
            .iter()
            .map(|(name, ok)| serde_json::json!({"name": name, "ok": ok, "detail": format!("{name} detail")}))
            .collect::<Vec<_>>(),
    })
}

fn write_check(dir: &Path, name: &str, body: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Scenario: 登记时单元号、主机名、网卡地址、主机密钥各自唯一
#[test]
fn unit_register_enforces_unique_identity() {
    let hub = Hub::new();
    let out = hub.run(&[
        "register",
        "m07",
        "--hostname",
        "M07.local",
        "--mac",
        "AA-BB-CC-DD-EE-07",
        "--hostkey",
        "SHA256:key07",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    // Normalised on the way in: first label, lower case, colon-separated.
    let registry = std::fs::read_to_string(hub.units_dir().join("registry.tsv")).unwrap();
    assert!(
        registry.contains("m07\tm07\taa:bb:cc:dd:ee:07\tSHA256:key07\t\tyes\t"),
        "{registry}"
    );

    let clashes: [(&[&str], &str); 3] = [
        (
            &["--hostname", "m07.lan", "--mac", "aa:bb:cc:dd:ee:08"],
            "hostname",
        ),
        (&["--hostname", "m08", "--mac", "aa:bb:cc:dd:ee:07"], "mac"),
        (
            &[
                "--hostname",
                "m08",
                "--mac",
                "aa:bb:cc:dd:ee:08",
                "--hostkey",
                "SHA256:key07",
            ],
            "hostkey",
        ),
    ];
    for (args, field) in clashes {
        let mut full = vec!["register", "m08"];
        full.extend_from_slice(args);
        let out = hub.run(&full);
        assert_eq!(out.status.code(), Some(2), "{field}: {}", stderr(&out));
        assert!(stderr(&out).contains("m07"), "{field}: {}", stderr(&out));
    }
    assert_eq!(
        std::fs::read_to_string(hub.units_dir().join("registry.tsv")).unwrap(),
        registry,
        "a rejected registration changes nothing"
    );

    for (unit, mac) in [("M07", "aa:bb:cc:dd:ee:09"), ("m09", "not-a-mac")] {
        let out = hub.run(&["register", unit, "--hostname", "h9", "--mac", mac]);
        assert_eq!(out.status.code(), Some(2), "{unit} {mac}: {}", stderr(&out));
    }

    // Re-registering updates the row and keeps a manual offline mark.
    assert!(hub.run(&["set-state", "m07", "offline"]).status.success());
    hub.register("m07", "m07", "aa:bb:cc:dd:ee:77");
    let registry = std::fs::read_to_string(hub.units_dir().join("registry.tsv")).unwrap();
    assert!(
        registry.contains("m07\tm07\taa:bb:cc:dd:ee:77\t\t\tno\t"),
        "{registry}"
    );
}

/// Scenario: 四种状态的判定与派卡前检查
#[test]
fn unit_status_classifies_healthy_degraded_stale_offline() {
    let hub = Hub::new();
    for n in 1..=4 {
        hub.register(
            &format!("m0{n}"),
            &format!("m0{n}"),
            &format!("aa:bb:cc:dd:ee:0{n}"),
        );
    }
    let ok = [("serve", true), ("disk", true), ("full", true)];
    let out = hub.receive(&beat(
        "m01",
        "m01",
        &["aa:bb:cc:dd:ee:01", "02:00:00:00:00:01"],
        &ok,
    ));
    assert!(out.status.success(), "{}", stderr(&out));
    let failing = [("serve", false), ("disk", true), ("full", true)];
    assert!(
        hub.receive(&beat("m02", "m02", &["aa:bb:cc:dd:ee:02"], &failing))
            .status
            .success()
    );
    // m03 never reports. m04 reports fine but is marked offline by hand.
    assert!(
        hub.receive(&beat("m04", "m04", &["aa:bb:cc:dd:ee:04"], &ok))
            .status
            .success()
    );
    assert!(hub.run(&["set-state", "m04", "offline"]).status.success());

    assert_eq!(hub.state_of("m01", &[]).0, "healthy");
    let (state, why) = hub.state_of("m02", &[]);
    assert_eq!(state, "degraded");
    assert!(why.contains("serve"), "{why}");
    assert_eq!(hub.state_of("m03", &[]).0, "stale");
    assert_eq!(hub.state_of("m04", &[]).0, "offline");

    let report = hub.status(&[]);
    let dispatchable: Vec<&str> = report["units"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|u| u["dispatchable"] == true)
        .map(|u| u["unit"].as_str().unwrap())
        .collect();
    assert_eq!(dispatchable, vec!["m01"], "only a healthy unit takes cards");

    // The dispatch gate: exit 0 only for a healthy unit.
    assert_eq!(hub.run(&["check", "m01"]).status.code(), Some(0));
    for unit in ["m02", "m03", "m04"] {
        let out = hub.run(&["check", unit]);
        assert_eq!(out.status.code(), Some(1), "{unit}: {}", stderr(&out));
        assert!(stderr(&out).contains(unit));
    }
    assert_eq!(hub.run(&["check", "m99"]).status.code(), Some(2));

    // Back online: the stored heartbeat counts again.
    assert!(hub.run(&["set-state", "m04", "online"]).status.success());
    assert_eq!(hub.state_of("m04", &[]).0, "healthy");
}

/// Scenario: 主机名或网卡地址与登记不符时降级
#[test]
fn unit_status_flags_identity_mismatch() {
    let hub = Hub::new();
    hub.register("m01", "m01", "aa:bb:cc:dd:ee:01");
    hub.register("m02", "m02", "aa:bb:cc:dd:ee:02");
    let ok = [("agent", true), ("disk", true), ("full", true)];
    // Right MAC, wrong host name (domain suffix and case are ignored).
    assert!(
        hub.receive(&beat(
            "m01",
            "Other-Host.local",
            &["aa:bb:cc:dd:ee:01"],
            &ok
        ))
        .status
        .success()
    );
    // Right host name, but the registered MAC is not among the reported ones.
    assert!(
        hub.receive(&beat("m02", "M02.lan", &["02:00:00:00:00:99"], &ok))
            .status
            .success()
    );

    let (state, why) = hub.state_of("m01", &[]);
    assert_eq!(state, "degraded");
    assert!(why.contains("主机名不符"), "{why}");
    let (state, why) = hub.state_of("m02", &[]);
    assert_eq!(state, "degraded");
    assert!(why.contains("网卡地址不符"), "{why}");
    assert!(!why.contains("主机名不符"), "{why}");
}

/// Scenario: 未登记或与强制命令不符的心跳被拒收
#[test]
fn unit_receive_rejects_unregistered_and_mismatched_unit() {
    let hub = Hub::new();
    hub.register("m01", "m01", "aa:bb:cc:dd:ee:01");
    let ok = [("disk", true)];

    let out = hub.receive(&beat("m02", "m02", &["aa:bb:cc:dd:ee:02"], &ok));
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    assert!(!hub.heartbeat_file("m02").exists());

    // The connection is pinned to m02 (authorized_keys forced command), so a
    // heartbeat claiming to be m01 is refused even though m01 is registered.
    let claim = beat("m01", "m01", &["aa:bb:cc:dd:ee:01"], &ok);
    let out = hub.run_stdin(&["receive", "--unit", "m02"], claim.to_string().as_bytes());
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    assert!(!hub.heartbeat_file("m01").exists());

    let out = hub.run_stdin(&["receive", "--unit", "m01"], claim.to_string().as_bytes());
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(hub.heartbeat_file("m01").exists());
}

/// Scenario: 畸形心跳不落盘
#[test]
fn unit_receive_rejects_malformed_input() {
    let hub = Hub::new();
    hub.register("m01", "m01", "aa:bb:cc:dd:ee:01");
    let oversized = format!(
        "{{\"unit\":\"m01\",\"pad\":\"{}\"}}",
        "x".repeat(300 * 1024)
    );
    let cases: [&[u8]; 5] = [
        b"not json",
        b"[1,2,3]",
        b"{\"hostname\":\"m01\"}",
        b"{\"unit\":\"../../etc/passwd\"}",
        oversized.as_bytes(),
    ];
    for (i, input) in cases.iter().enumerate() {
        let out = hub.run_stdin(&["receive"], input);
        assert_eq!(out.status.code(), Some(2), "case {i}: {}", stderr(&out));
    }
    assert!(!hub.units_dir().join("heartbeat").exists());

    // Unexpected field types are tolerated and sanitised, not trusted.
    let odd = serde_json::json!({
        "unit": "m01", "hostname": 42, "macs": "aa:bb:cc:dd:ee:01",
        "sent_at": now_utc_iso(), "nonce": fresh_nonce(),
        "checks": [{"name": "disk", "ok": "yes"}, "junk", {"ok": true}],
    });
    assert!(hub.receive(&odd).status.success());
    let (state, why) = hub.state_of("m01", &[]);
    assert_eq!(state, "degraded");
    assert!(
        why.contains("巡检未过 disk"),
        "a non-boolean ok is a failure: {why}"
    );
}

/// Scenario: 是否失联按 hub 收到心跳的时间算
#[test]
fn unit_stale_is_judged_by_hub_receive_time() {
    let hub = Hub::new();
    hub.register("m01", "m01", "aa:bb:cc:dd:ee:01");
    // sent_at slightly ahead within the 120s skew window is accepted;
    // staleness is still judged strictly by hub received_at.
    let mut b = beat(
        "m01",
        "m01",
        &["aa:bb:cc:dd:ee:01"],
        &[("agent", true), ("disk", true), ("full", true)],
    );
    b["sent_at"] = serde_json::json!(
        (chrono::Utc::now() + chrono::Duration::seconds(60))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    );
    assert!(hub.receive(&b).status.success());
    assert_eq!(hub.state_of("m01", &[]).0, "healthy");

    // Age the stored heartbeat by rewriting the hub-side receive time.
    let path = hub.heartbeat_file("m01");
    let mut stored: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let received = stored["received_at"].as_f64().unwrap();
    stored["received_at"] = serde_json::json!(received - 1000.0);
    std::fs::write(&path, stored.to_string()).unwrap();

    let (state, why) = hub.state_of("m01", &[]);
    assert_eq!(state, "stale", "{why}");
    assert_eq!(hub.state_of("m01", &["--stale-after", "2000"]).0, "healthy");
    assert_eq!(hub.run(&["check", "m01"]).status.code(), Some(1));
    assert_eq!(
        hub.run(&["check", "m01", "--stale-after", "2000"])
            .status
            .code(),
        Some(0)
    );
}

/// Scenario: 心跳带上内置巡检与扩展检查的结果
#[test]
fn unit_heartbeat_reports_builtin_and_plugin_checks() {
    let hub = Hub::new();
    write_check(&hub.checks_dir(), "10-lanes", "echo '2 lanes running'");
    write_check(
        &hub.checks_dir(),
        "20-device",
        "echo 'd03 not responding'; exit 1",
    );
    std::fs::write(hub.checks_dir().join("README"), "not executable").unwrap();

    let out = hub.run(&[
        "heartbeat",
        "--unit",
        "m01",
        "--require",
        "disk",
        "--disk-min-free",
        "0",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let b: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(b["unit"], "m01");
    assert!(!b["hostname"].as_str().unwrap().contains('.'));
    let names: Vec<(&str, bool)> = b["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["name"].as_str().unwrap(), c["ok"].as_bool().unwrap()))
        .collect();
    assert_eq!(
        names,
        vec![
            ("disk", true),
            ("plugin:10-lanes", true),
            ("plugin:20-device", false),
        ]
    );

    // Register this very machine from what it reported, then feed the
    // heartbeat to the hub side: the failing plugin makes the unit degraded.
    let Some(mac) = b["macs"]
        .as_array()
        .and_then(|m| m.first())
        .and_then(|m| m.as_str())
    else {
        eprintln!("SKIP (explicit): host reports no MAC address; stopping after the shape checks");
        return;
    };
    hub.register("m01", b["hostname"].as_str().unwrap(), mac);
    let out = hub.run_stdin(&["receive", "--unit", "m01"], stdout(&out).as_bytes());
    assert!(out.status.success(), "{}", stderr(&out));
    let (state, why) = hub.state_of("m01", &[]);
    assert_eq!(state, "degraded");
    assert!(
        why.contains("20-device") && why.contains("d03 not responding"),
        "{why}"
    );
    assert!(!why.contains("不符"), "identity matches: {why}");

    let out = hub.run(&["heartbeat", "--unit", "m01", "--require", "bogus"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
}

/// Scenario: 心跳报告内环后端的启动权限
#[test]
fn unit_heartbeat_reports_launch_permission() {
    let hub = Hub::new();
    let ps = hub.dir.path().join("ps.txt");
    let heartbeat = |listing: &str| -> (String, serde_json::Value) {
        std::fs::write(&ps, listing).unwrap();
        let out = hub.run(&[
            "heartbeat",
            "--unit",
            "m01",
            "--require",
            "",
            "--ps-output",
            ps.to_str().unwrap(),
        ]);
        assert!(out.status.success(), "{}", stderr(&out));
        let raw = stdout(&out);
        let v = serde_json::from_str(&raw).unwrap();
        (raw, v)
    };

    // The TUI wraps the backend and carries the same words in one argument;
    // only real `octos serve` processes count.
    let tui = "  4100 octoscode --stdio-command octos serve --stdio --solo --danger-full-access\n";
    let full = format!(
        "{tui}  4101 /opt/homebrew/bin/octos serve --stdio --solo --danger-full-access --api-key SECRET-TOKEN\n  4102 octos-jev serve --stdio --solo --danger-full-access\n  4103 /usr/bin/python3 other.py serve\n"
    );
    let (raw, hb) = heartbeat(&full);
    assert_eq!(hb["permission"], "full");
    assert_eq!(
        hb["backends"],
        serde_json::json!([
            {"pid": 4101, "full_access": true, "solo": true},
            {"pid": 4102, "full_access": true, "solo": true},
        ])
    );
    assert!(
        !raw.contains("SECRET-TOKEN"),
        "only two flags leave the unit: {raw}"
    );
    assert!(!raw.contains("api-key"), "{raw}");

    let (_, hb) = heartbeat("  4101 octos serve --stdio --solo\n");
    assert_eq!(hb["permission"], "sandboxed");
    let (_, hb) = heartbeat(
        "  4101 octos serve --stdio --solo\n  4102 octos serve --stdio --solo --danger-full-access\n",
    );
    assert_eq!(hb["permission"], "mixed");
    let (_, hb) = heartbeat(tui);
    assert_eq!(hb["permission"], "none");
    assert_eq!(hb["backends"], serde_json::json!([]));

    // A serve without `--solo` is somebody's own service, not an inner
    // loop's backend: it is listed, and it does not decide the permission.
    let (_, hb) = heartbeat(
        "  4101 octos serve --stdio --solo --danger-full-access\n  4200 /usr/local/bin/octos serve --port 8080\n",
    );
    assert_eq!(hb["permission"], "full");
    assert_eq!(
        hb["backends"],
        serde_json::json!([
            {"pid": 4101, "full_access": true, "solo": true},
            {"pid": 4200, "full_access": false, "solo": false},
        ])
    );
    let (_, hb) = heartbeat("  4200 /usr/local/bin/octos serve --port 8080\n");
    assert_eq!(hb["permission"], "none");

    // Through the hub: the status shows what the unit reported, and the
    // permission does not change the health state.
    hub.register("m01", "m01", "aa:bb:cc:dd:ee:01");
    let mut reported = beat("m01", "m01", &["aa:bb:cc:dd:ee:01"], &[("disk", true)]);
    reported["permission"] = serde_json::json!("full");
    reported["checks"] = serde_json::json!([
        {"name": "serve", "ok": true, "detail": "ok"},
        {"name": "disk", "ok": true, "detail": "ok"},
        {"name": "full", "ok": true, "detail": "ok"},
    ]);
    reported["nonce"] = serde_json::json!(fresh_nonce());
    reported["backends"] = serde_json::json!([
        {"pid": 4101, "full_access": true, "solo": true, "argv": ["--api-key", "SECRET-TOKEN"]},
        {"pid": "x", "full_access": true},
        "junk",
    ]);
    assert!(hub.receive(&reported).status.success());
    let report = hub.status(&[]);
    let row = &report["units"][0];
    assert_eq!(row["state"], "healthy");
    assert_eq!(row["permission"], "full");
    assert_eq!(
        row["backends"],
        serde_json::json!([{"pid": 4101, "full_access": true, "solo": true}]),
        "unknown fields and malformed entries are dropped"
    );
    assert!(!report.to_string().contains("SECRET-TOKEN"));
    let text = stdout(&hub.run(&["status"]));
    assert!(text.contains("权限 完全访问"), "{text}");

    // A value outside the known set, or a heartbeat from an older tool
    // without the field, is shown as unknown rather than trusted or failed.
    for odd in [serde_json::json!("root"), serde_json::Value::Null] {
        let mut b = beat(
            "m01",
            "m01",
            &["aa:bb:cc:dd:ee:01"],
            &[("agent", true), ("disk", true), ("full", true)],
        );
        if !odd.is_null() {
            b["permission"] = odd;
        }
        assert!(hub.receive(&b).status.success());
        let row = hub.status(&[])["units"][0].clone();
        assert_eq!(row["permission"], "unknown");
        assert_eq!(row["state"], "healthy");
    }
}

/// Scenario: 心跳经 herdr 认出任何一种内环
#[test]
fn unit_heartbeat_recognises_any_kind_of_inner_loop() {
    let hub = Hub::new();
    let ps = hub.dir.path().join("ps.txt");
    std::fs::write(&ps, "").unwrap();
    let heartbeat = |require: &str| -> serde_json::Value {
        let out = hub.run(&[
            "heartbeat",
            "--unit",
            "m01",
            "--require",
            require,
            "--disk-min-free",
            "0",
            "--ps-output",
            ps.to_str().unwrap(),
        ]);
        assert!(out.status.success(), "{}", stderr(&out));
        serde_json::from_str(&stdout(&out)).unwrap()
    };
    let check = |b: &serde_json::Value, name: &str| -> (bool, String) {
        let c = b["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap_or_else(|| panic!("no {name} check: {b}"));
        (
            c["ok"].as_bool().unwrap(),
            c["detail"].as_str().unwrap().to_string(),
        )
    };

    // No agent: the default `agent` check fails; no octos backend either.
    let b = heartbeat("agent,disk");
    assert!(!check(&b, "agent").0, "{b}");
    assert_eq!(b["permission"], "none");

    // Claude Code and Codex inner loops pass the check; their launch
    // permission is read from the argv of the pane's process. Without a
    // full-access flag it is unknown: their config files may decide.
    hub.set_agents(
        &[
            ("cc", "claude", "idle", "w1:p1"),
            ("cx", "codex", "working", "w2:p1"),
        ],
        &[
            ("w1:p1", &["claude"]),
            ("w2:p1", &["/opt/homebrew/bin/codex", "--model", "x"]),
        ],
    );
    let b = heartbeat("agent,disk");
    let (ok, detail) = check(&b, "agent");
    assert!(ok, "{detail}");
    assert!(
        detail.contains("claude(idle)") && detail.contains("codex(working)"),
        "{detail}"
    );
    assert_eq!(
        b["agents"],
        serde_json::json!([
            {"kind": "claude", "status": "idle", "pane": "w1:p1"},
            {"kind": "codex", "status": "working", "pane": "w2:p1"},
        ])
    );
    assert_eq!(b["permission"], "unknown");
    // The `serve` check is still available (it reads the real process table,
    // so only its presence is checked here).
    let _ = check(&heartbeat("serve"), "serve");

    // Full-access launch flags of each kind.
    for (kind, argv, full) in [
        (
            "claude",
            vec!["claude", "--dangerously-skip-permissions"],
            true,
        ),
        (
            "claude",
            vec!["claude", "--permission-mode", "bypassPermissions"],
            true,
        ),
        ("claude", vec!["claude", "--permission-mode=default"], false),
        (
            "codex",
            vec!["codex", "--dangerously-bypass-approvals-and-sandbox"],
            true,
        ),
        ("codex", vec!["codex", "--yolo"], true),
        ("codex", vec!["codex", "-s", "danger-full-access"], true),
        ("codex", vec!["codex", "--sandbox=workspace-write"], false),
        ("kimi", vec!["kimi", "-y"], true),
        ("kimi", vec!["kimi-code", "--auto"], true),
    ] {
        hub.set_agents(&[("a", kind, "idle", "w9:p1")], &[("w9:p1", &argv)]);
        let b = heartbeat("agent");
        let want = if full { "full" } else { "sandboxed" };
        assert_eq!(b["permission"], want, "{kind} {argv:?}: {b}");
        assert_eq!(b["agent_permissions"][0]["full_access"], full);
    }
    // Kimi Code as it really shows on Linux: renamed, its flags gone. It is
    // an inner loop whose launch cannot be read, not a missing one.
    hub.set_agents(
        &[("a", "kimi", "idle", "w9:p1")],
        &[("w9:p1", &["kimi-code"])],
    );
    let b = heartbeat("agent");
    assert_eq!(b["permission"], "unknown", "{b}");
    assert!(b["agent_permissions"][0]["full_access"].is_null(), "{b}");
    // Mixed with an octos backend that has full access.
    std::fs::write(
        &ps,
        "  4101 octos serve --stdio --solo --danger-full-access\n",
    )
    .unwrap();
    hub.set_agents(
        &[("a", "codex", "idle", "w9:p1")],
        &[("w9:p1", &["codex", "-s", "read-only"])],
    );
    assert_eq!(heartbeat("agent")["permission"], "mixed");

    // herdr cannot be asked: the check fails and says why; the permission
    // is unknown rather than "none".
    std::fs::write(&ps, "").unwrap();
    let out = hub
        .cmd()
        .env("OLP_HERDR", "/nonexistent/herdr")
        .args([
            "heartbeat",
            "--unit",
            "m01",
            "--require",
            "agent",
            "--ps-output",
            ps.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let b: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(b["checks"][0]["ok"], false);
    assert!(
        b["checks"][0]["detail"].as_str().unwrap().contains("herdr"),
        "{b}"
    );
    assert_eq!(b["permission"], "unknown");

    // The hub shows the kinds and treats a Claude Code unit like any other.
    let Some(mac) = b["macs"]
        .as_array()
        .and_then(|m| m.first())
        .and_then(|m| m.as_str())
    else {
        eprintln!("SKIP (explicit): host reports no MAC address; stopping before the hub checks");
        return;
    };
    hub.set_agents(
        &[("cc", "claude", "idle", "w1:p1")],
        &[("w1:p1", &["claude"])],
    );
    let raw = {
        let out = hub.run(&[
            "heartbeat",
            "--unit",
            "m01",
            "--nonce",
            "hb-1",
            "--disk-min-free",
            "0",
            "--ps-output",
            ps.to_str().unwrap(),
        ]);
        assert!(out.status.success(), "{}", stderr(&out));
        stdout(&out)
    };
    let b: serde_json::Value = serde_json::from_str(&raw).unwrap();
    hub.register("m01", b["hostname"].as_str().unwrap(), mac);
    assert!(
        hub.run_stdin(&["receive", "--unit", "m01"], raw.as_bytes())
            .status
            .success()
    );
    // olp/v3: the default checks include `full`. A Claude Code inner loop
    // started without a full-access flag keeps the unit out of dispatch.
    let (state, why) = hub.state_of("m01", &[]);
    assert_eq!(state, "degraded", "{why}");
    assert!(why.contains("full") && why.contains("免沙箱"), "{why}");
    // Started with --dangerously-skip-permissions it is healthy.
    hub.set_agents(
        &[("cc", "claude", "idle", "w1:p1")],
        &[("w1:p1", &["claude", "--dangerously-skip-permissions"])],
    );
    let raw_full = {
        let out = hub.run(&[
            "heartbeat",
            "--unit",
            "m01",
            "--nonce",
            "hb-2",
            "--disk-min-free",
            "0",
            "--ps-output",
            ps.to_str().unwrap(),
        ]);
        assert!(out.status.success(), "{}", stderr(&out));
        stdout(&out)
    };
    assert!(
        hub.run_stdin(&["receive", "--unit", "m01"], raw_full.as_bytes())
            .status
            .success()
    );
    let (state, why) = hub.state_of("m01", &[]);
    assert_eq!(
        state, "healthy",
        "default checks are agent,disk,full: {why}"
    );
    let out = hub.run(&["status"]);
    assert!(stdout(&out).contains("内环 claude"), "{}", stdout(&out));

    // The hub keeps only well-formed kind/status/pane tokens.
    let mut forged = b.clone();
    forged["sent_at"] = serde_json::json!(now_utc_iso());
    forged["nonce"] = serde_json::json!("hb-3");
    forged["agents"] = serde_json::json!([
        {"kind": "codex", "status": "idle", "pane": "w2:p1", "argv": ["--api-key", "SECRET"]},
        {"kind": "claude; rm -rf /", "status": "idle", "pane": "w3:p1"},
        "junk",
    ]);
    assert!(hub.receive(&forged).status.success());
    let row = &hub.status(&[])["units"][0];
    assert_eq!(
        row["agents"],
        serde_json::json!([{"kind": "codex", "status": "idle", "pane": "w2:p1"}])
    );
    let stored = std::fs::read_to_string(hub.heartbeat_file("m01")).unwrap();
    assert!(
        !stored.contains("SECRET") && !stored.contains("rm -rf"),
        "{stored}"
    );
}

/// Scenario: 心跳报告复验方装没装、登没登录,只是告知,不影响健康判定(复盘第 16 条)
#[test]
fn unit_heartbeat_reports_reviewer_logins_without_judging_health() {
    let hub = Hub::new();
    hub.register("m01", "mini-01", "aa:bb:cc:dd:ee:01");
    let bin = hub.dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let tool = |name: &str, body: &str| {
        let path = bin.join(name);
        std::fs::write(&path, body).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    };
    // Claude installed but not logged in; it prints the account too.
    let claude = tool(
        "claude",
        "#!/bin/sh\necho '{\"loggedIn\": false, \"authMethod\": \"none\", \"email\": \"someone@example.com\"}'\nexit 1\n",
    );
    let codex = tool("codex", "#!/bin/sh\necho 'Logged in using ChatGPT'\n");
    let beat_with = |claude: &Path, codex: &Path| {
        let out = hub
            .cmd()
            // The check itself is not under test: a zero threshold passes on
            // any host, however full its disk (it failed at 9.9% free).
            .args([
                "heartbeat",
                "--unit",
                "m01",
                "--require",
                "disk",
                "--disk-min-free",
                "0",
            ])
            .env("OLP_CLAUDE", claude)
            .env("OLP_CODEX", codex)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        stdout(&out)
    };
    let raw = beat_with(&claude, &codex);
    assert!(
        !raw.contains("someone@example.com"),
        "the account never leaves the unit: {raw}"
    );
    let hb: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        hb["reviewers"],
        serde_json::json!([
            {"kind": "claude", "installed": true, "logged_in": false},
            {"kind": "codex", "installed": true, "logged_in": true},
        ])
    );

    // The hub keeps it and shows it; health is judged as before.
    let mut stamped = hb.clone();
    stamped["hostname"] = serde_json::json!("mini-01");
    stamped["macs"] = serde_json::json!(["aa:bb:cc:dd:ee:01"]);
    stamped["checks"] = serde_json::json!([
        {"name": "agent", "ok": true, "detail": "ok"},
        {"name": "disk", "ok": true, "detail": "ok"},
        {"name": "full", "ok": true, "detail": "ok"},
    ]);
    assert!(hub.receive(&stamped).status.success());
    let status: serde_json::Value =
        serde_json::from_str(&stdout(&hub.run(&["status", "--json"]))).unwrap();
    let unit = &status["units"][0];
    assert_eq!(unit["reviewers"], hb["reviewers"]);
    assert_eq!(unit["state"], "healthy", "{status}");
    let text = stdout(&hub.run(&["status"]));
    assert!(text.contains("复验方 claude 未登录,codex 已登录"), "{text}");

    // Not installed (or not where the job can find it).
    let missing = hub.dir.path().join("nowhere");
    let hb: serde_json::Value = serde_json::from_str(&beat_with(&missing, &missing)).unwrap();
    assert_eq!(hb["reviewers"][0]["installed"], false, "{hb}");
}

/// Scenario: 下级集群的 hub 以集群的身份上报,没有可派的本地单元或主持不在时上级不派卡
#[test]
fn a_lower_cluster_reports_itself_and_is_judged_as_a_whole() {
    let (up, low) = (Hub::new(), Hub::new());
    up.register("city-b", "hostb", "aa:bb:cc:dd:ee:0b");
    // The lower hub's own log: one card of its own, one under upper card 7.
    let log = low.dir.path().join("log");
    let log = log.to_str().unwrap();
    for words in [
        vec!["card", "dispatch", "b1"],
        vec!["relay", "open", "7", "b1"],
    ] {
        let mut cmd = Command::new(tool());
        cmd.arg("olp").args(&words).args([
            "--log",
            log,
            "--title",
            words[1],
            "--skip-health",
            "--allow-busy",
        ]);
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all("正文\n".as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
    }
    let said = |extra: &[&str]| -> serde_json::Value {
        let mut args = vec![
            "heartbeat",
            "--unit",
            "city-b",
            "--require",
            "disk",
            "--cluster",
            log,
        ];
        args.extend_from_slice(extra);
        let out = low.run(&args);
        assert!(out.status.success(), "{}", stderr(&out));
        serde_json::from_str(&stdout(&out)).unwrap()
    };
    // What the upper hub makes of city-b when it says this about itself
    // (real `--cluster` heartbeats run with `--require disk` and no local inner loop).
    let judged = |cluster: serde_json::Value| -> (String, String) {
        let mut beat = beat("city-b", "hostb", &["aa:bb:cc:dd:ee:0b"], &[("disk", true)]);
        beat["cluster"] = cluster;
        let out = up.receive(&beat);
        assert!(out.status.success(), "{}", stderr(&out));
        up.state_of("city-b", &[])
    };

    // No unit of its own yet: nobody to give a card to.
    let cluster = said(&[])["cluster"].clone();
    assert_eq!(
        cluster,
        serde_json::json!({"units": 0, "dispatchable": 0, "upper_cards": 1, "local_cards": 2})
    );
    let (state, why) = judged(cluster);
    assert_eq!(state, "degraded");
    assert!(why.contains("下级集群没有可派的本地单元(共 0 台)"), "{why}");
    let refused = up.run(&["check", "city-b"]);
    assert_eq!(refused.status.code(), Some(1));

    // One healthy unit below: the cluster can take cards.
    low.register("b1", "b1h", "aa:bb:cc:dd:ee:b1");
    assert!(
        low.receive(&beat(
            "b1",
            "b1h",
            &["aa:bb:cc:dd:ee:b1"],
            &[("agent", true), ("disk", true), ("full", true)]
        ))
        .status
        .success()
    );
    let cluster = said(&[])["cluster"].clone();
    assert_eq!(cluster["units"], 1);
    assert_eq!(cluster["dispatchable"], 1);
    assert_eq!(judged(cluster.clone()).0, "healthy");
    assert!(up.run(&["check", "city-b"]).status.success());
    let text = stdout(&up.run(&["status"]));
    assert!(
        text.contains("集群 1/1 台可派,在手上级 1 张、本地 2 张"),
        "{text}"
    );
    assert_eq!(up.status(&[])["units"][0]["cluster"]["upper_cards"], 1);
    // A card for a whole cluster does not say who implements or reviews.
    let dispatch = |extra: &[&str]| {
        let upper_log = up.dir.path().join("log");
        let mut cmd = Command::new(tool());
        cmd.args([
            "olp",
            "card",
            "dispatch",
            "city-b",
            "--title",
            "给下级集群",
            "--log",
        ])
        .arg(&upper_log)
        .args(extra)
        .env("OLP_UNITS_DIR", up.units_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all("正文\n".as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };
    let roles = dispatch(&[
        "--impl",
        "octoscode",
        "--review",
        "codex",
        "--allow-reviewers",
    ]);
    assert_eq!(roles.status.code(), Some(1), "{}", stderr(&roles));
    assert!(
        stderr(&roles).contains("是一个下级集群"),
        "{}",
        stderr(&roles)
    );
    assert!(dispatch(&[]).status.success());

    // With a project named, the heartbeat says whether the outer-duty lock
    // is held; nobody holds this one.
    let project = low.dir.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let with_duty = said(&["--duty-project", project.to_str().unwrap()])["cluster"].clone();
    assert_eq!(with_duty["host"], false, "{with_duty}");
    let (state, why) = judged(with_duty);
    assert_eq!(state, "degraded");
    assert!(why.contains("下级集群的主持不在"), "{why}");
    let mut hosted = cluster.clone();
    hosted["host"] = serde_json::json!(true);
    assert_eq!(judged(hosted).0, "healthy");
    assert!(stdout(&up.run(&["status"])).contains(",主持在"));

    // Only small numbers and the one flag are kept.
    judged(serde_json::json!({
        "units": 9_999_999u64, "dispatchable": "many", "host": "yes", "note": "<script>"
    }));
    let stored: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(up.heartbeat_file("city-b")).unwrap())
            .unwrap();
    assert_eq!(
        stored["cluster"],
        serde_json::json!({"units": 100_000, "dispatchable": 0, "upper_cards": 0, "local_cards": 0})
    );

    let bare = low.run(&["heartbeat", "--unit", "city-b", "--duty-project", "x"]);
    assert_eq!(bare.status.code(), Some(2), "{}", stderr(&bare));
}

/// Scenario: Pi 执行器按启动记录 fail-closed 判定完全访问权限
#[test]
fn unit_heartbeat_validates_pi_launch_record_fail_closed() {
    let hub = Hub::new();
    let ps = hub.dir.path().join("ps.txt");
    std::fs::write(&ps, "").unwrap();
    let launch_dir = hub.dir.path().join("pi-launch");
    std::fs::create_dir_all(&launch_dir).unwrap();

    let set_pi_pane = |procs: serde_json::Value| {
        std::fs::write(
            hub.herdr_dir().join("agents.json"),
            serde_json::json!({
                "result": {
                    "agents": [{"name": "pi-1", "agent": "pi", "agent_status": "idle", "pane_id": "w1:p1"}]
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            hub.herdr_dir().join("proc-w1_p1.json"),
            serde_json::json!({"result": {"process_info": {"foreground_processes": procs}}})
                .to_string(),
        )
        .unwrap();
    };

    let write_record = |pid: u64, doc: serde_json::Value| -> (PathBuf, f64) {
        let path = launch_dir.join(format!("{pid}.json"));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, doc.to_string()).unwrap();
        let mtime = std::fs::metadata(&path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        (path, mtime)
    };

    let run_beat = |extra_env: &[(&str, &str)]| -> serde_json::Value {
        let mut cmd = hub.cmd();
        cmd.args([
            "heartbeat",
            "--unit",
            "m01",
            "--require",
            "agent,full",
            "--disk-min-free",
            "0",
            "--ps-output",
            ps.to_str().unwrap(),
        ])
        .env("OLP_PI_LAUNCH_DIR", &launch_dir)
        .env_remove("PI_OK_EXT")
        .env_remove("PI_OK_PKG");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        serde_json::from_str(&stdout(&out)).unwrap()
    };

    // 1. Valid Pi launch record with standard flags (including real pi-launch-sample shape) -> full.
    let work_dir = hub.dir.path().join("pi-work");
    std::fs::create_dir_all(&work_dir).unwrap();
    let work_str = work_dir.to_str().unwrap();
    let (_, mtime) = write_record(
        4242,
        serde_json::json!({
            "pid": 4242,
            "cwd": work_str,
            "argv": [
                "pi",
                "--provider", "octos-deepseek",
                "--model", "deepseek-flash",
                "--thinking", "high",
                "--session-id", "node0-task532-r1",
                "--session-dir", work_str,
                "--offline",
                "--no-approve",
                "--verbose",
                "--no-skills",
                "--skill", "/tmp/skills/octoloop"
            ],
            "exe": "~/.local/bin/pi",
            "pi_dir": "",
            "at": mtime_now()
        }),
    );
    set_pi_pane(serde_json::json!([
        {"name": "pi", "argv0": "pi", "pid": 4242, "cwd": work_str, "started_at": mtime}
    ]));
    let b = run_beat(&[]);
    assert_eq!(b["permission"], "full", "{b}");
    assert_eq!(
        b["agent_permissions"],
        serde_json::json!([{"kind": "pi", "pane": "w1:p1", "full_access": true}])
    );

    // 1b. Top-level non-empty `pi_dir` -> unknown.
    let (_, mt_pidir) = write_record(
        4241,
        serde_json::json!({"pid": 4241, "cwd": work_str, "argv": ["pi"], "pi_dir": "/tmp/custom"}),
    );
    set_pi_pane(serde_json::json!([
        {"name": "pi", "argv0": "pi", "pid": 4241, "cwd": work_str, "started_at": mt_pidir}
    ]));
    assert_eq!(run_beat(&[])["permission"], "unknown");

    // 2. Rewritten process title (Pi changes argv0/name) still matches single non-shell proc.
    set_pi_pane(serde_json::json!([
        {"name": "zsh", "argv0": "-zsh", "pid": 100},
        {"name": "pi-session-title", "argv0": "pi-session-title", "pid": 4242, "cwd": work_str, "started_at": mtime}
    ]));
    assert_eq!(run_beat(&[])["permission"], "full");

    // 3. Real `ps -o lstart=` fallback when `started_at` is absent: spawn a
    // fresh child process so slow CI runs (>60s test binary age) never flake.
    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let child = KillOnDrop(Command::new("sleep").arg("30").spawn().unwrap());
    let child_pid = child.0.id() as u64;
    let _ = write_record(
        child_pid,
        serde_json::json!({"pid": child_pid, "cwd": work_str, "argv": ["pi"]}),
    );
    set_pi_pane(serde_json::json!([
        {"name": "pi", "argv0": "pi", "pid": child_pid, "cwd": work_str}
    ]));
    assert_eq!(run_beat(&[])["permission"], "full");
    drop(child);

    // 4. PID mismatch inside record -> unknown.
    let (_, mtime) = write_record(
        4243,
        serde_json::json!({"pid": 9999, "cwd": work_str, "argv": ["pi"]}),
    );
    set_pi_pane(serde_json::json!([
        {"name": "pi", "argv0": "pi", "pid": 4243, "cwd": work_str, "started_at": mtime}
    ]));
    assert_eq!(run_beat(&[])["permission"], "unknown");

    // 5. mtime outside [proc_start - 2s, proc_start + 60s] -> unknown.
    let (_, mtime) = write_record(
        4244,
        serde_json::json!({"pid": 4244, "cwd": work_str, "argv": ["pi"]}),
    );
    set_pi_pane(serde_json::json!([
        {"name": "pi", "argv0": "pi", "pid": 4244, "cwd": work_str, "started_at": mtime + 5.0}
    ]));
    assert_eq!(run_beat(&[])["permission"], "unknown");
    set_pi_pane(serde_json::json!([
        {"name": "pi", "argv0": "pi", "pid": 4244, "cwd": work_str, "started_at": mtime - 65.0}
    ]));
    assert_eq!(run_beat(&[])["permission"], "unknown");

    // 6. Symlink launch record refused -> unknown.
    let real_target = hub.dir.path().join("real-4245.json");
    std::fs::write(
        &real_target,
        serde_json::json!({"pid": 4245, "cwd": work_str, "argv": ["pi"]}).to_string(),
    )
    .unwrap();
    let link_path = launch_dir.join("4245.json");
    std::os::unix::fs::symlink(&real_target, &link_path).unwrap();
    let link_mtime = std::fs::metadata(&real_target)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    set_pi_pane(serde_json::json!([
        {"name": "pi", "argv0": "pi", "pid": 4245, "cwd": work_str, "started_at": link_mtime}
    ]));
    assert_eq!(run_beat(&[])["permission"], "unknown");

    // 7. Non-empty env.PI_CODING_AGENT_DIR -> unknown.
    let (_, mtime) = write_record(
        4246,
        serde_json::json!({
            "pid": 4246,
            "cwd": work_str,
            "argv": ["pi"],
            "env": {"PI_CODING_AGENT_DIR": "/tmp/custom-agent-dir"}
        }),
    );
    set_pi_pane(serde_json::json!([
        {"name": "pi", "argv0": "pi", "pid": 4246, "cwd": work_str, "started_at": mtime}
    ]));
    assert_eq!(run_beat(&[])["permission"], "unknown");

    // 8. Explicit tool restriction flags (`--tools`, `--no-tools`) -> sandboxed; unknown flag -> unknown.
    let (_, mtime) = write_record(
        4247,
        serde_json::json!({"pid": 4247, "cwd": work_str, "argv": ["pi", "--tools", "read"]}),
    );
    set_pi_pane(serde_json::json!([
        {"name": "pi", "argv0": "pi", "pid": 4247, "cwd": work_str, "started_at": mtime}
    ]));
    assert_eq!(run_beat(&[])["permission"], "sandboxed");

    let (_, mtime) = write_record(
        4249,
        serde_json::json!({"pid": 4249, "cwd": work_str, "argv": ["pi", "--unknown-flag"]}),
    );
    set_pi_pane(serde_json::json!([
        {"name": "pi", "argv0": "pi", "pid": 4249, "cwd": work_str, "started_at": mtime}
    ]));
    assert_eq!(run_beat(&[])["permission"], "unknown");

    // 9. PI_OK_EXT & PI_OK_PKG allow & deny on argv and in global/project settings + session cwd.
    let (_, mtime) = write_record(
        4248,
        serde_json::json!({"pid": 4248, "cwd": work_str, "argv": ["pi", "-e", "ext-a", "--package", "pkg-b"]}),
    );
    set_pi_pane(serde_json::json!([
        {"name": "pi", "argv0": "pi", "pid": 4248, "cwd": work_str, "started_at": mtime}
    ]));
    // Unset allowlists -> denied (unknown).
    assert_eq!(run_beat(&[])["permission"], "unknown");
    // Matching allowlists (: and , delimiters) -> full.
    assert_eq!(
        run_beat(&[("PI_OK_EXT", "ext-z,ext-a"), ("PI_OK_PKG", "pkg-b:pkg-c")])["permission"],
        "full"
    );
    // Non-matching extension -> unknown.
    assert_eq!(
        run_beat(&[("PI_OK_EXT", "ext-other"), ("PI_OK_PKG", "pkg-b")])["permission"],
        "unknown"
    );
    // Non-matching package -> unknown.
    assert_eq!(
        run_beat(&[("PI_OK_EXT", "ext-a"), ("PI_OK_PKG", "pkg-other")])["permission"],
        "unknown"
    );

    // 10. Global ~/.pi/agent extensions/settings & session cwd tool gates.
    let agent_dir = hub.dir.path().join("pi-agent");
    std::fs::create_dir_all(agent_dir.join("extensions")).unwrap();
    std::fs::write(agent_dir.join("extensions/herdr-agent-state.ts"), "// ok").unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({"packages": ["npm:pi-cc-extensions@1.0.11"]}).to_string(),
    )
    .unwrap();
    let sess_proj = hub.dir.path().join("sess-proj");
    std::fs::create_dir_all(sess_proj.join(".pi")).unwrap();
    let sess_file = hub.dir.path().join("sess.jsonl");
    std::fs::write(
        &sess_file,
        format!(
            "{}\n",
            serde_json::json!({"cwd": sess_proj.to_str().unwrap()})
        ),
    )
    .unwrap();
    let (_, mt_s) = write_record(
        4250,
        serde_json::json!({
            "pid": 4250,
            "cwd": work_str,
            "argv": ["pi", "--session", sess_file.to_str().unwrap()]
        }),
    );
    set_pi_pane(serde_json::json!([
        {"name": "pi", "argv0": "pi", "pid": 4250, "cwd": work_str, "started_at": mt_s}
    ]));
    assert_eq!(run_beat(&[])["permission"], "full");
    // Adding defaultTools in the session project's .pi/settings.json gates the unit -> unknown.
    std::fs::write(
        sess_proj.join(".pi/settings.json"),
        serde_json::json!({"defaultTools": ["read"]}).to_string(),
    )
    .unwrap();
    assert_eq!(run_beat(&[])["permission"], "unknown");
}

fn mtime_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

/// Scenario: Codex 冲突参数一律 fail-closed,--strict-codex/OLP_STRICT_CODEX 仅认纯净 bypass 开关
#[test]
fn unit_heartbeat_enforces_codex_conflicts_and_strict_mode() {
    let hub = Hub::new();
    let ps = hub.dir.path().join("ps.txt");
    std::fs::write(&ps, "").unwrap();

    let beat = |argv: &[&str], extra_args: &[&str], extra_env: &[(&str, &str)]| -> String {
        hub.set_agents(&[("cx", "codex", "idle", "w2:p1")], &[("w2:p1", argv)]);
        let mut cmd = hub.cmd();
        cmd.args([
            "heartbeat",
            "--unit",
            "m01",
            "--require",
            "agent,full",
            "--disk-min-free",
            "0",
            "--ps-output",
            ps.to_str().unwrap(),
        ])
        .args(extra_args)
        .env_remove("OLP_STRICT_CODEX");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
        doc["permission"].as_str().unwrap().to_string()
    };

    // Pure bypass + production resume/cd/exec/-c grammar passes in strict mode.
    let pure_bypass = &[
        "codex",
        "--dangerously-bypass-approvals-and-sandbox",
        "--model",
        "gpt-5",
    ];
    assert_eq!(beat(pure_bypass, &[], &[]), "full");
    assert_eq!(beat(pure_bypass, &["--strict-codex"], &[]), "full");
    assert_eq!(beat(pure_bypass, &[], &[("OLP_STRICT_CODEX", "1")]), "full");

    // Modeled on herdr-pane-process-info-sample.json: `resume <uuid>` mid-argv!
    let prod_resume = &[
        "/opt/homebrew/bin/codex",
        "resume",
        "12345678-1234-5678-9abc-123456789abc",
        "--no-daemon",
        "--dangerously-bypass-approvals-and-sandbox",
        "--cd",
        "/tmp/workspace",
    ];
    assert_eq!(beat(prod_resume, &["--strict-codex"], &[]), "full");
    assert_eq!(
        beat(
            &[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "-c",
                "model_reasoning_effort=high",
                "-c",
                "mcp_servers.olp.url=http://127.0.0.1:9999",
                "exec",
                "--skip-git-repo-check",
                "--json",
                "-o",
                "/tmp/out.txt",
                "-",
            ],
            &["--strict-codex"],
            &[],
        ),
        "full"
    );

    // Explicit sandbox/approval restrictions in strict mode -> sandboxed;
    // non-allowlisted flags/config keys -> unknown; default mode rejects conflicts as unknown.
    for (argv, strict_expect) in [
        (
            &[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "-s",
                "danger-full-access",
            ][..],
            "unknown",
        ),
        (
            &[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "--sandbox=workspace-write",
            ][..],
            "sandboxed",
        ),
        (
            &[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "-a",
                "on-request",
            ][..],
            "sandboxed",
        ),
        (
            &[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "--ask-for-approval=never",
            ][..],
            "unknown",
        ),
        (
            &[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "-p",
                "work",
            ][..],
            "unknown",
        ),
        (
            &[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "--profile=fast",
            ][..],
            "unknown",
        ),
        (
            &[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "--full-auto",
            ][..],
            "sandboxed",
        ),
    ] {
        assert_eq!(beat(argv, &[], &[]), "unknown", "{argv:?}");
        assert_eq!(
            beat(argv, &["--strict-codex"], &[]),
            strict_expect,
            "strict {argv:?}"
        );
    }

    // Default keeps compatibility with --yolo and --sandbox danger-full-access;
    // strict mode rejects --yolo, non-allowlisted -c keys, and marks explicit -c restrictions sandboxed.
    assert_eq!(beat(&["codex", "--yolo"], &[], &[]), "full");
    assert_eq!(
        beat(&["codex", "--yolo", "-s", "read-only"], &[], &[]),
        "unknown"
    );
    assert_eq!(
        beat(&["codex", "--yolo"], &["--strict-codex"], &[]),
        "unknown"
    );
    assert_eq!(
        beat(&["codex", "--yolo"], &[], &[("OLP_STRICT_CODEX", "1")]),
        "unknown"
    );
    assert_eq!(
        beat(
            &[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "--yolo"
            ],
            &["--strict-codex"],
            &[],
        ),
        "unknown"
    );
    assert_eq!(
        beat(
            &[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "-c",
                "sandbox_mode=read-only"
            ],
            &["--strict-codex"],
            &[],
        ),
        "sandboxed"
    );
    assert_eq!(
        beat(
            &[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "--config=approval_policy=on-request"
            ],
            &["--strict-codex"],
            &[],
        ),
        "sandboxed"
    );
    assert_eq!(
        beat(
            &[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "-c",
                "unknown_key=1"
            ],
            &["--strict-codex"],
            &[],
        ),
        "unknown"
    );
    assert_eq!(
        beat(&["codex", "--sandbox", "danger-full-access"], &[], &[]),
        "full"
    );
    assert_eq!(
        beat(
            &["codex", "--sandbox", "danger-full-access"],
            &["--strict-codex"],
            &[],
        ),
        "unknown"
    );
    assert_eq!(
        beat(&["codex", "--sandbox=workspace-write"], &[], &[]),
        "sandboxed"
    );
    assert_eq!(
        beat(
            &["codex", "--sandbox=workspace-write"],
            &["--strict-codex"],
            &[],
        ),
        "sandboxed"
    );
}

/// Scenario: 禁止将 agy 作为内环(心跳拒收 agy-only、混跑排除 agy、hub 拒收旧节点 agy 心跳、panes 标 disallowed)
#[test]
fn unit_prohibits_agy_in_heartbeat_health_and_panes() {
    let hub = Hub::new();
    let ps = hub.dir.path().join("ps.txt");
    std::fs::write(&ps, "").unwrap();

    // 1. agy-only unit: agent check fails with ToS prohibition, permission is none, agents list is empty.
    for (kind, bin) in [
        ("agy", "agy"),
        ("antigravity", "/usr/local/bin/antigravity"),
        ("antigravity-cli", "antigravity-cli"),
    ] {
        hub.set_agents(
            &[("ag", kind, "idle", "w3:p1")],
            &[("w3:p1", &[bin, "--dangerously-skip-permissions"])],
        );
        let out = hub.run(&[
            "heartbeat",
            "--unit",
            "m01",
            "--require",
            "agent,full",
            "--disk-min-free",
            "0",
            "--ps-output",
            ps.to_str().unwrap(),
        ]);
        assert!(out.status.success(), "{kind}: {}", stderr(&out));
        let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
        assert_eq!(doc["permission"], "none", "{kind}: {doc}");
        assert_eq!(doc["agents"], serde_json::json!([]), "{kind}: {doc}");
        assert_eq!(doc["checks"][0]["name"], "agent");
        assert_eq!(doc["checks"][0]["ok"], false, "{kind}: {doc}");
        assert!(
            doc["checks"][0]["detail"]
                .as_str()
                .unwrap()
                .contains("禁止将 agy 作为内环使用"),
            "{kind}: {doc}"
        );
        assert_eq!(doc["checks"][1]["name"], "full");
        assert_eq!(doc["checks"][1]["ok"], false, "{kind}: {doc}");
    }

    // 2. agy alongside a legitimate inner loop (codex): agy is excluded, codex passes cleanly.
    hub.set_agents(
        &[
            ("ag", "agy", "working", "w3:p1"),
            ("cx", "codex", "idle", "w3:p2"),
        ],
        &[
            ("w3:p1", &["agy", "--dangerously-skip-permissions"]),
            (
                "w3:p2",
                &["codex", "--dangerously-bypass-approvals-and-sandbox"],
            ),
        ],
    );
    let out = hub.run(&[
        "heartbeat",
        "--unit",
        "m01",
        "--require",
        "agent,full",
        "--disk-min-free",
        "0",
        "--ps-output",
        ps.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(doc["permission"], "full", "{doc}");
    assert_eq!(doc["checks"][0]["ok"], true, "{doc}");
    assert_eq!(doc["checks"][1]["ok"], true, "{doc}");
    assert_eq!(
        doc["agents"],
        serde_json::json!([{"kind": "codex", "status": "idle", "pane": "w3:p2"}]),
        "{doc}"
    );

    // 3. Hub-side health defense against older nodes that still report agy-only heartbeats.
    hub.register("m01", "mini-01", "aa:bb:cc:dd:ee:01");
    let mut legacy_agy_beat = beat(
        "m01",
        "mini-01",
        &["aa:bb:cc:dd:ee:01"],
        &[("agent", true), ("disk", true), ("full", true)],
    );
    legacy_agy_beat["permission"] = serde_json::json!("full");
    legacy_agy_beat["agents"] =
        serde_json::json!([{"kind": "agy", "status": "idle", "pane": "w3:p1"}]);
    assert!(hub.receive(&legacy_agy_beat).status.success());
    let (state, why) = hub.state_of("m01", &[]);
    assert_eq!(state, "degraded", "{why}");
    assert!(why.contains("禁止将 agy 作为内环使用"), "{why}");
    let chk = hub.run(&["check", "m01"]);
    assert_eq!(chk.status.code(), Some(1), "{}", stderr(&chk));
    assert!(
        stderr(&chk).contains("禁止将 agy 作为内环使用"),
        "{}",
        stderr(&chk)
    );

    // 4. `olp unit panes` still lists agy panes with permission="disallowed" and attention=true even when working.
    let panes_out = hub.run(&["panes", "--json", "--ps-output", ps.to_str().unwrap()]);
    assert_eq!(panes_out.status.code(), Some(0), "{}", stderr(&panes_out));
    let panes_doc: serde_json::Value = serde_json::from_str(&stdout(&panes_out)).unwrap();
    assert_eq!(
        panes_doc["panes"][0],
        serde_json::json!({
            "pane": "w3:p1",
            "kind": "agy",
            "status": "working",
            "permission": "disallowed",
            "attention": true,
        })
    );
    assert_eq!(
        panes_doc["panes"][1],
        serde_json::json!({
            "pane": "w3:p2",
            "kind": "codex",
            "status": "idle",
            "permission": "full",
            "attention": true,
        })
    );
}

/// Scenario: `olp unit panes` 只读巡检本机 herdr 内环窗格(汇总、权限、attention 标记与错误退出码)
#[test]
fn unit_panes_inspects_hygiene_read_only() {
    let hub = Hub::new();
    let log_file = hub.dir.path().join("herdr-calls.log");
    let logging_herdr = hub.dir.path().join("herdr-logging");
    let script = format!(
        "#!/bin/sh\necho \"$*\" >> '{log}'\nexec '{real}' \"$@\"\n",
        log = log_file.display(),
        real = hub.dir.path().join("herdr").display(),
    );
    std::fs::write(&logging_herdr, script).unwrap();
    std::fs::set_permissions(&logging_herdr, std::fs::Permissions::from_mode(0o755)).unwrap();

    let run_panes = |args: &[&str]| -> Output {
        hub.cmd()
            .env("OLP_HERDR", &logging_herdr)
            .arg("panes")
            .args(args)
            .output()
            .unwrap()
    };

    // 1. Zero panes: exits 0 in both text and JSON modes.
    let out = run_panes(&[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let txt = stdout(&out);
    assert!(
        txt.contains("total=0") && txt.contains("没有内环窗格"),
        "{txt}"
    );
    let out = run_panes(&["--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let empty_doc: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(
        empty_doc,
        serde_json::json!({
            "summary": {"total": 0, "working": 0, "idle": 0, "done": 0, "blocked": 0, "other": 0},
            "panes": [],
        })
    );

    // 2. Multiple panes spanning working/idle/done/blocked/other and full/sandboxed/unknown.
    let ps_full = hub.dir.path().join("ps-full.txt");
    std::fs::write(
        &ps_full,
        "101 /usr/local/bin/octos serve --solo --danger-full-access\n",
    )
    .unwrap();
    let ps_sandboxed = hub.dir.path().join("ps-sandboxed.txt");
    std::fs::write(&ps_sandboxed, "102 /usr/local/bin/octos serve --solo\n").unwrap();
    hub.set_agents(
        &[
            ("a1", "claude", "working", "w1:p1"),
            ("a2", "codex", "idle", "w1:p2"),
            ("a3", "agy", "done", "w1:p3"),
            ("a4", "claude", "blocked", "w1:p4"),
            ("a5", "octoscode", "starting", "w1:p5"),
        ],
        &[
            ("w1:p1", &["claude", "--dangerously-skip-permissions"]),
            ("w1:p2", &["codex", "--sandbox=workspace-write"]),
            ("w1:p3", &["agy", "--dangerously-skip-permissions"]),
            ("w1:p4", &["claude"]),
        ],
    );

    let out = run_panes(&["--json", "--ps-output", ps_full.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(
        doc["summary"],
        serde_json::json!({"total": 5, "working": 1, "idle": 1, "done": 1, "blocked": 1, "other": 1})
    );
    assert_eq!(
        doc["panes"],
        serde_json::json!([
            {"pane": "w1:p1", "kind": "claude", "status": "working", "permission": "full", "attention": false},
            {"pane": "w1:p2", "kind": "codex", "status": "idle", "permission": "sandboxed", "attention": true},
            {"pane": "w1:p3", "kind": "agy", "status": "done", "permission": "disallowed", "attention": true},
            {"pane": "w1:p4", "kind": "claude", "status": "blocked", "permission": "unknown", "attention": true},
            {"pane": "w1:p5", "kind": "octoscode", "status": "starting", "permission": "full", "attention": false},
        ])
    );

    // octoscode pane permission derives from `serve_permission`.
    let out_sb = run_panes(&["--json", "--ps-output", ps_sandboxed.to_str().unwrap()]);
    assert_eq!(out_sb.status.code(), Some(0), "{}", stderr(&out_sb));
    let doc_sb: serde_json::Value = serde_json::from_str(&stdout(&out_sb)).unwrap();
    assert_eq!(doc_sb["panes"][4]["permission"], "sandboxed");

    // Text mode includes summary counts and every pane row.
    let out = run_panes(&["--ps-output", ps_full.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let txt = stdout(&out);
    assert!(
        txt.contains("total=5")
            && txt.contains("working=1")
            && txt.contains("idle=1")
            && txt.contains("done=1")
            && txt.contains("blocked=1")
            && txt.contains("other=1"),
        "{txt}"
    );
    assert!(txt.contains("w1:p1\tclaude\tworking\tfull\t-"), "{txt}");
    assert!(
        txt.contains("w1:p2\tcodex\tidle\tsandboxed\tattention"),
        "{txt}"
    );
    assert!(
        txt.contains("w1:p3\tagy\tdone\tdisallowed\tattention"),
        "{txt}"
    );
    assert!(
        txt.contains("w1:p4\tclaude\tblocked\tunknown\tattention"),
        "{txt}"
    );
    assert!(txt.contains("w1:p5\toctoscode\tstarting\tfull\t-"), "{txt}");

    // Strictly read-only: herdr was only queried via `agent list` and `pane process-info`.
    let calls = std::fs::read_to_string(&log_file).unwrap();
    assert!(!calls.trim().is_empty());
    for line in calls.lines() {
        assert!(
            line == "agent list" || line.starts_with("pane process-info --pane "),
            "unexpected non-read-only herdr invocation: {line}"
        );
    }

    // 3. Bad args exit 2.
    assert_eq!(run_panes(&["--bogus"]).status.code(), Some(2));
    assert_eq!(run_panes(&["extra-arg"]).status.code(), Some(2));

    // 4. Failing `herdr agent list` exits 1.
    let broken = hub.dir.path().join("herdr-broken");
    std::fs::write(
        &broken,
        "#!/bin/sh\necho 'daemon unreachable' >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o755)).unwrap();
    for extra in [&[][..], &["--json"][..]] {
        let out = hub
            .cmd()
            .env("OLP_HERDR", &broken)
            .arg("panes")
            .args(extra)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{extra:?}: {}", stderr(&out));
        assert!(
            stderr(&out).contains("读不到 herdr"),
            "{extra:?}: {}",
            stderr(&out)
        );
    }
}

/// Scenario: 心跳防重放(nonce、sent_at 偏差)、插件前缀防冒充、必选内置项与 fail-closed 完整性
#[test]
fn unit_heartbeat_anti_replay_nonce_and_integrity() {
    let hub = Hub::new();
    hub.register("m01", "m01", "aa:bb:cc:dd:ee:01");

    // 1. Missing or skewed (>120s) sent_at is rejected with exit 3.
    let mut bad_sent = beat(
        "m01",
        "m01",
        &["aa:bb:cc:dd:ee:01"],
        &[("agent", true), ("disk", true), ("full", true)],
    );
    bad_sent["sent_at"] = serde_json::json!("not-a-timestamp");
    assert_eq!(hub.receive(&bad_sent).status.code(), Some(3));

    bad_sent["sent_at"] = serde_json::json!(
        (chrono::Utc::now() - chrono::Duration::seconds(300))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    );
    assert_eq!(hub.receive(&bad_sent).status.code(), Some(3));

    // 2. Nonce round-trip + anti-replay: same timestamp + same/empty nonce rejected, new nonce accepted.
    let t0 = now_utc_iso();
    let mut b1 = beat(
        "m01",
        "m01",
        &["aa:bb:cc:dd:ee:01"],
        &[("agent", true), ("disk", true), ("full", true)],
    );
    b1["sent_at"] = serde_json::json!(t0);
    b1["nonce"] = serde_json::json!("nonce-1");

    // Mismatched --expect-nonce rejected on receive.
    let out = hub.run_stdin(
        &["receive", "--expect-nonce", "other"],
        b1.to_string().as_bytes(),
    );
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));

    // Matching --expect-nonce accepted.
    let out = hub.run_stdin(
        &["receive", "--expect-nonce", "nonce-1"],
        b1.to_string().as_bytes(),
    );
    assert!(out.status.success(), "{}", stderr(&out));

    // `check --expect-nonce` passes on match and exits 1 on mismatch.
    assert_eq!(
        hub.run(&["check", "m01", "--expect-nonce", "nonce-1"])
            .status
            .code(),
        Some(0)
    );
    let chk_bad = hub.run(&["check", "m01", "--expect-nonce", "wrong"]);
    assert_eq!(chk_bad.status.code(), Some(1), "{}", stderr(&chk_bad));
    assert!(
        stderr(&chk_bad).contains("存的心跳不是这次拉取的应答"),
        "{}",
        stderr(&chk_bad)
    );

    // Replaying exact same heartbeat (same sent_at + same nonce) rejected.
    assert_eq!(hub.receive(&b1).status.code(), Some(3));

    // Same sent_at with empty nonce rejected.
    let mut b_empty = b1.clone();
    b_empty["nonce"] = serde_json::json!("");
    assert_eq!(hub.receive(&b_empty).status.code(), Some(3));

    // Older sent_at rejected even with new nonce.
    let mut b_old = b1.clone();
    b_old["sent_at"] = serde_json::json!(
        (chrono::Utc::now() - chrono::Duration::seconds(10))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    );
    b_old["nonce"] = serde_json::json!("nonce-older");
    assert_eq!(hub.receive(&b_old).status.code(), Some(3));

    // Same sent_at with a distinct new nonce is accepted.
    let mut b2 = b1.clone();
    b2["nonce"] = serde_json::json!("nonce-2");
    assert!(hub.receive(&b2).status.success());

    // 3. Missing required built-in checks (e.g. only disk, or spoofed plugin:full) -> degraded.
    let spoof = beat(
        "m01",
        "m01",
        &["aa:bb:cc:dd:ee:01"],
        &[
            ("disk", true),
            ("plugin:full", true),
            ("plugin:agent", true),
        ],
    );
    assert!(hub.receive(&spoof).status.success());
    let (state, why) = hub.state_of("m01", &[]);
    assert_eq!(state, "degraded", "{why}");
    assert!(
        why.contains("巡检缺项:") && why.contains("agent/serve") && why.contains("full"),
        "{why}"
    );

    // 4. `heartbeat --nonce` writes nonce; herdr failure forces permission="unknown" even with full octos serve.
    let ps_full = hub.dir.path().join("ps-full.txt");
    std::fs::write(
        &ps_full,
        "101 /usr/local/bin/octos serve --solo --danger-full-access\n",
    )
    .unwrap();
    let out = hub
        .cmd()
        .args([
            "heartbeat",
            "--unit",
            "m01",
            "--nonce",
            "pull-42",
            "--require",
            "agent,disk,full",
            "--disk-min-free",
            "0",
            "--ps-output",
            ps_full.to_str().unwrap(),
        ])
        .env("OLP_HERDR", hub.dir.path().join("no-herdr"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(doc["nonce"], "pull-42");
    assert_eq!(doc["permission"], "unknown", "{doc}");

    // 5. Empty pane for a PERMISSION_KINDS agent fails closed to permission="unknown".
    hub.set_agents(&[("cx", "codex", "idle", "")], &[]);
    let out = hub.run(&[
        "heartbeat",
        "--unit",
        "m01",
        "--require",
        "agent,full",
        "--disk-min-free",
        "0",
        "--ps-output",
        ps_full.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(doc["permission"], "unknown", "{doc}");
}

/// Scenario: 下级集群心跳(`--cluster` + `--require disk`)仅要求 disk 巡检,非集群单元仍要求 agent/serve 与 full
#[test]
fn cluster_heartbeat_only_requires_disk_while_non_cluster_requires_agent_and_full() {
    let hub = Hub::new();
    hub.register("city-b", "host-b", "aa:bb:cc:dd:ee:0b");
    hub.register("m01", "host-1", "aa:bb:cc:dd:ee:01");

    // Cluster heartbeat with only `disk` (no local inner loop, permission="none", dispatchable=1) -> healthy!
    let mut cluster_beat = beat(
        "city-b",
        "host-b",
        &["aa:bb:cc:dd:ee:0b"],
        &[("disk", true)],
    );
    cluster_beat["permission"] = serde_json::json!("none");
    cluster_beat["agents"] = serde_json::json!([]);
    cluster_beat["cluster"] = serde_json::json!({
        "units": 1,
        "dispatchable": 1,
        "upper_cards": 0,
        "local_cards": 0
    });
    assert!(hub.receive(&cluster_beat).status.success());
    let (state, why) = hub.state_of("city-b", &[]);
    assert_eq!(state, "healthy", "{why}");
    let status = hub.status(&[]);
    let city_row = status["units"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["unit"] == "city-b")
        .unwrap();
    assert_eq!(city_row["dispatchable"], true, "{city_row}");
    assert_eq!(hub.run(&["check", "city-b"]).status.code(), Some(0));

    // Non-cluster heartbeat with only `disk` still fails with 巡检缺项:agent/serve、full.
    let plain_beat = beat("m01", "host-1", &["aa:bb:cc:dd:ee:01"], &[("disk", true)]);
    assert!(hub.receive(&plain_beat).status.success());
    let (state, why) = hub.state_of("m01", &[]);
    assert_eq!(state, "degraded", "{why}");
    assert!(why.contains("巡检缺项:agent/serve、full"), "{why}");
    assert_eq!(hub.run(&["check", "m01"]).status.code(), Some(1));
}
