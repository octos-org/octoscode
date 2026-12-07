#![cfg(unix)]

//! Contract tests for `olp board stall` (SDD spec:
//! `specs/task-olp-stall.spec.md`): the cluster is stalled when cards are
//! open, nobody works on them and the log is silent; each silence is
//! reported with its card, cause and event, and not over and over.

#[path = "support/olp_env.rs"]
mod olp_env;

use std::io::Write;
use std::process::{Command, Output, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_octoscode");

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
        Hub {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn log(&self) -> String {
        self.dir.path().join("log").to_string_lossy().into_owned()
    }

    fn olp(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = Command::new(BIN)
            .arg("olp")
            .args(args)
            .env("OLP_UNITS_DIR", self.dir.path().join("units"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        child.wait_with_output().unwrap()
    }

    fn ok(&self, args: &[&str], stdin: &str) -> String {
        let out = self.olp(args, stdin);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        stdout(&out)
    }

    /// Register `unit` and give it a heartbeat whose one inner loop is in `status`.
    fn beat(&self, unit: &str, status: &str) {
        let host = format!("host-{unit}");
        let mac = format!("aa:bb:cc:dd:ee:{:02x}", unit.as_bytes()[unit.len() - 1]);
        self.ok(
            &["unit", "register", unit, "--hostname", &host, "--mac", &mac],
            "",
        );
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let nonce = format!(
            "n{}",
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let sent_at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let beat = serde_json::json!({
            "v": 1, "unit": unit, "hostname": host, "macs": [mac],
            "sent_at": sent_at,
            "nonce": nonce,
            "checks": [
                {"name": "agent", "ok": true},
                {"name": "disk", "ok": true},
                {"name": "full", "ok": true},
            ],
            "agents": [{"kind": "octoscode", "status": status, "pane": "w1:p1"}],
        });
        self.ok(&["unit", "receive"], &beat.to_string());
    }

    fn card(&self, unit: &str, title: &str) {
        let log = self.log();
        self.ok(
            &[
                "card",
                "dispatch",
                unit,
                "--log",
                &log,
                "--title",
                title,
                "--wake",
                "w1:p1",
                "--allow-busy",
            ],
            "正文\n",
        );
    }

    fn stall(&self, extra: &[&str]) -> serde_json::Value {
        let log = self.log();
        let mut args = vec!["board", "stall", &log, "--json"];
        args.extend_from_slice(extra);
        serde_json::from_str(&self.ok(&args, "")).unwrap()
    }
}

/// Scenario: 有人在工作、或日志刚有动静,都不算静默
#[test]
fn working_units_and_a_fresh_log_are_not_a_stall() {
    let hub = Hub::new();
    hub.beat("m07", "working");
    hub.beat("m08", "idle");
    std::fs::create_dir_all(hub.log()).unwrap();
    // No open card at all.
    let seen = hub.stall(&["--quiet", "0"]);
    assert_eq!(
        (seen["stalled"].as_bool(), seen["open"].as_u64()),
        (Some(false), Some(0))
    );

    hub.card("m07", "长时间构建");
    hub.card("m08", "等着的卡");
    // One holder is working: a long build is normal.
    let seen = hub.stall(&["--quiet", "0"]);
    assert_eq!(seen["stalled"], false, "{seen}");
    assert_eq!(seen["working_units"], serde_json::json!(["m07"]));
    assert!(seen["alerts"].as_array().unwrap().is_empty());

    // Nobody works now, but the log moved a moment ago.
    hub.beat("m07", "idle");
    let seen = hub.stall(&[]);
    assert_eq!(seen["stalled"], false, "{seen}");
    let text = hub.ok(&["board", "stall", &hub.log()], "");
    assert!(text.contains("还没到静默的时间"), "{text}");
}

/// Scenario: 整体静默时逐张卡说明原因、起点和谁能推动
#[test]
fn a_stall_names_each_card_its_cause_and_who_can_move_it() {
    let hub = Hub::new();
    hub.beat("m07", "idle");
    hub.beat("m08", "blocked");
    hub.card("m07", "没领取的卡");
    hub.card("m08", "领了没回执的卡");
    hub.card("m08", "等外环复验的卡");
    let log = hub.log();
    let conf = hub.dir.path().join("unit.conf");
    std::fs::write(
        &conf,
        format!("hub = local\nunit = m08\nstore = log\nlog = {log}\n"),
    )
    .unwrap();
    let unit = |args: &[&str]| {
        let out = Command::new(BIN)
            .args(["olp", "remote"])
            .args(args)
            .env("OLP_UNIT_CONF", &conf)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
    };
    unit(&["progress", "2", "claimed"]);
    unit(&["progress", "3", "claimed"]);
    unit(&["ack", "3", "done", "commit abc1234,测试通过"]);

    let seen = hub.stall(&["--quiet", "0"]);
    assert_eq!(seen["stalled"], true, "{seen}");
    let alerts = seen["alerts"].as_array().unwrap();
    assert_eq!(alerts.len(), 3, "{seen}");
    let of = |n: u64| alerts.iter().find(|a| a["number"] == n).unwrap();
    assert_eq!(of(1)["waits_on"], "unit");
    assert!(of(1)["cause"].as_str().unwrap().contains("没有领取"));
    assert_eq!(
        (of(1)["unit"].as_str(), of(1)["seq"].as_u64()),
        (Some("m07"), Some(1))
    );
    assert!(of(2)["cause"].as_str().unwrap().contains("领取后没有回执"));
    assert_eq!(of(3)["waits_on"], "outer");
    assert!(
        of(3)["cause"].as_str().unwrap().contains("待复验"),
        "{seen}"
    );
    assert!(!of(3)["since"].as_str().unwrap().is_empty());

    // A unit the hub cannot see is said to be unseen, not assumed busy.
    hub.ok(
        &[
            "card",
            "dispatch",
            "m09",
            "--log",
            &log,
            "--title",
            "未登记单元的卡",
            "--skip-health",
        ],
        "正文\n",
    );
    let seen = hub.stall(&["--quiet", "0", "--state", "/dev/null"]);
    assert_eq!(seen["unknown_units"], serde_json::json!(["m09"]));
    assert_eq!(seen["stalled"], true);
}

/// Scenario: 单元有自己的静默上限时,它手里的卡按自己的静默时间单独判定(critical)
#[test]
fn a_unit_with_its_own_limit_is_judged_by_its_own_silence() {
    let hub = Hub::new();
    let log = hub.log();
    std::fs::create_dir_all(&log).unwrap();
    // Two cards dispatched two hours ago: one to another cluster, one to m07.
    let then = (chrono::Utc::now() - chrono::Duration::hours(2))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let lines: Vec<String> = [(1, "city-b"), (2, "m07")]
        .iter()
        .map(|(n, unit)| {
            serde_json::json!({
                "seq": n, "ts": then, "kind": "dispatched", "card": n, "unit": unit,
                "actor": "测试", "data": {"title": format!("给 {unit} 的卡"), "body": "正文"},
            })
            .to_string()
        })
        .collect();
    std::fs::write(
        format!("{log}/events-000001.jsonl"),
        lines.join("\n") + "\n",
    )
    .unwrap();
    hub.beat("m07", "idle");
    let numbers = |seen: &serde_json::Value| -> Vec<u64> {
        seen["alerts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["number"].as_u64().unwrap())
            .collect()
    };
    let set = |value: &str| {
        hub.ok(
            &[
                "tune",
                "set",
                &log,
                "stall_quiet",
                value,
                "--unit",
                "city-b",
                "--reason",
                "对方是一个集群,节奏慢",
            ],
            "",
        );
    };
    // Its limit is four hours: after two it is not reported, the other is.
    set("14400");
    let seen = hub.stall(&["--quiet", "0", "--state", "/dev/null"]);
    assert_eq!(numbers(&seen), [2], "{seen}");
    // One hour: reported, though the log just had a new event and the
    // general limit (ten minutes, no --quiet) is far from reached.
    set("3600");
    let seen = hub.stall(&["--state", "/dev/null"]);
    assert_eq!(seen["stalled"], true, "{seen}");
    assert_eq!(numbers(&seen), [1], "{seen}");
    // ...and though another unit is at work.
    hub.beat("m07", "working");
    let seen = hub.stall(&["--quiet", "0", "--state", "/dev/null"]);
    assert_eq!(numbers(&seen), [1], "{seen}");
    // Its own limit taken back, it follows the general rule again.
    hub.beat("m07", "idle");
    set("none");
    set("none");
    let seen = hub.stall(&["--quiet", "0", "--state", "/dev/null"]);
    assert_eq!(numbers(&seen), [1, 2], "{seen}");
    assert_eq!(hub.stall(&["--state", "/dev/null"])["stalled"], false);
}

/// Scenario: 同一段沉默不连着报,变了才再报,最多三次
#[test]
fn the_same_silence_is_not_reported_over_and_over() {
    let hub = Hub::new();
    hub.beat("m07", "idle");
    hub.card("m07", "卡一");
    hub.card("m07", "卡二");
    let count = |seen: &serde_json::Value| seen["alerts"].as_array().unwrap().len();
    let run = || hub.stall(&["--quiet", "0"]);
    assert_eq!(count(&run()), 2); // run 1: both, first report
    let again = run(); // run 2
    assert_eq!((count(&again), again["held_back"].as_u64()), (0, Some(2)));
    assert_eq!(again["stalled"], true);
    assert_eq!(count(&run()), 0); // run 3

    // Something happened to card 2: it is reported afresh, card 1 is not.
    let log = hub.log();
    hub.ok(
        &[
            "card",
            "snooze",
            "--log",
            &log,
            "2",
            "--until",
            "2020-01-01",
            "等过了",
        ],
        "",
    );
    let seen = run(); // run 4: card 1 is due again as well (3 runs later)
    let numbers: Vec<u64> = seen["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["number"].as_u64().unwrap())
        .collect();
    assert_eq!(numbers, vec![1, 2], "{seen}");
    assert_eq!(seen["alerts"][0]["reports"], 2);
    assert_eq!(seen["alerts"][1]["reports"], 1);

    // Card 1 gets its third report three runs later, and then no more.
    let mut reports_of_1 = 2;
    for _ in 0..12 {
        let seen = run();
        if let Some(a) = seen["alerts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["number"] == 1)
        {
            reports_of_1 = a["reports"].as_u64().unwrap();
        }
    }
    assert_eq!(reports_of_1, 3);
    assert_eq!(count(&run()), 0);

    // Usage.
    let out = hub.olp(&["board", "stall"], "");
    assert_eq!(out.status.code(), Some(2));
    let out = hub.olp(&["board", "stall", "/no/such/dir"], "");
    assert_eq!(out.status.code(), Some(2));
}

/// Scenario: --peek 只看不记
#[test]
fn a_peek_reports_the_same_and_spends_nothing() {
    let hub = Hub::new();
    hub.beat("m07", "idle");
    hub.card("m07", "卡一");
    let numbers = |seen: &serde_json::Value| -> Vec<(u64, u64)> {
        seen["alerts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| {
                (
                    a["number"].as_u64().unwrap(),
                    a["reports"].as_u64().unwrap(),
                )
            })
            .collect()
    };
    // Any number of looks: each shows the first report, none is counted.
    for _ in 0..5 {
        let seen = hub.stall(&["--quiet", "0", "--peek"]);
        assert_eq!(numbers(&seen), vec![(1, 1)], "{seen}");
    }
    assert!(
        !std::path::Path::new(&hub.log())
            .join("stall-state.json")
            .exists()
    );
    // The first counted run is still the first report.
    let seen = hub.stall(&["--quiet", "0"]);
    assert_eq!(numbers(&seen), vec![(1, 1)], "{seen}");
    // Reported now: a look shows nothing new, like a counted run would.
    let seen = hub.stall(&["--quiet", "0", "--peek"]);
    assert_eq!(
        (numbers(&seen), seen["held_back"].as_u64()),
        (vec![], Some(1))
    );
}

/// Scenario: 标记离线的单元留下的旧心跳不算有人在工作
#[test]
fn an_offline_unit_with_an_old_heartbeat_is_not_working() {
    let hub = Hub::new();
    hub.beat("m07", "working");
    hub.card("m07", "单元已经下线的卡");
    hub.ok(&["unit", "set-state", "m07", "offline"], "");
    // Marked offline a moment ago, heartbeat still fresh: it may well be
    // working.
    let seen = hub.stall(&["--quiet", "0", "--state", "/dev/null"]);
    assert_eq!(seen["stalled"], false, "{seen}");
    // The heartbeat is from an hour ago: it says nothing about now.
    let path = hub.dir.path().join("units/heartbeat/m07.json");
    let mut beat: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    beat["received_at"] = serde_json::json!(beat["received_at"].as_f64().unwrap() - 3600.0);
    std::fs::write(&path, beat.to_string()).unwrap();
    let seen = hub.stall(&["--quiet", "0", "--state", "/dev/null"]);
    assert_eq!(seen["stalled"], true, "{seen}");
    assert_eq!(seen["working_units"], serde_json::json!([]));
    assert_eq!(seen["unknown_units"], serde_json::json!(["m07"]));
    assert_eq!(seen["alerts"][0]["number"], 1);
}

/// Scenario: 文字输出跟着实际采用的判定
#[test]
fn the_text_follows_the_decision_a_policy_made() {
    let hub = Hub::new();
    // The built-in rule sees a working unit and would say "no stall".
    hub.beat("m08", "working");
    hub.card("m08", "内环其实卡住了的卡");
    let log = hub.log();
    let builtin = hub.ok(
        &[
            "board",
            "stall",
            &log,
            "--quiet",
            "0",
            "--state",
            "/dev/null",
        ],
        "",
    );
    assert!(builtin.contains("没有静默"), "{builtin}");
    let policy = script(
        hub.dir.path(),
        "stalled.sh",
        "cat > /dev/null\necho '{\"stalled\":true,\"alerts\":[{\"number\":1,\"waits_on\":\"unit\",\"cause\":\"内环空转\"}]}'",
    );
    let text = hub.ok(
        &[
            "board",
            "stall",
            &log,
            "--quiet",
            "0",
            "--state",
            "/dev/null",
            "--policy",
            &policy,
        ],
        "",
    );
    assert!(text.contains("[stall] #1"), "{text}");
    assert!(text.contains("内环空转"), "{text}");
    assert!(!text.contains("没有静默"), "{text}");
    // And the other way: the policy says it is not one.
    hub.beat("m08", "idle");
    let calm = script(
        hub.dir.path(),
        "calm.sh",
        "cat > /dev/null\necho '{\"stalled\":false,\"alerts\":[]}'",
    );
    let text = hub.ok(
        &[
            "board",
            "stall",
            &log,
            "--quiet",
            "0",
            "--state",
            "/dev/null",
            "--policy",
            &calm,
        ],
        "",
    );
    assert!(text.contains("策略判定不算静默"), "{text}");
    assert!(!text.contains("[stall]"), "{text}");
}

/// A policy: a shell script that ignores its input and prints `answer`.
#[cfg(test)]
fn script(dir: &std::path::Path, name: &str, body: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.to_string_lossy().into_owned()
}

/// Scenario: 判定可以交给外部策略,它看到事实并决定每张卡的原因
#[test]
fn an_external_policy_decides_and_sees_the_facts() {
    let hub = Hub::new();
    hub.beat("m08", "blocked");
    hub.card("m08", "卡在审批框的卡");
    let seen_facts = hub.dir.path().join("facts.json");
    let policy = script(
        hub.dir.path(),
        "policy.sh",
        &format!(
            "cat > {}\necho 'a line that is not the answer'\n\
             echo '{{\"stalled\":true,\"alerts\":[{{\"number\":1,\"waits_on\":\"unit\",\"cause\":\"内环停在审批框上\"}}]}}'",
            seen_facts.display()
        ),
    );
    // The built-in rule cannot tell a blocked inner loop from an absent one.
    let builtin = hub.stall(&["--quiet", "0", "--state", "/dev/null"]);
    assert!(
        builtin["alerts"][0]["cause"]
            .as_str()
            .unwrap()
            .contains("没有领取")
    );

    let seen = hub.stall(&["--quiet", "0", "--state", "/dev/null", "--policy", &policy]);
    assert_eq!(seen["stalled"], true, "{seen}");
    let alert = &seen["alerts"][0];
    assert_eq!(alert["cause"], "内环停在审批框上");
    // What the tool knows stays the tool's: unit, event and time are not the policy's to say.
    assert_eq!(
        (alert["unit"].as_str(), alert["seq"].as_u64()),
        (Some("m08"), Some(1))
    );
    let facts: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&seen_facts).unwrap()).unwrap();
    let card = &facts["cards"][0];
    assert_eq!(
        (
            card["number"].as_u64(),
            card["unit"].as_str(),
            card["partition"].as_str(),
            card["claimed"].as_bool()
        ),
        (Some(1), Some("m08"), Some("working"), Some(false)),
        "{facts}"
    );
    assert_eq!(card["agents"], serde_json::json!(["blocked"]));
    assert_eq!(facts["quiet"], 0);

    // A policy may also say that this is no stall. The environment variable names one too.
    let calm = script(hub.dir.path(), "calm.sh", "echo '{\"stalled\":false}'");
    let log = hub.log();
    let out = Command::new(BIN)
        .args(["olp", "board", "stall", &log, "--quiet", "0", "--json"])
        .args(["--state", "/dev/null"])
        .env("OLP_UNITS_DIR", hub.dir.path().join("units"))
        .env("OLP_STALL_POLICY", &calm)
        .output()
        .unwrap();
    let seen: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(seen["stalled"], false, "{seen}");
}

/// Scenario: 策略失败或越界时退回内置规则并说明原因
#[test]
fn a_policy_that_fails_or_oversteps_falls_back_to_the_builtin_rule() {
    let hub = Hub::new();
    hub.beat("m07", "idle");
    hub.card("m07", "没领取的卡");
    let log = hub.log();
    let alert = |cause: &str, waits_on: &str, number: u64| {
        format!(
            "echo '{{\"stalled\":true,\"alerts\":[{{\"number\":{number},\"waits_on\":\"{waits_on}\",\"cause\":\"{cause}\"}}]}}'"
        )
    };
    let long = "长".repeat(201);
    let cases = [
        ("exit 3", "退出码 3"),
        ("echo not json", "输出里没有 JSON"),
        ("echo '{\"alerts\":[]}'", "输出不是约定的 JSON"),
        (&alert("x", "unit", 99)[..], "#99 不是未了结的卡"),
        (
            &alert("x", "operator", 1)[..],
            "waits_on 只能是 unit 或 outer",
        ),
        (&alert("", "unit", 1)[..], "cause 要是 1 到 200 字的一行"),
        (&alert(&long, "unit", 1)[..], "cause 要是 1 到 200 字的一行"),
        (
            "echo '{\"stalled\":true,\"alerts\":[{\"number\":1,\"waits_on\":\"unit\",\"cause\":\"a\"},{\"number\":1,\"waits_on\":\"unit\",\"cause\":\"b\"}]}'",
            "#1 出现了两次",
        ),
    ];
    for (index, (body, why)) in cases.iter().enumerate() {
        let policy = script(hub.dir.path(), &format!("p{index}.sh"), body);
        let out = hub.olp(
            &[
                "board",
                "stall",
                &log,
                "--quiet",
                "0",
                "--json",
                "--state",
                "/dev/null",
                "--policy",
                &policy,
            ],
            "",
        );
        assert!(out.status.success(), "{body}: {}", stderr(&out));
        let err = stderr(&out);
        assert!(
            err.contains(why) && err.contains("改用内置规则"),
            "{body}: {err}"
        );
        let seen: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
        assert!(
            seen["alerts"][0]["cause"]
                .as_str()
                .unwrap()
                .contains("没有领取"),
            "{body}: {seen}"
        );
    }
    // A command that cannot start is a failed policy too, not a crash.
    let out = hub.olp(
        &[
            "board",
            "stall",
            &log,
            "--quiet",
            "0",
            "--state",
            "/dev/null",
            "--policy",
            "/nonexistent/policy",
        ],
        "",
    );
    assert!(
        out.status.success() && stderr(&out).contains("起不来"),
        "{}",
        stderr(&out)
    );
    assert!(stdout(&out).contains("没有领取"));
    // --policy without its value is a usage error.
    assert_eq!(
        hub.olp(&["board", "stall", &log, "--policy"], "")
            .status
            .code(),
        Some(2)
    );
}

/// Scenario: 样本文件留下每次的事实和判定,只差秒数的不重复记
#[test]
fn samples_keep_the_facts_and_both_decisions_once_per_change() {
    let hub = Hub::new();
    hub.beat("m08", "blocked");
    let log = hub.log();
    std::fs::create_dir_all(&log).unwrap();
    let file = hub.dir.path().join("samples.jsonl");
    let samples = file.to_string_lossy().into_owned();
    let lines = || -> Vec<serde_json::Value> {
        std::fs::read_to_string(&file)
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    };
    // Nothing open: nothing to decide, nothing recorded.
    hub.stall(&[
        "--quiet",
        "0",
        "--state",
        "/dev/null",
        "--samples",
        &samples,
    ]);
    assert!(lines().is_empty());

    hub.card("m08", "卡在审批框的卡");
    hub.stall(&[
        "--quiet",
        "0",
        "--state",
        "/dev/null",
        "--samples",
        &samples,
    ]);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    hub.stall(&[
        "--quiet",
        "0",
        "--state",
        "/dev/null",
        "--samples",
        &samples,
    ]);
    let seen = lines();
    assert_eq!(seen.len(), 1, "a second run a second later adds nothing");
    let first = &seen[0];
    assert_eq!(
        first["facts"]["cards"][0]["agents"],
        serde_json::json!(["blocked"])
    );
    assert_eq!(first["builtin"]["stalled"], true);
    assert!(first.get("policy").is_none() && !first["ts"].as_str().unwrap().is_empty());

    // A policy's decision is recorded beside the built-in one; so is a policy's failure.
    let policy = script(
        hub.dir.path(),
        "policy.sh",
        "echo '{\"stalled\":true,\"alerts\":[{\"number\":1,\"waits_on\":\"unit\",\"cause\":\"内环停在审批框上\"}]}'",
    );
    hub.stall(&[
        "--quiet",
        "0",
        "--state",
        "/dev/null",
        "--samples",
        &samples,
        "--policy",
        &policy,
    ]);
    let broken = script(hub.dir.path(), "broken.sh", "exit 3");
    let out = Command::new(BIN)
        .args(["olp", "board", "stall", &log, "--quiet", "0", "--json"])
        .args(["--state", "/dev/null", "--policy", &broken])
        .env("OLP_UNITS_DIR", hub.dir.path().join("units"))
        .env("OLP_STALL_SAMPLES", &samples)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let seen = lines();
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert_eq!(seen[1]["policy"]["alerts"][0]["cause"], "内环停在审批框上");
    assert!(
        seen[1]["builtin"]["alerts"][0]["cause"]
            .as_str()
            .unwrap()
            .contains("没有领取")
    );
    assert_eq!(seen[2]["policy_error"], "退出码 3");
    assert!(seen[2].get("policy").is_none());
}

/// Scenario: 重放样本,比较内置规则与策略、或这个版本与当时的判定
#[test]
fn a_replay_compares_decisions_on_recorded_facts() {
    let hub = Hub::new();
    hub.beat("m08", "blocked");
    hub.card("m08", "卡在审批框的卡");
    let file = hub.dir.path().join("samples.jsonl");
    let samples = file.to_string_lossy().into_owned();
    let blocked = script(
        hub.dir.path(),
        "blocked.sh",
        "echo '{\"stalled\":true,\"alerts\":[{\"number\":1,\"waits_on\":\"unit\",\"cause\":\"内环停在审批框上\"}]}'",
    );
    // One sample decided by the built-in rule alone, one decided by a policy.
    hub.stall(&[
        "--quiet",
        "0",
        "--state",
        "/dev/null",
        "--samples",
        &samples,
    ]);
    hub.stall(&[
        "--quiet",
        "0",
        "--state",
        "/dev/null",
        "--samples",
        &samples,
        "--policy",
        &blocked,
    ]);
    let replay = |extra: &[&str]| {
        let mut args = vec!["board", "stall", "--replay", &samples];
        args.extend_from_slice(extra);
        hub.olp(&args, "")
    };

    // No policy: this build's rule against what was decided then. The first
    // sample agrees; the second was decided by a policy this build does not have.
    let out = replay(&[]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("2 份样本:1 份一致,1 份不同"), "{text}");
    assert!(
        text.contains("第 2 行") && text.contains("#1 ") && text.contains("内环停在审批框上"),
        "{text}"
    );
    assert!(text.contains("没有领取"), "{text}");

    // With the policy: the built-in rule against it, on both samples.
    let out = replay(&["--policy", &blocked, "--json"]);
    assert_eq!(out.status.code(), Some(1));
    let seen: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(
        (seen["samples"].as_u64(), seen["same"].as_u64()),
        (Some(2), Some(0)),
        "{seen}"
    );
    assert_eq!(seen["differing"][0]["line"], 1);

    // A policy that calls it no stall, and one that fails, both count as different.
    let calm = script(hub.dir.path(), "calm.sh", "echo '{\"stalled\":false}'");
    let text = stdout(&replay(&["--policy", &calm]));
    assert!(text.contains("内置规则判为静默,策略判为不算静默"), "{text}");
    let broken = script(hub.dir.path(), "broken.sh", "exit 3");
    let out = replay(&["--policy", &broken]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stdout(&out).contains("策略没有给出可用的判定(退出码 3)"));

    // Only samples the built-in rule decided: all agree, exit 0.
    let first = std::fs::read_to_string(&file).unwrap();
    let only = hub.dir.path().join("only.jsonl");
    std::fs::write(&only, first.lines().next().unwrap()).unwrap();
    let only = only.to_string_lossy().into_owned();
    let out = hub.olp(&["board", "stall", "--replay", &only], "");
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    assert!(stdout(&out).contains("1 份样本:1 份一致,0 份不同"));

    // Bad input.
    let log = hub.log();
    assert_eq!(replay(&[&log[..]]).status.code(), Some(2));
    let missing = hub.olp(&["board", "stall", "--replay", "/nonexistent/samples"], "");
    assert_eq!(missing.status.code(), Some(4));
    std::fs::write(&file, "not a sample\n").unwrap();
    assert_eq!(replay(&[]).status.code(), Some(4));
}

/// Scenario: 没有带 relax feature 的构建拒绝 --policy-crate
#[cfg(not(feature = "relax"))]
#[test]
fn a_build_without_relax_refuses_a_policy_crate() {
    let hub = Hub::new();
    std::fs::create_dir_all(hub.log()).unwrap();
    let out = hub.olp(
        &[
            "board",
            "stall",
            &hub.log(),
            "--policy-crate",
            "/tmp/whatever",
        ],
        "",
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(
        stderr(&out).contains("--features relax"),
        "{}",
        stderr(&out)
    );
}

/// Scenario: 带 relax feature 时,策略包由 relax 在包目录里从源码运行
#[cfg(feature = "relax")]
#[test]
fn a_policy_crate_is_run_by_relax_in_its_own_folder() {
    let hub = Hub::new();
    hub.beat("m07", "idle");
    hub.card("m07", "没领取的卡");
    let log = hub.log();
    let package = hub.dir.path().join("stall-policy");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(
        package.join("Cargo.toml"),
        "[package]\nname = \"stall-policy\"\nversion = \"0.1.0\"\n[dependencies]\nname = \"x\"\n",
    )
    .unwrap();
    let calls = hub.dir.path().join("relax-calls");
    // A stand-in for relax: records how it was called and answers.
    let relax = script(
        hub.dir.path(),
        "relax",
        &format!(
            "echo \"$PWD|$*\" >> {}\ncat > /dev/null\n\
             echo '{{\"stalled\":true,\"alerts\":[{{\"number\":1,\"waits_on\":\"outer\",\"cause\":\"策略包说的\"}}]}}'",
            calls.display()
        ),
    );
    let run = |dir: &str| {
        Command::new(BIN)
            .args(["olp", "board", "stall", &log, "--quiet", "0", "--json"])
            .args(["--state", "/dev/null", "--policy-crate", dir])
            .env("OLP_UNITS_DIR", hub.dir.path().join("units"))
            .env("OLP_RELAX", &relax)
            .output()
            .unwrap()
    };
    let out = run(&package.to_string_lossy());
    assert!(out.status.success(), "{}", stderr(&out));
    let seen: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(seen["alerts"][0]["cause"], "策略包说的", "{seen}");
    assert_eq!(seen["alerts"][0]["waits_on"], "outer");
    let call = std::fs::read_to_string(&calls).unwrap();
    let real = std::fs::canonicalize(&package).unwrap();
    let (cwd, args) = call.trim().split_once('|').unwrap();
    assert_eq!(std::fs::canonicalize(cwd).unwrap(), real);
    assert_eq!(args, "run --unattended --quiet stall-policy");

    // A folder that is not a package is a usage error, before anything runs.
    let out = run(&hub.dir.path().to_string_lossy());
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("Cargo.toml"), "{}", stderr(&out));
}
