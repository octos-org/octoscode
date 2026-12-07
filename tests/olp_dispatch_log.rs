#![cfg(unix)]

//! Contract tests for dispatching to the event log (SDD spec:
//! `specs/task-olp-dispatch-log.spec.md`): `olp card dispatch --log` checks
//! the unit's health, its reviewers and its load, then writes the card.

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

    fn dispatch(&self, unit: &str, title: &str, extra: &[&str]) -> Output {
        let log = self.log();
        let mut args = vec!["card", "dispatch", unit, "--log", &log, "--title", title];
        args.extend_from_slice(extra);
        self.olp(&args, "背景与验收标准\n")
    }

    /// Register a unit and give it a fresh heartbeat with these reviewers
    /// (kind, installed, logged in), inner loops, and optional permission.
    fn unit_with_permission(
        &self,
        unit: &str,
        checks_ok: bool,
        reviewers: &[(&str, bool, bool)],
        agents: &[&str],
        permission: Option<&str>,
    ) {
        let host = format!("host-{unit}");
        let mac = format!("aa:bb:cc:dd:ee:{:02x}", unit.as_bytes()[unit.len() - 1]);
        let out = self.olp(
            &["unit", "register", unit, "--hostname", &host, "--mac", &mac],
            "",
        );
        assert!(out.status.success(), "{}", stderr(&out));
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let nonce = format!(
            "n{}",
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let sent_at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let mut beat = serde_json::json!({
            "v": 1, "unit": unit, "hostname": host, "macs": [mac],
            "sent_at": sent_at,
            "nonce": nonce,
            "checks": [
                {"name": "agent", "ok": true, "detail": "ok"},
                {"name": "disk", "ok": checks_ok, "detail": "空闲 3%"},
                {"name": "full", "ok": true, "detail": "ok"},
            ],
            "reviewers": reviewers.iter().map(|(kind, installed, logged_in)| {
                serde_json::json!({"kind": kind, "installed": installed, "logged_in": logged_in})
            }).collect::<Vec<_>>(),
            "agents": agents.iter().map(|kind| {
                serde_json::json!({"kind": kind, "status": "idle", "pane": "w1:p1"})
            }).collect::<Vec<_>>(),
        });
        if let Some(perm) = permission {
            beat["permission"] = serde_json::json!(perm);
        }
        let out = self.olp(&["unit", "receive"], &beat.to_string());
        assert!(out.status.success(), "{}", stderr(&out));
    }

    fn unit(&self, unit: &str, checks_ok: bool, reviewers: &[(&str, bool, bool)], agents: &[&str]) {
        self.unit_with_permission(unit, checks_ok, reviewers, agents, None);
    }

    fn events(&self) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        let Ok(dir) = std::fs::read_dir(self.log()) else {
            return out;
        };
        let mut files: Vec<_> = dir.map(|e| e.unwrap().path()).collect();
        files.sort();
        for file in files
            .iter()
            .filter(|f| f.extension().is_some_and(|e| e == "jsonl"))
        {
            for line in std::fs::read_to_string(file).unwrap().lines() {
                out.push(serde_json::from_str(line).unwrap());
            }
        }
        out
    }
}

/// Scenario: 健康且空闲的单元接到卡,同一个键重跑不重复派卡
#[test]
fn a_healthy_free_unit_gets_the_card_once() {
    let hub = Hub::new();
    hub.unit("m07", true, &[("codex", true, true)], &["octoscode"]);
    let extra = [
        "--impl",
        "octoscode",
        "--review",
        "codex",
        "--wake",
        "w1:p1",
        "--json",
    ];
    let out = hub.dispatch("m07", "修复解析器", &extra);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let said: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(said["number"], 1);
    assert_eq!(said["created"], true);
    assert_eq!(said["pane"], "w1:p1");
    assert!(said["key"].as_str().unwrap().starts_with("dispatch:m07:"));

    // The same command again: the same card, nothing new, and not "busy".
    let again = hub.dispatch("m07", "修复解析器", &extra);
    assert_eq!(again.status.code(), Some(0), "{}", stderr(&again));
    let said: serde_json::Value = serde_json::from_str(&stdout(&again)).unwrap();
    assert_eq!(
        (said["number"].as_u64(), said["created"].as_bool()),
        (Some(1), Some(false))
    );
    let events = hub.events();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["kind"], "dispatched");
    assert_eq!(events[0]["unit"], "m07");
    assert_eq!(events[0]["data"]["pane"], "w1:p1");
    assert_eq!(events[0]["data"]["review"], serde_json::json!(["codex"]));

    // Usage errors write nothing.
    for bad in [
        vec!["--impl", "octoscode"],
        vec!["--review", "codex,codex"],
        vec!["--wake", "bad pane"],
        vec!["--key", "有空格 的键"],
    ] {
        let out = hub.dispatch("m07", "另一张", &bad);
        assert_eq!(out.status.code(), Some(2), "{bad:?}: {}", stderr(&out));
    }
    assert_eq!(hub.events().len(), 1);
}

/// Scenario: 不健康、未登记、正忙的单元不接卡
#[test]
fn an_unhealthy_or_busy_unit_is_refused() {
    let hub = Hub::new();
    hub.unit("m07", false, &[], &["octoscode"]);
    let out = hub.dispatch("m07", "卡", &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("降级") && stderr(&out).contains("disk"),
        "{}",
        stderr(&out)
    );
    let out = hub.dispatch("m99", "卡", &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("未登记"), "{}", stderr(&out));
    assert!(hub.events().is_empty());

    // --skip-health dispatches anyway; the unit then holds a card.
    let out = hub.dispatch("m07", "第一张", &["--skip-health"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let out = hub.dispatch("m07", "第二张", &["--skip-health"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("正忙") && stderr(&out).contains("#1"),
        "{}",
        stderr(&out)
    );
    let out = hub.dispatch("m07", "第二张", &["--skip-health", "--allow-busy"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(hub.events().len(), 2);
}

/// Scenario: 卡上的复验方必须是单元心跳里可用的
#[test]
fn reviewers_the_unit_cannot_run_are_refused() {
    let hub = Hub::new();
    hub.unit(
        "m07",
        true,
        &[
            ("claude", true, false),
            ("codex", true, true),
            ("gemini", false, false),
        ],
        &["octoscode", "kimi"],
    );
    for (review, why) in [
        ("claude", "claude 未登录"),
        ("gemini", "gemini 未安装"),
        ("qwen", "qwen 不在心跳里"),
        ("codex,claude", "claude 未登录"),
    ] {
        let out = hub.dispatch("m07", "卡", &["--impl", "octoscode", "--review", review]);
        assert_eq!(out.status.code(), Some(1), "{review}");
        assert!(stderr(&out).contains(why), "{review}: {}", stderr(&out));
        assert!(stderr(&out).contains("--allow-reviewers"));
    }
    assert!(hub.events().is_empty());
    // A logged-in CLI and a running inner loop are both fine.
    let out = hub.dispatch(
        "m07",
        "卡",
        &["--impl", "octoscode", "--review", "codex,kimi"],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    // The operator named it: dispatched as told.
    let out = hub.dispatch(
        "m07",
        "点名的卡",
        &[
            "--impl",
            "octoscode",
            "--review",
            "claude",
            "--allow-reviewers",
            "--allow-busy",
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
}

/// Scenario: 回测卡不派给原作者
#[test]
fn a_verification_card_does_not_go_back_to_the_author() {
    let hub = Hub::new();
    hub.unit("m07", true, &[], &["octoscode"]);
    hub.unit("m08", true, &[], &["octoscode"]);
    assert_eq!(hub.dispatch("m07", "原卡", &[]).status.code(), Some(0));
    let out = hub.dispatch("m07", "回测", &["--verify-of", "1", "--allow-busy"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("另一台单元"), "{}", stderr(&out));
    let out = hub.dispatch("m08", "回测", &["--verify-of", "9"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("没有 #9"), "{}", stderr(&out));
    let out = hub.dispatch("m08", "回测", &["--verify-of", "1"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let rendered = stdout(&hub.olp(&["board", "render", &hub.log()], ""));
    assert!(rendered.contains("verify-of: #1"), "{rendered}");
}

/// Scenario: 卡上写明不许碰什么,单元在收件箱里看得到
#[test]
fn what_a_card_must_not_touch_reaches_the_unit() {
    let hub = Hub::new();
    hub.unit("m07", true, &[], &["octoscode"]);
    let out = hub.dispatch(
        "m07",
        "改解析器",
        &[
            "--wake",
            "w1:p1",
            "--avoid",
            "src/lexer.rs",
            "--avoid",
            "公开的 API 签名",
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let events = hub.events();
    assert_eq!(
        events[0]["data"]["avoid"],
        serde_json::json!(["src/lexer.rs", "公开的 API 签名"])
    );
    let rendered = stdout(&hub.olp(&["board", "render", &hub.log()], ""));
    assert!(
        rendered.contains("avoid: src/lexer.rs\navoid: 公开的 API 签名\n"),
        "{rendered}"
    );

    // The unit's inbox, through the unit's client.
    let log = hub.log();
    let conf = hub.dir.path().join("unit.conf");
    std::fs::write(
        &conf,
        format!("hub = local\nunit = m07\nstore = log\nlog = {log}\n"),
    )
    .unwrap();
    let out = Command::new(BIN)
        .args(["olp", "remote", "inbox"])
        .env("OLP_UNIT_CONF", &conf)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let inbox: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(
        inbox["items"][0]["avoid"],
        serde_json::json!(["src/lexer.rs", "公开的 API 签名"])
    );
    assert!(inbox["how"].as_str().unwrap().contains("avoid"), "{inbox}");

    // A card without the list says nothing about it.
    let out = hub.dispatch("m07", "另一张", &["--wake", "w1:p2", "--allow-busy"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let out = Command::new(BIN)
        .args(["olp", "remote", "inbox", "w1:p2"])
        .env("OLP_UNIT_CONF", &conf)
        .output()
        .unwrap();
    let inbox: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert!(inbox["items"][0].get("avoid").is_none(), "{inbox}");
    assert!(!inbox["how"].as_str().unwrap().contains("avoid"));
}

/// Scenario: 作废的卡不会被同一个键重新派出
#[test]
fn a_voided_card_is_not_dispatched_again_under_its_key() {
    let hub = Hub::new();
    hub.unit("m07", true, &[], &["octoscode"]);
    let out = hub.dispatch("m07", "修复解析器", &["--wake", "w1:p1"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let out = hub.olp(&["card", "void", "1", "--log", &hub.log(), "窗格没了"], "");
    assert!(out.status.success(), "{}", stderr(&out));

    // The same card again would hash to the same key. Answering "already
    // there" would point at a card nobody will do.
    let again = hub.dispatch("m07", "修复解析器", &["--wake", "w1:p2"]);
    assert_eq!(again.status.code(), Some(1), "{}", stdout(&again));
    assert!(stderr(&again).contains("#1 已作废"), "{}", stderr(&again));
    assert!(stderr(&again).contains("--key"), "{}", stderr(&again));
    assert_eq!(hub.events().len(), 2, "nothing written");

    // Said differently, or under a new key, it is a new card.
    let out = hub.dispatch(
        "m07",
        "修复解析器",
        &["--wake", "w1:p2", "--key", "retry-1"],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let events = hub.events();
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(events[2]["card"], 2);
}

/// Scenario: 带分工的卡告诉被唤醒的 agent 它是单元主持
#[test]
fn a_card_with_roles_tells_the_woken_agent_it_hosts() {
    let hub = Hub::new();
    hub.unit("m07", true, &[("codex", true, true)], &["octoscode"]);
    let conf = hub.dir.path().join("unit.conf");
    std::fs::write(
        &conf,
        format!(
            "hub = local\nunit = m07\nstore = log\nlog = {}\n",
            hub.log()
        ),
    )
    .unwrap();
    let inbox = || -> serde_json::Value {
        let out = Command::new(BIN)
            .args(["olp", "remote", "inbox"])
            .env("OLP_UNIT_CONF", &conf)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        serde_json::from_str(&stdout(&out)).unwrap()
    };

    // A plain card is for the woken agent to do.
    let out = hub.dispatch("m07", "小改动", &["--wake", "w1:p1"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let plain = inbox();
    assert!(plain["items"][0]["next"].get("host").is_none(), "{plain}");
    assert!(!plain["how"].as_str().unwrap().contains("next.host"));

    // One that names an implementer and reviewers is for it to host.
    let out = hub.dispatch(
        "m07",
        "改解析器",
        &[
            "--wake",
            "w1:p1",
            "--impl",
            "octoscode",
            "--review",
            "codex",
            "--allow-busy",
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let both = inbox();
    assert!(both["items"][0]["next"].get("host").is_none(), "{both}");
    let host = both["items"][1]["next"]["host"].as_str().expect("host");
    assert!(host.contains("实现方 octoscode、复验方 codex"), "{host}");
    assert!(host.contains("不要自己实现"), "{host}");
    assert!(host.contains("「模式 unit」"), "{host}");
    assert!(
        host.contains("octoscode olp repo push 2 --verified-by"),
        "{host}"
    );
    assert!(
        both["how"].as_str().unwrap().contains("next.host"),
        "{both}"
    );
}

/// Scenario: 汇总也读事件日志
#[test]
fn the_summary_reads_the_event_log() {
    let hub = Hub::new();
    hub.unit("m07", true, &[("codex", true, true)], &["octoscode"]);
    let roles = [
        "--impl",
        "octoscode",
        "--review",
        "codex",
        "--wake",
        "w1:p1",
    ];
    assert_eq!(hub.dispatch("m07", "第一张", &roles).status.code(), Some(0));
    let log = hub.log();
    let conf = hub.dir.path().join("unit.conf");
    std::fs::write(
        &conf,
        format!("hub = local\nunit = m07\nstore = log\nlog = {log}\n"),
    )
    .unwrap();
    let out = Command::new(BIN)
        .args([
            "olp",
            "remote",
            "progress",
            "1",
            "undelivered",
            "窗格 w1:p1:agent 状态 blocked",
        ])
        .env("OLP_UNIT_CONF", &conf)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));

    let out = hub.olp(
        &["summary", "--board", &log, "--name", "demo", "--json"],
        "",
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let s: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(s["project"], "demo");
    assert_eq!(s["counts"]["inbox"], 1, "{s}");
    assert_eq!(s["cards"][0]["review"], serde_json::json!(["codex"]));
    assert!(
        s["cards"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("送达失败"),
        "{s}"
    );
    assert_eq!(s["units"][0]["state"], "healthy");
    assert_eq!(s["alerts"][0]["card"], 1);
    assert!(
        s["alerts"][0]["alert"]
            .as_str()
            .unwrap()
            .contains("blocked"),
        "{s}"
    );
    let text = stdout(&hub.olp(&["summary", "--board", &log, "--name", "demo"], ""));
    assert!(
        text.contains("#1 [m07] 实现 octoscode / 复验 codex 第一张 — 收件箱"),
        "{text}"
    );
    assert!(text.contains("m07 正常"), "{text}");
}

/// Scenario: auto 自动选最前合格单元并在 Markdown 板上被拒
#[test]
fn auto_dispatch_picks_first_eligible_unit_and_rejects_board_mode() {
    let hub = Hub::new();
    hub.unit("m07", false, &[("codex", true, true)], &["octoscode"]);
    hub.unit("m08", true, &[("codex", true, true)], &["octoscode"]);
    hub.unit("m09", true, &[("codex", true, true)], &["octoscode"]);

    let extra = ["--impl", "octoscode", "--review", "codex", "--json"];
    let first = hub.dispatch("auto", "第一张自动卡", &extra);
    assert_eq!(first.status.code(), Some(0), "{}", stderr(&first));
    let said: serde_json::Value = serde_json::from_str(&stdout(&first)).unwrap();
    assert_eq!(said["number"], 1);
    assert_eq!(said["unit"], "m08");
    assert_eq!(said["created"], true);

    // m08 is now busy, so the next auto dispatch chooses m09.
    let second = hub.dispatch("auto", "第二张自动卡", &extra);
    assert_eq!(second.status.code(), Some(0), "{}", stderr(&second));
    let said: serde_json::Value = serde_json::from_str(&stdout(&second)).unwrap();
    assert_eq!(said["number"], 2);
    assert_eq!(said["unit"], "m09");

    // No eligible units remain: refused with exit 1 and reasons.
    let third = hub.dispatch("auto", "第三张自动卡", &extra);
    assert_eq!(third.status.code(), Some(1), "{}", stdout(&third));
    let err = stderr(&third);
    assert!(
        err.contains("m07") && err.contains("m08") && err.contains("m09"),
        "{err}"
    );
    assert_eq!(hub.events().len(), 2);

    // Markdown board mode rejects `auto` cleanly with exit 2.
    let board = hub.dir.path().join("board.md");
    std::fs::write(&board, "# board\n").unwrap();
    let out = hub.olp(
        &[
            "card",
            "dispatch",
            "auto",
            "--board",
            board.to_str().unwrap(),
            "--title",
            "卡",
        ],
        "正文\n",
    );
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("--log"), "{}", stderr(&out));
}

/// Scenario: 外部派卡策略覆盖选卡、越界回退、样本记录与离线重放
#[test]
fn auto_dispatch_policy_override_fallback_samples_and_replay() {
    let hub = Hub::new();
    hub.unit_with_permission(
        "m07",
        true,
        &[("codex", true, true)],
        &["octoscode"],
        Some("sandboxed"),
    );
    hub.unit_with_permission(
        "m08",
        true,
        &[("codex", true, true)],
        &["octoscode"],
        Some("full"),
    );
    hub.unit_with_permission(
        "m09",
        false,
        &[("codex", true, true)],
        &["octoscode"],
        Some("full"),
    );

    let prefer_full = hub.dir.path().join("prefer-full.py");
    std::fs::write(
        &prefer_full,
        r#"import json, sys
facts = json.load(sys.stdin)
assert facts["title"]
assert "candidates" in facts and len(facts["candidates"]) == 3
for c in facts["candidates"]:
    for k in ("unit", "state", "dispatchable", "kinds", "permission", "reviewers", "open_cards", "missing_reviewers", "eligible"):
        assert k in c, f"missing {k}"
pick = next((c["unit"] for c in facts["candidates"] if c["eligible"] and c["permission"] == "full"), None)
if pick is None:
    pick = next((c["unit"] for c in facts["candidates"] if c["eligible"]), None)
print(json.dumps({"unit": pick, "reason": "prefer full permission"}))
"#,
    )
    .unwrap();

    let samples = hub.dir.path().join("dispatch-samples.jsonl");
    let prefer_cmd = format!("python3 {}", prefer_full.display());
    let first = hub.dispatch(
        "auto",
        "需要 full 权限的卡",
        &[
            "--impl",
            "octoscode",
            "--review",
            "codex",
            "--policy",
            &prefer_cmd,
            "--samples",
            samples.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(first.status.code(), Some(0), "{}", stderr(&first));
    let said: serde_json::Value = serde_json::from_str(&stdout(&first)).unwrap();
    assert_eq!(said["unit"], "m08");
    assert_eq!(said["reason"], "prefer full permission");

    // Ineligible policy choice (`m09` is degraded) falls back to built-in (`m07`).
    let bad_policy = hub.dir.path().join("bad-policy.sh");
    std::fs::write(
        &bad_policy,
        "#!/bin/sh\ncat >/dev/null\necho '{\"unit\":\"m09\",\"reason\":\"degraded\"}'\n",
    )
    .unwrap();
    let bad_cmd = format!("sh {}", bad_policy.display());
    let second = hub.dispatch(
        "auto",
        "回退到内置规则的卡",
        &[
            "--impl",
            "octoscode",
            "--review",
            "codex",
            "--policy",
            &bad_cmd,
            "--samples",
            samples.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(second.status.code(), Some(0), "{}", stderr(&second));
    assert!(
        stderr(&second).contains("改用内置规则") && stderr(&second).contains("m09"),
        "{}",
        stderr(&second)
    );
    let said: serde_json::Value = serde_json::from_str(&stdout(&second)).unwrap();
    assert_eq!(said["unit"], "m07");

    // Verify 2 samples were recorded with expected fields.
    let sample_lines: Vec<serde_json::Value> = std::fs::read_to_string(&samples)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(sample_lines.len(), 2);
    assert_eq!(sample_lines[0]["builtin"]["unit"], "m07");
    assert_eq!(sample_lines[0]["policy"]["unit"], "m08");
    assert_eq!(sample_lines[1]["builtin"]["unit"], "m07");
    assert!(sample_lines[1].get("policy").is_none());
    assert!(
        sample_lines[1]["policy_error"]
            .as_str()
            .unwrap()
            .contains("m09")
    );

    // Offline replay without `--policy`: sample 1 recorded policy m08 != builtin m07 -> exit 1.
    let replay_recorded = hub.olp(
        &[
            "card",
            "dispatch",
            "--replay",
            samples.to_str().unwrap(),
            "--json",
        ],
        "",
    );
    assert_eq!(
        replay_recorded.status.code(),
        Some(1),
        "{}",
        stdout(&replay_recorded)
    );
    let report: serde_json::Value = serde_json::from_str(&stdout(&replay_recorded)).unwrap();
    assert_eq!(
        (report["samples"].as_u64(), report["same"].as_u64()),
        (Some(2), Some(1))
    );
    assert_eq!(report["differing"][0]["line"], 1);

    // Offline replay with a policy that matches built-in -> exit 0.
    let match_builtin = hub.dir.path().join("match-builtin.py");
    std::fs::write(
        &match_builtin,
        r#"import json, sys
facts = json.load(sys.stdin)
eligible = sorted(c["unit"] for c in facts["candidates"] if c["eligible"])
print(json.dumps({"unit": eligible[0] if eligible else None}))
"#,
    )
    .unwrap();
    let match_cmd = format!("python3 {}", match_builtin.display());
    let replay_ok = hub.olp(
        &[
            "card",
            "dispatch",
            "--replay",
            samples.to_str().unwrap(),
            "--policy",
            &match_cmd,
        ],
        "",
    );
    assert_eq!(replay_ok.status.code(), Some(0), "{}", stdout(&replay_ok));
    assert!(stdout(&replay_ok).contains("2 份一致,0 份不同"));

    // Offline replay with `prefer-full.py` -> differs on sample 1 (m07 vs m08) -> exit 1.
    let replay_diff = hub.olp(
        &[
            "card",
            "dispatch",
            "--replay",
            samples.to_str().unwrap(),
            "--policy",
            &prefer_cmd,
        ],
        "",
    );
    assert_eq!(
        replay_diff.status.code(),
        Some(1),
        "{}",
        stdout(&replay_diff)
    );
    assert!(
        stdout(&replay_diff).contains("m07") && stdout(&replay_diff).contains("m08"),
        "{}",
        stdout(&replay_diff)
    );

    // Without `--features relax`, `--policy-crate` is refused with exit 2.
    #[cfg(not(feature = "relax"))]
    {
        let out = hub.dispatch("auto", "卡", &["--policy-crate", "/tmp/no-such-crate"]);
        assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
        assert!(stderr(&out).contains("Relax"), "{}", stderr(&out));
    }
}

/// Scenario: 原样重跑同一条 auto 派卡命令幂等复用原卡,不向第二台单元重复派卡;auto 与 --pane/--wake 互斥
#[test]
fn auto_dispatch_retry_is_idempotent_and_rejects_pane_or_wake() {
    let hub = Hub::new();
    hub.unit("m08", true, &[("codex", true, true)], &["octoscode"]);
    hub.unit("m09", true, &[("codex", true, true)], &["octoscode"]);

    // Pairing `auto` with `--pane` or `--wake` is refused with exit 2 and writes nothing.
    for flag in ["--pane", "--wake"] {
        let out = hub.dispatch("auto", "带窗格的自动卡", &[flag, "w1:p1"]);
        assert_eq!(out.status.code(), Some(2), "{flag}: {}", stderr(&out));
        assert!(
            stderr(&out).contains("--pane") || stderr(&out).contains("--wake"),
            "{}",
            stderr(&out)
        );
    }
    assert!(hub.events().is_empty());

    // First auto dispatch picks m08 and writes #1 under a unit-independent key `dispatch:auto:...`.
    let extra = ["--impl", "octoscode", "--review", "codex", "--json"];
    let first = hub.dispatch("auto", "可重试的自动卡", &extra);
    assert_eq!(first.status.code(), Some(0), "{}", stderr(&first));
    let first_doc: serde_json::Value = serde_json::from_str(&stdout(&first)).unwrap();
    assert_eq!(first_doc["number"], 1);
    assert_eq!(first_doc["unit"], "m08");
    assert_eq!(first_doc["created"], true);
    assert!(
        first_doc["key"]
            .as_str()
            .unwrap()
            .starts_with("dispatch:auto:"),
        "{first_doc}"
    );
    assert_eq!(hub.events().len(), 1);

    // Retrying the exact same command (even though m08 is now busy and m09 is free)
    // must return card #1 on m08 with `created: false` and NOT dispatch a duplicate to m09.
    let retry = hub.dispatch("auto", "可重试的自动卡", &extra);
    assert_eq!(retry.status.code(), Some(0), "{}", stderr(&retry));
    let retry_doc: serde_json::Value = serde_json::from_str(&stdout(&retry)).unwrap();
    assert_eq!(retry_doc["number"], 1);
    assert_eq!(retry_doc["unit"], "m08");
    assert_eq!(retry_doc["created"], false);
    assert_eq!(retry_doc["key"], first_doc["key"]);
    assert_eq!(hub.events().len(), 1);
}

/// Scenario: 派卡 CLI 拒绝将 agy 作为实现方(--impl)或复验方(--review)
#[test]
fn dispatch_rejects_disallowed_agy_impl_and_review() {
    let hub = Hub::new();
    hub.unit("m07", true, &[("codex", true, true)], &["octoscode"]);

    for (unit, extra) in [
        ("m07", &["--impl", "agy", "--review", "codex"][..]),
        ("m07", &["--impl", "antigravity", "--review", "codex"][..]),
        ("m07", &["--review", "agy"][..]),
        ("m07", &["--review", "codex,antigravity-cli"][..]),
        ("auto", &["--impl", "agy", "--review", "codex"][..]),
    ] {
        let out = hub.dispatch(unit, "禁用 agy 派卡测试", extra);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{unit} {extra:?}: {}",
            stderr(&out)
        );
        assert!(
            stderr(&out).contains("禁止将 agy 作为内环或复验方使用"),
            "{unit} {extra:?}: {}",
            stderr(&out)
        );
    }
    assert!(hub.events().is_empty());
}
