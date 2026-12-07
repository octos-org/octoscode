#![cfg(unix)]

//! Contract tests for the unit's side of the event log (SDD spec:
//! `specs/task-olp-unit-client.spec.md`): `octoscode olp remote ack |
//! progress | mirror` against a hub that keeps an event log.

#[path = "support/olp_env.rs"]
mod olp_env;

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_octoscode");

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A hub log with #1 → m07 and #2 → m08, and a unit configuration.
struct Site {
    dir: tempfile::TempDir,
}

impl Site {
    fn new(conf: &str) -> Self {
        let site = Site {
            dir: tempfile::tempdir().unwrap(),
        };
        for (title, unit) in [("给 m07 的卡", "m07"), ("给 m08 的卡", "m08")] {
            let out = site.hub(
                &[
                    "card",
                    "open",
                    "--log",
                    &site.log(),
                    "--title",
                    title,
                    "--unit",
                    unit,
                ],
                "正文\n",
            );
            assert!(out.status.success(), "{}", stderr(&out));
        }
        let conf = conf
            .replace("{log}", &site.log())
            .replace("{mirror}", site.mirror().to_str().unwrap());
        std::fs::write(site.dir.path().join("unit.conf"), conf).unwrap();
        site
    }

    fn log(&self) -> String {
        self.dir
            .path()
            .join("hub/log")
            .to_string_lossy()
            .into_owned()
    }

    fn mirror(&self) -> PathBuf {
        self.dir.path().join("unit/BOARD.md")
    }

    fn run(&self, mut cmd: Command, stdin: &str) -> Output {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        child.wait_with_output().unwrap()
    }

    fn hub(&self, args: &[&str], stdin: &str) -> Output {
        let mut cmd = Command::new(BIN);
        cmd.arg("olp").args(args);
        self.run(cmd, stdin)
    }

    /// A command typed on the unit.
    fn unit(&self, args: &[&str]) -> Output {
        self.unit_env(args, &[])
    }

    fn unit_env(&self, args: &[&str], envs: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(BIN);
        cmd.args(["olp", "remote"])
            .args(args)
            .env("OLP_UNIT_CONF", self.dir.path().join("unit.conf"))
            .env("HOME", self.dir.path());
        for (key, value) in envs {
            cmd.env(key, value);
        }
        self.run(cmd, "")
    }

    fn events(&self) -> Vec<serde_json::Value> {
        std::fs::read_to_string(PathBuf::from(self.log()).join("events-000001.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// An `ssh` that reaches the hub: it drops ssh's own options and the
    /// host, then runs the forced command with the rest as the request.
    fn fake_ssh(&self, reachable: bool) -> PathBuf {
        let path = self.dir.path().join("fake-ssh");
        let script = if reachable {
            format!(
                "#!/bin/sh\nwhile [ \"$1\" = -o ]; do shift 2; done\necho \"$1\" > '{0}/ssh-host'\nshift\nSSH_ORIGINAL_COMMAND=\"$*\" exec '{BIN}' olp remote serve-log --unit m07 --log '{1}'\n",
                self.dir.path().display(),
                self.log()
            )
        } else {
            "#!/bin/sh\necho 'ssh: connect to host hub-01 port 22: Connection refused' >&2\nexit 255\n".to_string()
        };
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
}

impl Site {
    /// An `ssh` to a hub of an older version: it refuses a request that
    /// starts with a word it does not know.
    fn old_hub_ssh(&self) -> PathBuf {
        let path = self.dir.path().join("old-ssh");
        let script = format!(
            "#!/bin/sh\nwhile [ \"$1\" = -o ]; do shift 2; done\nshift\ncase \"$1\" in who=*|\\'who=*) echo \"$1\" >> '{0}/refused'; echo 'olp-hub: 拒收:这个密钥只能用于 ack、progress、question、alert、events 与 inbox' >&2; exit 3;; esac\nSSH_ORIGINAL_COMMAND=\"$*\" exec '{BIN}' olp remote serve-log --unit m07 --log '{1}'\n",
            self.dir.path().display(),
            self.log()
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
}

/// Scenario: 单元的事件带上是谁写的;hub 不替单元猜,伪造的不记
#[test]
fn a_units_event_says_who_wrote_it() {
    let site = Site::new(LOCAL);
    let kimi = [("OLP_ACTOR_KIND", "agent"), ("OLP_ACTOR_AGENT", "kimi")];
    let out = site.unit_env(&["progress", "1", "claimed"], &kimi);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        site.events().last().unwrap()["who"],
        serde_json::json!({"kind": "agent", "agent": "kimi"})
    );
    let out = site.unit_env(
        &["progress", "1", "review", "1"],
        &[("OLP_ACTOR_KIND", "none")],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(site.events().last().unwrap().get("who").is_none());
    // Straight to the hub's handler, with a word it must not believe.
    let mut cmd = Command::new(BIN);
    cmd.args(["olp", "remote", "serve-log", "--unit", "m07", "--log"])
        .arg(site.log())
        .env("SSH_ORIGINAL_COMMAND", "who=root progress 1 rework 1")
        .env("OLP_ACTOR_KIND", "human");
    let out = site.run(cmd, "");
    assert!(out.status.success(), "{}", stderr(&out));
    let last = site.events().pop().unwrap();
    assert_eq!(last["data"]["node"], "rework");
    assert!(last.get("who").is_none(), "{last}");
    let out = site.unit_env(
        &["ack", "1", "done", "证据"],
        &[("OLP_ACTOR_KIND", "human")],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        site.events().last().unwrap()["who"],
        serde_json::json!({"kind": "human"})
    );
}

/// Scenario: 单元自报一张卡的用量,hub 的指标把它们加起来
#[test]
fn a_unit_reports_what_a_card_cost() {
    let site = Site::new(LOCAL);
    let out = site.unit(&[
        "usage", "1", "--in", "1200", "--out", "300", "--cost", "0.05", "--model", "k3",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let last = site.events().pop().unwrap();
    assert_eq!(last["kind"], "usage");
    assert_eq!(
        last["data"],
        serde_json::json!({"input_tokens": 1200, "output_tokens": 300, "cost_usd": 0.05, "model": "k3"})
    );
    // The same report again is a retry; a different one adds up.
    let before = site.events().len();
    let out = site.unit(&[
        "usage", "1", "--in", "1200", "--out", "300", "--cost", "0.05", "--model", "k3",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(site.events().len(), before);
    assert!(
        site.unit(&["usage", "1", "--seconds", "90"])
            .status
            .success()
    );
    // Not a number, nothing to report, not this unit's card: nothing is written.
    let before = site.events().len();
    assert_eq!(
        site.unit(&["usage", "1", "--in", "many"]).status.code(),
        Some(3)
    );
    assert_eq!(
        site.unit(&["usage", "1", "--model", "k3"]).status.code(),
        Some(3)
    );
    assert_eq!(site.unit(&["usage", "1"]).status.code(), Some(2));
    assert_eq!(
        site.unit(&["usage", "99", "--in", "1"]).status.code(),
        Some(3)
    );
    assert_eq!(site.events().len(), before);
    let mut cmd = Command::new(BIN);
    cmd.args(["olp", "log", "metrics"]).arg(site.log());
    let seen = stdout(&site.run(cmd, ""));
    assert!(
        seen.contains("用量(单元自报,1/")
            && seen.contains("输入 1200 token,输出 300 token,费用 $0.05,耗时 1m30s"),
        "{seen}"
    );
}

/// Scenario: 旧版本的 hub 不认识这个词时,单元照旧写入
#[test]
fn an_older_hub_still_takes_a_units_write() {
    let site = Site::new(OVER_SSH);
    let ssh = site.old_hub_ssh();
    let out = site.unit_env(
        &["progress", "1", "claimed"],
        &[
            ("OLP_SSH", ssh.to_str().unwrap()),
            ("OLP_ACTOR_KIND", "agent"),
            ("OLP_ACTOR_AGENT", "codex"),
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let refused = std::fs::read_to_string(site.dir.path().join("refused")).unwrap();
    assert!(refused.contains("who=agent,codex"), "{refused}");
    let last = site.events().pop().unwrap();
    assert_eq!(last["data"]["node"], "claimed");
    assert!(last.get("who").is_none(), "{last}");
}

const LOCAL: &str = "hub = local\nunit = m07\nstore = log\nlog = {log}\nmirror = {mirror}\n";
const OVER_SSH: &str = "hub = hub-01\nunit = m07\nstore = log\nmirror = {mirror}\n";

/// Scenario: 单元上报进度与回执,重发不重复(critical)
#[test]
fn a_unit_reports_progress_and_acks_once() {
    let site = Site::new(LOCAL);
    for args in [
        vec!["progress", "1", "claimed"],
        vec!["progress", "1", "review", "1"],
        vec!["progress", "1", "rework", "1", "缺", "回归测试"],
        vec!["ack", "1", "done", "commit", "abc,", "测试通过"],
        // A retry after a lost reply.
        vec!["ack", "1", "done", "commit", "abc,", "测试通过"],
        vec!["progress", "1", "claimed"],
    ] {
        let out = site.unit(&args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
    }
    let events = site.events();
    let kinds: Vec<&str> = events[2..]
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["progress", "progress", "progress", "ack"]);
    assert_eq!(events[4]["data"]["text"], "缺 回归测试");
    let ack = &events[5];
    assert_eq!(ack["actor"], "内环(m07)");
    assert_eq!(ack["data"]["text"], "commit abc, 测试通过");
    assert!(
        ack["key"].as_str().unwrap().starts_with("m07:ack:1:"),
        "{ack}"
    );

    // A different ACK is a new event; someone else's card is refused by the hub.
    assert!(
        site.unit(&["ack", "1", "blocked", "又卡住了"])
            .status
            .success()
    );
    assert_eq!(site.events().len(), 7);
    let out = site.unit(&["ack", "2", "done", "不是我的卡"]);
    assert_eq!(out.status.code(), Some(3));
    assert!(stderr(&out).contains("派给的是 m08"), "{}", stderr(&out));
    let out = site.unit(&["progress", "2", "claimed"]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(site.events().len(), 7);

    for args in [
        vec!["ack", "1", "done"],
        vec!["ack", "1"],
        vec!["progress", "1"],
        vec!["progress", "1", "review"],
    ] {
        assert_eq!(site.unit(&args).status.code(), Some(2), "{args:?}");
    }
}

/// Scenario: hub 的日志换过或压缩过,本机的事件缓存按 hub 现有的内容重建
#[test]
fn a_cache_about_another_log_is_rebuilt_from_the_hub() {
    let site = Site::new(LOCAL);
    assert!(site.unit(&["progress", "1", "claimed"]).status.success());
    let out = site.unit(&["mirror"]);
    assert!(
        stdout(&out).contains("新增 2 条事件,共 2 条"),
        "{}",
        stdout(&out)
    );
    // The cache is about some other log: same numbers, another time.
    let cache = PathBuf::from(format!("{}.events.jsonl", site.mirror().display()));
    let other = std::fs::read_to_string(&cache)
        .unwrap()
        .replace("\"ts\":\"20", "\"ts\":\"19")
        .replace("给 m07 的卡", "别的日志里的卡");
    std::fs::write(&cache, other).unwrap();
    let out = site.unit(&["mirror"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("已按 hub 现有的内容重建") && stdout(&out).contains("共 2 条"),
        "{}",
        stdout(&out)
    );
    let view = std::fs::read_to_string(site.mirror()).unwrap();
    assert!(
        view.contains("给 m07 的卡") && !view.contains("别的日志里的卡"),
        "{view}"
    );
    // And the next run is incremental again.
    let out = site.unit(&["mirror"]);
    assert!(
        stdout(&out).contains("新增 0 条事件,共 2 条"),
        "{}",
        stdout(&out)
    );

    // The hub archives the card: the cache follows the hub.
    assert!(site.unit(&["ack", "1", "done", "做完了"]).status.success());
    let out = site.hub(&["card", "accept", "--log", &site.log(), "1", "好"], "");
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(site.unit(&["mirror"]).status.success());
    let out = site.hub(
        &[
            "log",
            "compact",
            &site.log(),
            "--keep-days",
            "0",
            "--keep",
            "0",
        ],
        "",
    );
    assert!(
        stdout(&out).contains("已压缩"),
        "{}{}",
        stdout(&out),
        stderr(&out)
    );
    let out = site.unit(&["mirror"]);
    assert!(
        stdout(&out).contains("重建") && stdout(&out).contains("共 0 条"),
        "{}",
        stdout(&out)
    );
}

/// Scenario: 镜像只有本单元的卡,每次只取新增的事件(critical)
#[test]
fn the_mirror_holds_only_this_units_cards_and_grows_incrementally() {
    let site = Site::new(LOCAL);
    assert!(site.unit(&["progress", "1", "claimed"]).status.success());
    let out = site.unit(&["mirror"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("新增 2 条事件,共 2 条"),
        "{}",
        stdout(&out)
    );
    let view = std::fs::read_to_string(site.mirror()).unwrap();
    assert!(
        view.contains("### 1. 给 m07 的卡") && view.contains("只读"),
        "{view}"
    );
    assert!(view.contains("> 单元(m07)·进度(#1): claimed"), "{view}");
    assert!(
        !view.contains("m08"),
        "another unit's card is not mirrored: {view}"
    );

    // Nothing new: nothing fetched, the mirror stays.
    let out = site.unit(&["mirror"]);
    assert!(
        stdout(&out).contains("新增 0 条事件,共 2 条"),
        "{}",
        stdout(&out)
    );

    // The outer loop returns the card; the next sync brings just that.
    assert!(site.unit(&["ack", "1", "done", "做完了"]).status.success());
    let out = site.hub(&["card", "return", "--log", &site.log(), "1", "缺测试"], "");
    assert!(out.status.success(), "{}", stderr(&out));
    let out = site.unit(&["mirror"]);
    assert!(
        stdout(&out).contains("新增 2 条事件,共 4 条"),
        "{}",
        stdout(&out)
    );
    let view = std::fs::read_to_string(site.mirror()).unwrap();
    assert!(view.contains("> 外环(hub)·打回(#1): 缺测试"), "{view}");

    // The Markdown tools read the mirror: returned, so the unit still has it.
    let out = site.hub(
        &["board", "inbox", site.mirror().to_str().unwrap(), "--units"],
        "",
    );
    assert!(
        stdout(&out).contains("m07\t忙\t#1 已打回"),
        "{}",
        stdout(&out)
    );

    let other = site.dir.path().join("elsewhere/view.md");
    let out = site.unit(&["mirror", "--to", other.to_str().unwrap()]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("新增 4 条事件"),
        "a new mirror starts from the beginning"
    );
}

/// Scenario: 经 ssh 的请求原样到达 hub;连不上时退出码 75,重跑不重复
#[test]
fn requests_travel_over_ssh_and_an_unreachable_hub_is_retryable() {
    let site = Site::new(OVER_SSH);
    let down = site.fake_ssh(false);
    let out = site.unit_env(
        &["ack", "1", "done", "it's", "done; rm -rf /"],
        &[("OLP_SSH", down.to_str().unwrap())],
    );
    assert_eq!(out.status.code(), Some(75), "{}", stderr(&out));
    assert!(stderr(&out).contains("没有连上 hub"), "{}", stderr(&out));
    assert_eq!(
        site.unit_env(&["mirror"], &[("OLP_SSH", down.to_str().unwrap())])
            .status
            .code(),
        Some(75)
    );
    assert_eq!(site.events().len(), 2);

    let up = site.fake_ssh(true);
    let ssh = [("OLP_SSH", up.to_str().unwrap())];
    for _ in 0..2 {
        let out = site.unit_env(&["ack", "1", "done", "it's", "done; rm -rf /"], &ssh);
        assert!(out.status.success(), "{}", stderr(&out));
    }
    assert_eq!(
        std::fs::read_to_string(site.dir.path().join("ssh-host"))
            .unwrap()
            .trim(),
        "hub-01"
    );
    let events = site.events();
    assert_eq!(events.len(), 3, "the retry was recorded once");
    assert_eq!(events[2]["data"]["text"], "it's done; rm -rf /");
    assert!(
        site.unit_env(&["progress", "1", "review", "2"], &ssh)
            .status
            .success()
    );
    let out = site.unit_env(&["mirror"], &ssh);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        std::fs::read_to_string(site.mirror())
            .unwrap()
            .contains("进度(#1): review r2")
    );
}

/// Scenario: hub 还在用 Markdown 黑板的单元,命令照旧走原通道
#[test]
fn a_unit_on_a_markdown_hub_keeps_the_old_channel() {
    let site = Site::new("hub = local\nunit = m07\n");
    let board = site.dir.path().join("board.md");
    std::fs::write(&board, "# 板\n\n### 1. 旧卡\nunit: m07\n").unwrap();
    let out = site.unit_env(
        &["ack", "1", "done", "走旧通道"],
        &[("OLP_BOARD", board.to_str().unwrap())],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let text = std::fs::read_to_string(&board).unwrap();
    assert!(
        text.contains("> 内环(m07)·#1 ACK(done): 走旧通道"),
        "{text}"
    );
    assert_eq!(site.events().len(), 2, "the event log was not touched");
    // Progress needs the event log, and says so.
    let out = site.unit(&["progress", "1", "claimed"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("store = log"), "{}", stderr(&out));
}

/// Scenario: 连上以后卡住的 ssh 到时限就结束,算没有连上
#[test]
fn a_connection_that_stalls_ends_at_the_deadline() {
    let site = Site::new(OVER_SSH);
    // An ssh that connects and then says nothing for a long time.
    let stuck = site.dir.path().join("stuck-ssh");
    std::fs::write(&stuck, "#!/bin/sh\nexec sleep 300\n").unwrap();
    std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o755)).unwrap();
    let envs = [
        ("OLP_SSH", stuck.to_str().unwrap()),
        ("OLP_SSH_TIMEOUT", "1"),
    ];
    let started = std::time::Instant::now();
    let out = site.unit_env(&["ack", "1", "done", "测试通过"], &envs);
    assert_eq!(out.status.code(), Some(75), "{}", stderr(&out));
    assert!(stderr(&out).contains("没有连上 hub"), "{}", stderr(&out));
    assert_eq!(site.unit_env(&["mirror"], &envs).status.code(), Some(75));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(60),
        "both ended at their deadline, not at the ssh's own end"
    );
    assert_eq!(site.events().len(), 2, "nothing was recorded");
}

#[test]
fn usage_with_distinct_keys_records_identical_values_and_retries_idempotently() {
    let site = Site::new(LOCAL);
    let before = site.events().len();
    let out1 = site.unit(&[
        "usage", "1", "--key", "k1", "--in", "500", "--out", "100", "--cost", "0.02",
    ]);
    assert!(out1.status.success(), "{}", stderr(&out1));
    // Repeating --key k1 is idempotent: still 1 event.
    let out1_again = site.unit(&[
        "usage", "1", "--key", "k1", "--in", "500", "--out", "100", "--cost", "0.02",
    ]);
    assert!(out1_again.status.success(), "{}", stderr(&out1_again));
    assert_eq!(site.events().len(), before + 1);
    // Identical values under a different key k2 record a second separate event.
    let out2 = site.unit(&[
        "usage", "1", "--key", "k2", "--in", "500", "--out", "100", "--cost", "0.02",
    ]);
    assert!(out2.status.success(), "{}", stderr(&out2));
    assert_eq!(site.events().len(), before + 2);
    // Already-prefixed key passes through unchanged.
    let out3 = site.unit(&["usage", "1", "--key", "m07:custom:k3", "--in", "500"]);
    assert!(out3.status.success(), "{}", stderr(&out3));
    let events = site.events();
    assert_eq!(events.len(), before + 3);
    assert_eq!(events[before]["key"], "m07:usage:1:k1");
    assert_eq!(events[before + 1]["key"], "m07:usage:1:k2");
    assert_eq!(events[before + 2]["key"], "m07:custom:k3");
    // Bad key characters are rejected cleanly.
    assert_eq!(
        site.unit(&["usage", "1", "--key", "bad!key", "--in", "1"])
            .status
            .code(),
        Some(2)
    );
}

#[test]
fn usage_with_key_falls_back_against_older_hub() {
    let site = Site::new(OVER_SSH);
    let old_ssh = site.dir.path().join("old-usage-ssh");
    let script = format!(
        "#!/bin/sh\nwhile [ \"$1\" = -o ]; do shift 2; done\nshift\ncase \"$*\" in *'usage 1 m07:'*) echo \"$*\" >> '{0}/refused-usage'; echo 'olp-hub: 拒收:这个密钥只能用于 ack、progress、usage、question、alert、events 与 inbox' >&2; exit 3;; esac\nSSH_ORIGINAL_COMMAND=\"$*\" exec '{BIN}' olp remote serve-log --unit m07 --log '{1}'\n",
        site.dir.path().display(),
        site.log()
    );
    std::fs::write(&old_ssh, script).unwrap();
    std::fs::set_permissions(&old_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let before = site.events().len();
    let out = site.unit_env(
        &["usage", "1", "--key", "k1", "--in", "42"],
        &[("OLP_SSH", old_ssh.to_str().unwrap())],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("不支持 --key"),
        "expected fallback warning on stderr: {}",
        stderr(&out)
    );
    assert!(
        std::fs::read_to_string(site.dir.path().join("refused-usage"))
            .unwrap()
            .contains("m07:usage:1:k1")
    );
    let events = site.events();
    assert_eq!(events.len(), before + 1);
    assert_eq!(events[before]["data"]["input_tokens"], 42);
}

#[test]
fn protocol_reply_exceeding_cap_fails_loudly_instead_of_truncating() {
    let site = Site::new(LOCAL);
    // 64 bytes is smaller than the JSONL `events` reply for card #1.
    let out = site.unit_env(&["mirror"], &[("OLP_PROTOCOL_MAX_BYTES", "64")]);
    assert_eq!(out.status.code(), Some(4), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("超过上限"),
        "expected truncation error on stderr: {}",
        stderr(&out)
    );
    assert!(
        !site.mirror().exists(),
        "mirror must not be written from a truncated reply"
    );
}

#[test]
fn hanging_herdr_does_not_hang_remote_watch() {
    let site = Site::new(LOCAL);
    // Dispatch a card assigned to pane w1:p1 so `watch` actually calls herdr.
    let out = site.hub(
        &[
            "card",
            "open",
            "--log",
            &site.log(),
            "--title",
            "卡住的 herdr 测试",
            "--unit",
            "m07",
            "--pane",
            "w1:p1",
        ],
        "正文\n",
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let called = site.dir.path().join("herdr-called");
    let stuck = site.dir.path().join("stuck-herdr");
    std::fs::write(
        &stuck,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\nexec sleep 30\n",
            called.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o755)).unwrap();
    let started = std::time::Instant::now();
    let out = site.unit_env(
        &["watch", "w1:p1", "--once", "--idle-wait", "1"],
        &[
            ("OLP_HERDR", stuck.to_str().unwrap()),
            ("OLP_CMD_TIMEOUT_MS", "200"),
            (
                "OLP_WATCH_STATE",
                site.dir.path().join("watch.json").to_str().unwrap(),
            ),
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        called.exists(),
        "fake herdr must have been invoked before timing out"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "remote watch hung for {:?}",
        started.elapsed()
    );
}

/// Scenario: `remote ack` 启用 `--fail-on-blocked` / `OLP_FAIL_ON_BLOCKED=1` 时,blocked 写完后返回退出码 10
#[test]
fn remote_ack_fail_on_blocked_exits_ten_after_recording() {
    let site = Site::new(LOCAL);

    // Default behavior: blocked ACK succeeds with exit 0.
    let out = site.unit(&["ack", "1", "blocked", "默认阻塞"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(site.events().last().unwrap()["data"]["result"], "blocked");

    // --fail-on-blocked on blocked: records event on hub and exits 10.
    let before = site.events().len();
    let out = site.unit(&["ack", "--fail-on-blocked", "1", "blocked", "缺少硬件"]);
    assert_eq!(out.status.code(), Some(10), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("已记录 blocked 回执(退出码 10)"),
        "{}",
        stderr(&out)
    );
    let events = site.events();
    assert_eq!(events.len(), before + 1);
    assert_eq!(events.last().unwrap()["kind"], "ack");
    assert_eq!(events.last().unwrap()["data"]["result"], "blocked");
    assert_eq!(events.last().unwrap()["data"]["text"], "缺少硬件");

    // OLP_FAIL_ON_BLOCKED=1 env var has the same effect.
    let before = site.events().len();
    let out = site.unit_env(
        &["ack", "1", "blocked", "环境变量阻塞"],
        &[("OLP_FAIL_ON_BLOCKED", "1")],
    );
    assert_eq!(out.status.code(), Some(10), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("已记录 blocked 回执(退出码 10)"),
        "{}",
        stderr(&out)
    );
    let events = site.events();
    assert_eq!(events.len(), before + 1);
    assert_eq!(events.last().unwrap()["data"]["result"], "blocked");
    assert_eq!(events.last().unwrap()["data"]["text"], "环境变量阻塞");

    // done and wontdo still exit 0 even with flag + env.
    for (res, msg) in [("done", "已通过测试"), ("wontdo", "不在范围")] {
        let out = site.unit_env(
            &["ack", "1", res, msg, "--fail-on-blocked"],
            &[("OLP_FAIL_ON_BLOCKED", "1")],
        );
        assert_eq!(out.status.code(), Some(0), "{res}: {}", stderr(&out));
        assert!(
            !stderr(&out).contains("退出码 10"),
            "non-blocked must not emit blocked exit-10 notice: {}",
            stderr(&out)
        );
    }

    // Hub refusal (someone else's card #2) still exits 3, not 10, and writes nothing.
    let before = site.events().len();
    let out = site.unit(&["ack", "2", "blocked", "别人的卡", "--fail-on-blocked"]);
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    assert_eq!(site.events().len(), before);

    // --fail-on-blocked is rejected on non-ack remote subcommands (exit 2).
    let out = site.unit(&["progress", "1", "claimed", "--fail-on-blocked"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
}

/// Scenario: `remote watch` 拒绝监控或在投递前拒绝向运行 agy 的窗格打字
#[test]
fn remote_watch_refuses_disallowed_agy_pane_at_startup_and_mid_run() {
    let site = Site::new(LOCAL);
    let out = site.hub(
        &[
            "card",
            "open",
            "--log",
            &site.log(),
            "--title",
            "agy 窗格投递拦截测试",
            "--unit",
            "m07",
            "--pane",
            "w1:p9",
        ],
        "正文\n",
    );
    assert!(out.status.success(), "{}", stderr(&out));

    // 1. Startup refusal: pane is already running `agy` -> exit 2, zero prompt/send-text calls.
    let log_startup = site.dir.path().join("herdr-startup.log");
    let herdr_agy = site.dir.path().join("herdr-agy");
    std::fs::write(
        &herdr_agy,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\nif [ \"$1 $2\" = 'agent list' ]; then\n  echo '{{\"result\":{{\"agents\":[{{\"name\":\"ag\",\"agent\":\"agy\",\"agent_status\":\"idle\",\"pane_id\":\"w1:p9\"}}]}}}}'\n  exit 0\nfi\nexit 0\n",
            log_startup.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&herdr_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

    let out = site.unit_env(
        &["watch", "w1:p9", "--once"],
        &[
            ("OLP_HERDR", herdr_agy.to_str().unwrap()),
            (
                "OLP_WATCH_STATE",
                site.dir.path().join("watch-startup.json").to_str().unwrap(),
            ),
        ],
    );
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("禁止将 agy 作为内环使用"),
        "{}",
        stderr(&out)
    );
    let startup_calls = std::fs::read_to_string(&log_startup).unwrap_or_default();
    assert!(!startup_calls.contains("agent prompt"), "{startup_calls}");
    assert!(!startup_calls.contains("pane send-text"), "{startup_calls}");

    // 2. Mid-run switch: pane starts as `codex` (passes startup) then becomes `agy` before `say()`.
    // Must refuse to type into it in both normal and `--typed` modes.
    for (label, extra) in [("normal", &[][..]), ("typed", &["--typed"][..])] {
        let log_mid = site.dir.path().join(format!("herdr-mid-{label}.log"));
        let marker = site.dir.path().join(format!("mid-seen-{label}"));
        let herdr_switch = site.dir.path().join(format!("herdr-switch-{label}"));
        std::fs::write(
            &herdr_switch,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{log}'\nif [ \"$1 $2\" = 'agent list' ]; then\n  if [ ! -e '{marker}' ]; then\n    touch '{marker}'\n    echo '{{\"result\":{{\"agents\":[{{\"name\":\"cx\",\"agent\":\"codex\",\"agent_status\":\"idle\",\"pane_id\":\"w1:p9\"}}]}}}}'\n  else\n    echo '{{\"result\":{{\"agents\":[{{\"name\":\"ag\",\"agent\":\"agy\",\"agent_status\":\"idle\",\"pane_id\":\"w1:p9\"}}]}}}}'\n  fi\n  exit 0\nfi\nif [ \"$1 $2\" = 'agent get' ]; then\n  echo '{{\"result\":{{\"agent\":{{\"agent_status\":\"idle\"}}}}}}'\n  exit 0\nfi\nexit 0\n",
                log = log_mid.display(),
                marker = marker.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&herdr_switch, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut args = vec!["watch", "w1:p9", "--once", "--idle-wait", "1"];
        args.extend_from_slice(extra);
        let out = site.unit_env(
            &args,
            &[
                ("OLP_HERDR", herdr_switch.to_str().unwrap()),
                (
                    "OLP_WATCH_STATE",
                    site.dir
                        .path()
                        .join(format!("watch-mid-{label}.json"))
                        .to_str()
                        .unwrap(),
                ),
            ],
        );
        assert_eq!(out.status.code(), Some(0), "{label}: {}", stderr(&out));
        assert!(
            stderr(&out).contains("拒绝向窗格 w1:p9 (agy) 投递")
                && stderr(&out).contains("禁止将 agy 作为内环使用"),
            "{label}: {}",
            stderr(&out)
        );
        let mid_calls = std::fs::read_to_string(&log_mid).unwrap_or_default();
        assert!(!mid_calls.contains("agent prompt"), "{label}: {mid_calls}");
        assert!(
            !mid_calls.contains("pane send-text"),
            "{label}: {mid_calls}"
        );
    }
}
