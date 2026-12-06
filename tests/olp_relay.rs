#![cfg(unix)]

//! Contract tests for a cluster that is one unit of another (SDD spec:
//! `specs/task-olp-relay.spec.md`): the lower hub splits an upper card into
//! local cards, and delivers them upward as one branch and one answer.
//!
//! Everything is on one machine: the upper hub's log and repository, the
//! lower hub's, a work clone of the lower host and one of the lower unit.
//! Pushes go through `olp repo connect-local`, which stands in for the ssh
//! forced command.

#[path = "support/olp_env.rs"]
mod olp_env;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_octoscode");

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

struct Site {
    dir: tempfile::TempDir,
}

impl Site {
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn text(&self, name: &str) -> String {
        self.path(name).to_string_lossy().into_owned()
    }

    fn cmd(&self, program: &str, cwd: &Path) -> Command {
        let mut cmd = Command::new(program);
        cmd.current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "relay-test")
            .env("GIT_AUTHOR_EMAIL", "relay@example.invalid")
            .env("GIT_COMMITTER_NAME", "relay-test")
            .env("GIT_COMMITTER_EMAIL", "relay@example.invalid")
            .env("HOME", self.dir.path())
            .env_remove("OLP_UNIT");
        cmd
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

    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        let mut cmd = self.cmd("git", cwd);
        cmd.args(args);
        let out = self.run(cmd, "");
        assert!(out.status.success(), "git {args:?}: {}", stderr(&out));
        stdout(&out).trim().to_string()
    }

    /// `octoscode olp …` on the lower hub: its host speaks upward as the
    /// unit `city-b`.
    fn olp_in(&self, cwd: &Path, conf: &str, args: &[&str], stdin: &str) -> Output {
        let mut cmd = self.cmd(BIN, cwd);
        cmd.arg("olp")
            .args(args)
            .env("OLP_UNIT_CONF", self.path(conf))
            .env("OLP_ACTOR_KIND", "human");
        self.run(cmd, stdin)
    }

    fn lower(&self, args: &[&str], stdin: &str) -> Output {
        self.olp_in(&self.path("host"), "city-b.conf", args, stdin)
    }

    fn ok(&self, out: Output) -> String {
        assert!(out.status.success(), "{}\n{}", stderr(&out), stdout(&out));
        stdout(&out)
    }

    /// The lower unit `b1`: an agent's commands in its own work clone.
    fn b1(&self, args: &[&str]) -> Output {
        let mut cmd = self.cmd(BIN, &self.path("b1"));
        cmd.arg("olp")
            .args(args)
            .env("OLP_UNIT_CONF", self.path("b1.conf"))
            .env("OLP_ACTOR_KIND", "agent")
            .env("OLP_ACTOR_AGENT", "octoscode");
        self.run(cmd, "")
    }

    fn events(&self, log: &str) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        let mut files: Vec<PathBuf> = std::fs::read_dir(self.path(log))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
            .collect();
        files.sort();
        for file in files {
            for line in std::fs::read_to_string(file).unwrap().lines() {
                out.push(serde_json::from_str(line).unwrap());
            }
        }
        out
    }

    fn status(&self) -> serde_json::Value {
        let out = self.lower(
            &["relay", "status", "--log", &self.text("low-log"), "--json"],
            "",
        );
        serde_json::from_str(&self.ok(out)).unwrap()
    }

    /// The unit does local card `n`: a commit on `task/<n>`, pushed to the
    /// lower hub, with a usage report and an answer.
    fn b1_does(&self, n: &str, file: &str, tokens: &str) {
        let work = self.path("b1");
        self.git(&work, &["fetch", "-q", "hub"]);
        let branch = format!("task/{n}");
        if self
            .cmd("git", &work)
            .args(["rev-parse", "--verify", "--quiet", &branch])
            .output()
            .unwrap()
            .status
            .success()
        {
            self.git(&work, &["checkout", "-q", &branch]);
        } else {
            self.git(&work, &["checkout", "-q", "-b", &branch, "hub/main"]);
        }
        let mut text = std::fs::read_to_string(work.join(file)).unwrap_or_default();
        text.push_str("line\n");
        std::fs::write(work.join(file), text).unwrap();
        self.git(&work, &["add", file]);
        self.git(&work, &["commit", "-q", "-m", &format!("{branch}: {file}")]);
        self.ok(self.b1(&["repo", "push", n, "--verified-by", "b1-self"]));
        self.ok(self.b1(&["remote", "progress", n, "claimed"]));
        self.ok(self.b1(&["remote", "usage", n, "--in", tokens, "--model", "kimi-k3"]));
        self.ok(self.b1(&["remote", "ack", n, "done", &format!("{file} 已写好")]));
    }

    /// An upper hub with two cards (#2 is city-b's), a lower hub made by
    /// `relay init`, and the two work clones.
    fn new() -> Self {
        let site = Site {
            dir: tempfile::tempdir().unwrap(),
        };
        let root = site.dir.path().to_path_buf();
        for (conf, unit, log) in [
            ("city-b.conf", "city-b", "up-log"),
            ("b1.conf", "b1", "low-log"),
        ] {
            std::fs::write(
                site.path(conf),
                format!(
                    "hub = local\nunit = {unit}\nstore = log\nlog = {}\n{}",
                    site.text(log),
                    // The lower hub is a whole cluster, and says so.
                    if unit == "city-b" {
                        "cluster = city-b\n"
                    } else {
                        ""
                    }
                ),
            )
            .unwrap();
        }
        let dispatch = |log: &str, unit: &str, title: &str| {
            let mut cmd = site.cmd(BIN, &root);
            cmd.args([
                "olp",
                "card",
                "dispatch",
                unit,
                "--log",
                &site.text(log),
                "--title",
                title,
                "--skip-health",
            ]);
            site.ok(site.run(cmd, "正文\n"));
        };
        dispatch("up-log", "m01", "上级的另一张卡");
        dispatch("up-log", "city-b", "给下级集群的卡");
        let mut init = site.cmd(BIN, &root);
        init.args([
            "olp",
            "repo",
            "init",
            &site.text("up.git"),
            "--board",
            &site.text("up-log"),
        ]);
        site.ok(site.run(init, ""));
        // The upper repository: `main`, and an old `task/1` of its own.
        let seed = site.path("seed");
        std::fs::create_dir_all(&seed).unwrap();
        site.git(&seed, &["init", "-q", "-b", "main"]);
        std::fs::write(seed.join("README.md"), "seed\n").unwrap();
        site.git(&seed, &["add", "README.md"]);
        site.git(&seed, &["commit", "-q", "-m", "seed"]);
        site.git(&seed, &["remote", "add", "hub", &site.text("up.git")]);
        site.git(&seed, &["push", "-q", "hub", "main", "main:task/1"]);
        // An empty lower log to point the lower repository at.
        std::fs::create_dir_all(site.path("low-log")).unwrap();
        let mut init = site.cmd(BIN, &root);
        init.args([
            "olp",
            "relay",
            "init",
            &site.text("low.git"),
            "--board",
            &site.text("low-log"),
            "--from",
            &site.text("up.git"),
        ]);
        site.ok(site.run(init, ""));
        // The lower host's work clone: `low` is its own hub's repository,
        // `hub` the upper one, reached as the unit city-b.
        site.git(
            &root,
            &["clone", "-q", "-o", "low", &site.text("low.git"), "host"],
        );
        let mut connect = site.cmd(BIN, &site.path("host"));
        connect.args([
            "olp",
            "repo",
            "connect-local",
            "--unit",
            "city-b",
            "--repo",
            &site.text("up.git"),
        ]);
        site.ok(site.run(connect, ""));
        // The lower unit's work clone.
        site.git(
            &root,
            &["clone", "-q", "-o", "origin", &site.text("low.git"), "b1"],
        );
        let mut connect = site.cmd(BIN, &site.path("b1"));
        connect.args([
            "olp",
            "repo",
            "connect-local",
            "--unit",
            "b1",
            "--repo",
            &site.text("low.git"),
        ]);
        site.ok(site.run(connect, ""));
        site
    }

    fn open(&self, parent: &str, title: &str) -> Output {
        self.lower(
            &[
                "relay",
                "open",
                parent,
                "b1",
                "--log",
                &self.text("low-log"),
                "--title",
                title,
                "--skip-health",
                "--allow-busy",
            ],
            "本地卡的正文\n",
        )
    }

    fn verdict(&self, action: &str, n: &str, why: &str) {
        let log = self.text("low-log");
        self.ok(self.lower(&["card", action, n, "--log", &log, why], ""));
    }
}

/// Scenario: 上级的一张卡拆成两张本地卡,采认后合成上级的一条分支并回执(critical)
#[test]
fn an_upper_card_is_split_delivered_as_one_branch_and_answered() {
    let site = Site::new();
    let low_log = site.text("low-log");
    // The lower repository follows the upper `main` only.
    assert_eq!(
        site.git(
            &site.path("low.git"),
            &["for-each-ref", "--format=%(refname)"]
        ),
        "refs/heads/main"
    );

    site.ok(site.lower(&["remote", "progress", "2", "claimed"], ""));
    assert!(stdout(&site.open("2", "本地卡甲")).contains("已派出 #1 → b1"));
    assert!(stdout(&site.open("2", "本地卡乙")).contains("已派出 #2 → b1"));
    // The same card opened again is the same card; under another upper
    // card it would be another.
    assert!(stdout(&site.open("2", "本地卡乙")).contains("没有重复派卡"));
    // A card of the lower cluster's own is no part of any upper card.
    let mut own = site.cmd(BIN, &site.path("host"));
    own.args([
        "olp",
        "card",
        "dispatch",
        "b1",
        "--log",
        &low_log,
        "--title",
        "下级自己的卡",
        "--skip-health",
        "--allow-busy",
    ]);
    site.ok(site.run(own, "正文\n"));

    let report = site.status();
    let parent = &report["parents"][0];
    assert_eq!(report["parents"].as_array().unwrap().len(), 1);
    assert_eq!(parent["card"], 2);
    assert_eq!(parent["ready"], false);
    assert_eq!(parent["locals"][0]["state"], "sent");
    assert_eq!(parent["locals"].as_array().unwrap().len(), 2);
    let deliver = |extra: &[&str]| {
        let mut args = vec!["relay", "deliver", "2", "--log", &low_log];
        args.extend_from_slice(extra);
        site.lower(&args, "")
    };
    let early = deliver(&["--ack"]);
    assert_eq!(early.status.code(), Some(1), "{}", stderr(&early));
    assert!(
        stderr(&early).contains("还在办:#1、#2"),
        "{}",
        stderr(&early)
    );

    site.b1_does("1", "a.txt", "100");
    site.b1_does("2", "b.txt", "250");
    assert_eq!(
        site.status()["parents"][0]["locals"][0]["state"],
        "answered"
    );
    site.verdict("accept", "1", "甲通过");
    // One accepted, one not: still not ready.
    assert_eq!(deliver(&[]).status.code(), Some(1));
    site.verdict("accept", "2", "乙通过");
    let parent = site.status()["parents"][0].clone();
    assert_eq!(parent["ready"], true, "{parent}");
    assert_eq!(parent["locals"][1]["by"], "octoscode");

    // A dry run says what it would do and does nothing.
    assert!(stdout(&deliver(&["--dry-run", "--ack"])).contains("会交付上级 #2"));
    let out = deliver(&["--ack"]);
    assert!(out.status.success(), "{}\n{}", stderr(&out), stdout(&out));
    assert!(
        stdout(&out).contains("已向上级回执 #2 done"),
        "{}",
        stdout(&out)
    );

    // The upper repository has `task/2` with both cards' work and their
    // commits as they were made, not squashed.
    let up = site.path("up.git");
    let files = site.git(&up, &["ls-tree", "--name-only", "task/2"]);
    assert_eq!(files, "README.md\na.txt\nb.txt");
    let log = site.git(&up, &["log", "--format=%s", "main..task/2"]);
    assert!(
        log.contains("task/1: a.txt") && log.contains("task/2: b.txt"),
        "{log}"
    );
    assert!(log.contains("task/2: 合入下级本地卡 #1 本地卡甲"), "{log}");
    // Nothing else of the lower cluster's went up.
    assert_eq!(
        site.git(
            &up,
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"]
        ),
        "main\ntask/1\ntask/2"
    );

    // The upper log: the push, both usage reports, and one answer that
    // says what was done below and by whom.
    let upper = site.events("up-log");
    let of = |kind: &str| -> Vec<&serde_json::Value> {
        upper
            .iter()
            .filter(|e| e["kind"] == kind && e["card"] == 2)
            .collect()
    };
    assert_eq!(of("pushed").len(), 1);
    let usage: Vec<u64> = of("usage")
        .iter()
        .map(|e| e["data"]["input_tokens"].as_u64().unwrap())
        .collect();
    assert_eq!(usage, [100, 250]);
    assert_eq!(of("usage")[0]["data"]["model"], "kimi-k3");
    let acks = of("ack");
    assert_eq!(acks.len(), 1);
    let said = acks[0]["data"]["text"].as_str().unwrap();
    assert!(
        said.contains("2 张本地卡") && said.contains("#1(b1,octoscode 回执) a.txt 已写好"),
        "{said}"
    );
    assert!(said.contains("task/2 @ "), "{said}");
    assert_eq!(acks[0]["unit"], "city-b");
    // What the lower cluster writes upward says which cluster it is; the
    // upper metrics can group by it.
    assert_eq!(acks[0]["who"]["cluster"], "city-b");
    assert_eq!(acks[0]["who"]["kind"], "human");
    let mut metrics = site.cmd(BIN, site.dir.path());
    metrics.args([
        "olp",
        "log",
        "metrics",
        &site.text("up-log"),
        "--by",
        "cluster",
        "--json",
    ]);
    let report: serde_json::Value = serde_json::from_str(&site.ok(site.run(metrics, ""))).unwrap();
    let groups = report["groups"].as_object().unwrap();
    assert!(
        groups.contains_key("city-b") && groups.contains_key("-"),
        "{report}"
    );

    // The lower log remembers the delivery; the same cards are not
    // delivered twice.
    let relayed: Vec<serde_json::Value> = site
        .events("low-log")
        .into_iter()
        .filter(|e| e["kind"] == "relayed")
        .collect();
    assert_eq!(relayed.len(), 1);
    assert_eq!(relayed[0]["data"]["parent"]["card"], 2);
    assert_eq!(relayed[0]["data"]["cards"], serde_json::json!([1, 2]));
    assert_eq!(relayed[0]["data"]["acked"], true);
    let parent = site.status()["parents"][0].clone();
    assert_eq!(parent["ready"], false);
    assert!(
        parent["reason"].as_str().unwrap().contains("已交付"),
        "{parent}"
    );
    let again = deliver(&["--ack"]);
    assert_eq!(again.status.code(), Some(1));
    assert!(stderr(&again).contains("已交付"), "{}", stderr(&again));

    // The upper cluster sends the card back; the lower host returns local
    // card 1, the unit reworks it, and the watcher delivers on its own.
    let mut back = site.cmd(BIN, site.dir.path());
    back.args([
        "olp",
        "card",
        "return",
        "2",
        "--log",
        &site.text("up-log"),
        "甲还差一行",
    ]);
    site.ok(site.run(back, ""));
    site.verdict("return", "1", "上级要求再加一行");
    let watch = |extra: &[&str]| {
        let mut args = vec!["relay", "watch", "--log", &low_log, "--once"];
        args.extend_from_slice(extra);
        site.lower(&args, "")
    };
    let quiet = watch(&["--auto-ack"]);
    assert!(
        quiet.status.success() && stdout(&quiet).is_empty(),
        "{}",
        stdout(&quiet)
    );
    site.b1_does("1", "a.txt", "40");
    site.verdict("accept", "1", "甲返工通过");
    let out = watch(&["--auto-ack"]);
    assert!(
        stdout(&out).contains("已自动交付上级 #2"),
        "{}\n{}",
        stdout(&out),
        stderr(&out)
    );
    // The upper branch went forward from where it was: no force, and the
    // rework is on it.
    assert_eq!(site.git(&up, &["show", "task/2:a.txt"]), "line\nline");
    let upper = site.events("up-log");
    let acks = upper
        .iter()
        .filter(|e| e["kind"] == "ack" && e["card"] == 2)
        .count();
    assert_eq!(acks, 2);
    let usage: Vec<u64> = upper
        .iter()
        .filter(|e| e["kind"] == "usage" && e["card"] == 2)
        .map(|e| e["data"]["input_tokens"].as_u64().unwrap())
        .collect();
    assert_eq!(usage, [100, 250, 40], "only the new report went up");
    // Nothing left to do: the next round is silent.
    assert!(stdout(&watch(&["--auto-ack"])).is_empty());
}

/// Scenario: 值守在上级卡可以交付时通知一次,本地卡办不了时请主持判断
#[test]
fn the_relay_watcher_tells_the_host_once() {
    let site = Site::new();
    let low_log = site.text("low-log");
    let note = site.path("notes");
    let command = format!(
        "{{ echo \"$OLP_NOTIFY_KIND $OLP_NOTIFY_CARDS\"; cat; }} >> '{}'",
        note.display()
    );
    let watch = || {
        site.ok(site.lower(
            &[
                "relay", "watch", "--log", &low_log, "--once", "--notify", &command,
            ],
            "",
        ))
    };
    let notes = || std::fs::read_to_string(&note).unwrap_or_default();
    // Neither a command nor --auto-ack: nothing to do with what it sees.
    let bare = site.lower(&["relay", "watch", "--log", &low_log, "--once"], "");
    assert_eq!(bare.status.code(), Some(2));

    site.ok(site.open("2", "本地卡甲"));
    site.ok(site.open("2", "本地卡乙"));
    watch();
    assert!(notes().is_empty(), "{}", notes());

    // A local card the unit cannot do: the host decides, told once.
    site.ok(site.b1(&["remote", "ack", "1", "blocked", "缺少权限"]));
    watch();
    watch();
    assert_eq!(notes().matches("held 2").count(), 1, "{}", notes());
    assert!(notes().contains("本地卡 #1 回执了 blocked 或 wontdo"));
    let parent = site.status()["parents"][0].clone();
    assert_eq!(parent["held"], serde_json::json!([1]));

    // The host voids that card; the other is done and accepted: ready,
    // and the voided one does not count.
    site.verdict("void", "1", "不做了");
    site.ok(site.b1(&["remote", "ack", "2", "done", "乙做完"]));
    watch();
    assert!(!notes().contains("ready"), "{}", notes());
    site.verdict("accept", "2", "乙通过");
    watch();
    watch();
    assert_eq!(notes().matches("ready 2").count(), 1, "{}", notes());
    assert!(notes().contains("octoscode olp relay deliver 2 --ack"));
    let parent = site.status()["parents"][0].clone();
    assert_eq!(parent["ready"], true);

    // Without a branch from any local card there is no code to deliver:
    // the answer says so, and nothing is pushed.
    let out = site.lower(&["relay", "deliver", "2", "--log", &low_log, "--ack"], "");
    assert!(out.status.success(), "{}\n{}", stderr(&out), stdout(&out));
    assert!(stdout(&out).contains("不推 task/2"), "{}", stdout(&out));
    let upper = site.events("up-log");
    let ack = upper.iter().find(|e| e["kind"] == "ack").unwrap();
    assert!(
        ack["data"]["text"]
            .as_str()
            .unwrap()
            .contains("没有代码交付")
    );
    assert!(!upper.iter().any(|e| e["kind"] == "pushed"));

    // Usage errors.
    for args in [
        vec![
            "relay", "open", "x", "b1", "--log", &low_log, "--title", "t",
        ],
        vec!["relay", "deliver", "--log", &low_log],
        vec!["relay", "status", "0", "--log", &low_log],
        vec!["relay", "nothing"],
    ] {
        assert_eq!(site.lower(&args, "x\n").status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn relay_deliver_batches_identical_usage_and_retries_without_duplicating() {
    use std::os::unix::fs::PermissionsExt;

    let site = Site::new();
    let low_log = site.text("low-log");
    let ssh_log = site.path("ssh.log");
    let fail_ack = site.path("fail-ack");

    // Route city-b -> upper hub through a fake ssh so we can count exact
    // requests and inject a one-time transient ack failure to test retry.
    let fake_ssh = site.path("fake-ssh");
    let script = format!(
        "#!/bin/sh\nwhile [ \"$1\" = -o ]; do shift 2; done\nshift\necho \"$*\" >> '{0}'\ncase \"$*\" in *' ack '*|ack\\ *) if [ -e '{1}' ]; then exit 255; fi ;; esac\nSSH_ORIGINAL_COMMAND=\"$*\" exec '{BIN}' olp remote serve-log --unit city-b --log '{2}'\n",
        ssh_log.display(),
        fail_ack.display(),
        site.text("up-log")
    );
    std::fs::write(&fake_ssh, script).unwrap();
    std::fs::set_permissions(&fake_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        site.path("city-b.conf"),
        "hub = upper-hub\nunit = city-b\nstore = log\ncluster = city-b\n",
    )
    .unwrap();

    site.ok(site.open("2", "相同用量甲"));
    site.ok(site.open("2", "相同用量乙"));
    // Both local cards report IDENTICAL usage values (100 input tokens, kimi-k3).
    site.b1_does("1", "a.txt", "100");
    site.b1_does("2", "b.txt", "100");
    site.verdict("accept", "1", "甲通过");
    site.verdict("accept", "2", "乙通过");

    let run_deliver = || {
        let mut cmd = site.cmd(BIN, &site.path("host"));
        cmd.args(["olp", "relay", "deliver", "2", "--log", &low_log, "--ack"])
            .env("OLP_UNIT_CONF", site.path("city-b.conf"))
            .env("OLP_SSH", &fake_ssh)
            .env("OLP_ACTOR_KIND", "human");
        site.run(cmd, "")
    };

    // First attempt: ack fails transiently (exit 5), usage batch already landed.
    std::fs::write(&fail_ack, "1").unwrap();
    let first = run_deliver();
    assert_eq!(first.status.code(), Some(5), "{}", stderr(&first));

    let calls = std::fs::read_to_string(&ssh_log).unwrap();
    let batch_calls = calls
        .lines()
        .filter(|l| l.contains("usage-batch 2"))
        .count();
    let single_calls = calls.lines().filter(|l| l.contains(" usage 2")).count();
    assert_eq!(batch_calls, 1, "expected 1 usage-batch call:\n{calls}");
    assert_eq!(
        single_calls, 0,
        "expected 0 per-event usage calls:\n{calls}"
    );

    let upper_usage = || -> Vec<serde_json::Value> {
        site.events("up-log")
            .into_iter()
            .filter(|e| e["kind"] == "usage" && e["card"] == 2)
            .collect()
    };
    let u1 = upper_usage();
    assert_eq!(
        u1.len(),
        2,
        "both identical local reports must be recorded: {u1:?}"
    );
    let total: u64 = u1
        .iter()
        .map(|e| e["data"]["input_tokens"].as_u64().unwrap())
        .sum();
    assert_eq!(total, 200);
    assert_ne!(u1[0]["key"], u1[1]["key"]);

    // Retry deliver after ack recovers: succeeds and does NOT duplicate usage.
    std::fs::remove_file(&fail_ack).unwrap();
    let second = run_deliver();
    assert!(
        second.status.success(),
        "{}\n{}",
        stderr(&second),
        stdout(&second)
    );
    let u2 = upper_usage();
    assert_eq!(u2.len(), 2, "retry must not duplicate usage events: {u2:?}");
}

#[test]
fn relay_deliver_usage_batch_falls_back_cleanly_on_older_hub() {
    use std::os::unix::fs::PermissionsExt;

    let site = Site::new();
    let low_log = site.text("low-log");
    let ssh_log = site.path("old-ssh.log");

    // Simulate an older hub that knows neither `usage-batch` nor keyed `usage`.
    let old_ssh = site.path("old-hub-ssh");
    let script = format!(
        "#!/bin/sh\nwhile [ \"$1\" = -o ]; do shift 2; done\nshift\necho \"$*\" >> '{0}'\ncase \"$*\" in *'usage-batch '*|*'usage 2 city-b:'*) echo 'olp-hub: 拒收:这个密钥只能用于 ack、progress、usage、question、alert、events 与 inbox' >&2; exit 3;; esac\nSSH_ORIGINAL_COMMAND=\"$*\" exec '{BIN}' olp remote serve-log --unit city-b --log '{1}'\n",
        ssh_log.display(),
        site.text("up-log")
    );
    std::fs::write(&old_ssh, script).unwrap();
    std::fs::set_permissions(&old_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        site.path("city-b.conf"),
        "hub = upper-hub\nunit = city-b\nstore = log\ncluster = city-b\n",
    )
    .unwrap();

    site.ok(site.open("2", "旧上级甲"));
    site.ok(site.open("2", "旧上级乙"));
    site.b1_does("1", "a.txt", "100");
    site.b1_does("2", "b.txt", "250");
    site.verdict("accept", "1", "甲通过");
    site.verdict("accept", "2", "乙通过");

    let mut cmd = site.cmd(BIN, &site.path("host"));
    cmd.args(["olp", "relay", "deliver", "2", "--log", &low_log, "--ack"])
        .env("OLP_UNIT_CONF", site.path("city-b.conf"))
        .env("OLP_SSH", &old_ssh)
        .env("OLP_ACTOR_KIND", "human");
    let out = site.run(cmd, "");
    assert!(out.status.success(), "{}\n{}", stderr(&out), stdout(&out));
    assert!(
        stderr(&out).contains("不支持批量或 --key"),
        "expected older-hub fallback note on stderr: {}",
        stderr(&out)
    );

    let calls = std::fs::read_to_string(&ssh_log).unwrap();
    // `send()` retries once without `who=` on a code-3 refusal, so a single
    // refused `send()` produces up to 2 wire attempts. Verify `usage-batch`
    // and keyed `usage` are only probed once (never for the second entry).
    let batch_tries = calls
        .lines()
        .filter(|l| l.contains("usage-batch 2"))
        .count();
    let keyed_entry1 = calls
        .lines()
        .filter(|l| l.contains("usage 2 city-b:usage:2:relay:1:"))
        .count();
    let keyed_entry2 = calls
        .lines()
        .filter(|l| l.contains("usage 2 city-b:usage:2:relay:2:"))
        .count();
    let plain_calls = calls.lines().filter(|l| l.ends_with("usage 2")).count();
    assert!(
        (1..=2).contains(&batch_tries),
        "should try usage-batch once (plus who= retry):\n{calls}"
    );
    assert!(
        (1..=2).contains(&keyed_entry1),
        "should probe keyed usage on first entry:\n{calls}"
    );
    assert_eq!(
        keyed_entry2, 0,
        "must not probe keyed usage again on second entry:\n{calls}"
    );
    assert_eq!(
        plain_calls, 2,
        "should send both entries via plain usage:\n{calls}"
    );

    let tokens: Vec<u64> = site
        .events("up-log")
        .into_iter()
        .filter(|e| e["kind"] == "usage" && e["card"] == 2)
        .map(|e| e["data"]["input_tokens"].as_u64().unwrap())
        .collect();
    assert_eq!(tokens, [100, 250]);
}
