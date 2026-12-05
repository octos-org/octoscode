#![cfg(unix)]

//! Contract tests for who wrote an event (SDD spec:
//! `specs/task-olp-log-who.spec.md`): a person, an agent or a tool is
//! recorded on the event, and `olp log metrics` splits the outer loop's
//! decisions by it.

#[path = "support/olp_env.rs"]
mod olp_env;

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_octoscode");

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

    /// `octoscode olp <args>` with the writer given by `who`.
    fn run(&self, who: &[(&str, &str)], args: &[&str], stdin: &str) -> Output {
        let mut cmd = Command::new(BIN);
        cmd.arg("olp").args(args).env("HOME", self.dir.path());
        for (key, value) in who {
            cmd.env(key, value);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn events(&self) -> Vec<Value> {
        std::fs::read_to_string(PathBuf::from(self.log()).join("events-000001.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn last(&self) -> Value {
        self.events().pop().unwrap()
    }
}

const HUMAN: &[(&str, &str)] = &[("OLP_ACTOR_KIND", "human")];
const CODEX: &[(&str, &str)] = &[
    ("OLP_ACTOR_KIND", "agent"),
    ("OLP_ACTOR_AGENT", "codex"),
    ("OLP_ACTOR_MODEL", "gpt-5.2"),
];
const NOBODY: &[(&str, &str)] = &[("OLP_ACTOR_KIND", "none")];

/// Scenario: 事件记下是人、agent 还是说不清,指标把外环裁决按此分开(critical)
#[test]
fn a_decision_records_who_made_it_and_metrics_split_them() {
    let hub = Hub::new();
    let log = hub.log();
    for title in ["甲", "乙", "丙"] {
        hub.run(
            NOBODY,
            &[
                "card", "open", "--log", &log, "--title", title, "--unit", "m07",
            ],
            "正文\n",
        );
    }
    assert!(hub.last().get("who").is_none(), "{}", hub.last());
    for card in ["1", "2"] {
        hub.run(
            NOBODY,
            &["card", "ack", "--log", &log, card, "done", "证据"],
            "",
        );
    }

    hub.run(HUMAN, &["card", "accept", "--log", &log, "1", "看过了"], "");
    assert_eq!(hub.last()["who"], serde_json::json!({"kind": "human"}));

    hub.run(
        CODEX,
        &["card", "return", "--log", &log, "2", "少一个测试"],
        "",
    );
    assert_eq!(
        hub.last()["who"],
        serde_json::json!({"kind": "agent", "agent": "codex", "model": "gpt-5.2"})
    );

    hub.run(NOBODY, &["card", "void", "--log", &log, "3", "不做了"], "");
    assert!(hub.last().get("who").is_none(), "{}", hub.last());

    // A model is an agent's: a person is not given one.
    hub.run(
        &[("OLP_ACTOR_KIND", "human"), ("OLP_ACTOR_MODEL", "gpt-5.2")],
        &["card", "void", "--log", &log, "2", "改主意"],
        "",
    );
    assert_eq!(hub.last()["who"], serde_json::json!({"kind": "human"}));

    let out = hub.run(NOBODY, &["log", "metrics", &log, "--json"], "");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        report["summary"]["verdicts"],
        serde_json::json!({
            "human": 2, "agent": 1, "tool": 0, "unmarked": 1,
            "agents": {"codex": 1}
        }),
        "{report}"
    );
    let out = hub.run(NOBODY, &["log", "metrics", &log], "");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("外环裁决 4 次:人 2,agent 1(codex 1),工具 0,未标明 1"),
        "{said}"
    );
}

/// Scenario: 说不清的取值不记
#[test]
fn a_kind_that_is_not_one_of_the_three_is_not_recorded() {
    let hub = Hub::new();
    let log = hub.log();
    hub.run(
        &[("OLP_ACTOR_KIND", "root"), ("OLP_ACTOR_AGENT", "codex")],
        &[
            "card", "open", "--log", &log, "--title", "甲", "--unit", "m07",
        ],
        "正文\n",
    );
    assert!(hub.last().get("who").is_none(), "{}", hub.last());
    hub.run(
        &[("OLP_ACTOR_KIND", "agent"), ("OLP_ACTOR_AGENT", "co dex\"")],
        &["card", "void", "--log", &log, "1", "x"],
        "",
    );
    assert_eq!(hub.last()["who"], serde_json::json!({"kind": "agent"}));
}
