//! Who wrote an event: a person, an agent, or a tool running on its own.
//!
//! The `actor` of an event is a signature (`外环(hub)`, `单元(m07)`): it
//! names the seat, not who sat in it. `who` says which it was, so the log
//! can tell a person's decision from an agent's:
//!
//! | `kind` | written by |
//! |---|---|
//! | `human` | a command typed at a terminal, with no agent above it |
//! | `agent` | a command run by an agent (`agent`: claude, codex, kimi, octoscode) |
//! | `tool` | a watcher, a guard or a supervisor of this tool, on its own |
//!
//! It is found from the processes above the command, or given outright:
//! `OLP_ACTOR_KIND` (`human`, `agent`, `tool`, or `none` to record nothing),
//! `OLP_ACTOR_AGENT`, `OLP_ACTOR_MODEL`. The model is never guessed. An
//! event with no `who` is one whose writer could not be told (a script
//! without a terminal, an older version, an imported board).
//!
//! A unit's request to the hub carries it as a first word,
//! `who=<kind>[,<agent>[,<model>]]`; the hub does not look at its own
//! processes for a unit's event.

use std::io::IsTerminal;
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Who {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The lower cluster the writer belongs to, when the unit is a whole
    /// cluster (docs/OLP_FEDERATION.md). Its own word, like the rest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster: Option<String>,
}

const KINDS: [&str; 3] = ["human", "agent", "tool"];
const WORD: &str = "who=";

/// Set when this process writes for someone it was told about (the hub
/// serving a unit), or is itself the tool.
static SPOKEN: Mutex<Option<Option<Who>>> = Mutex::new(None);
static FOUND: OnceLock<Option<Who>> = OnceLock::new();

/// A name or a model as it may appear in the log and on a request line.
fn clean(text: &str) -> Option<String> {
    let text = text.trim();
    let ok = !text.is_empty()
        && text.chars().count() <= 64
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._:/-".contains(c));
    ok.then(|| text.to_string())
}

fn from_env(name: &str) -> Option<String> {
    std::env::var(name).ok().and_then(|v| clean(&v))
}

/// Events this process writes from now on are by `who` (`None`: unknown).
pub fn speak_for(who: Option<Who>) {
    if let Ok(mut spoken) = SPOKEN.lock() {
        *spoken = Some(who);
    }
}

/// This process is a watcher, a guard or a supervisor acting on its own.
pub fn speak_as_tool() {
    speak_for(Some(Who {
        kind: "tool".to_string(),
        agent: None,
        model: None,
        cluster: from_env("OLP_ACTOR_CLUSTER"),
    }));
}

/// Who is writing here, if it can be told.
pub fn here() -> Option<Who> {
    if let Some(spoken) = SPOKEN.lock().ok().and_then(|spoken| spoken.clone()) {
        return spoken;
    }
    FOUND.get_or_init(find).clone()
}

fn find() -> Option<Who> {
    let model = from_env("OLP_ACTOR_MODEL");
    let cluster = from_env("OLP_ACTOR_CLUSTER");
    if let Ok(kind) = std::env::var("OLP_ACTOR_KIND") {
        let kind = kind.trim().to_string();
        return KINDS.contains(&kind.as_str()).then(|| Who {
            agent: from_env("OLP_ACTOR_AGENT").filter(|_| kind == "agent"),
            model: model.filter(|_| kind == "agent"),
            kind,
            cluster,
        });
    }
    // In this crate's own unit tests nothing is looked up: what runs the
    // tests is not who writes the events.
    if cfg!(test) {
        return None;
    }
    if let Some(agent) = agent_above() {
        return Some(Who {
            kind: "agent".to_string(),
            agent: Some(agent),
            model,
            cluster,
        });
    }
    (std::io::stdin().is_terminal() || std::io::stderr().is_terminal()).then(|| Who {
        kind: "human".to_string(),
        agent: None,
        model: None,
        cluster,
    })
}

/// The agent a command line is, if it is one.
fn agent_of(args: &str) -> Option<&'static str> {
    let mut words = args.split_whitespace();
    let base = |word: &str| {
        word.rsplit('/')
            .next()
            .unwrap_or(word)
            .trim_start_matches('-')
            .to_string()
    };
    let mut name = base(words.next()?);
    let mut next = words.next().map(base);
    // An agent started through its interpreter.
    if matches!(name.as_str(), "node" | "bun" | "deno") || name.starts_with("python") {
        name = next.take()?;
        next = words.next().map(base);
    }
    match name.as_str() {
        "claude" => Some("claude"),
        "codex" => Some("codex"),
        // Kimi Code renames its process and drops its arguments.
        name if name.starts_with("kimi") => Some("kimi"),
        // This tool's own commands are not an agent; its TUI is.
        "octoscode" | "octos" => match next.as_deref() {
            Some("olp" | "outer-duty" | "olp-runtime-watch") => None,
            _ => Some("octoscode"),
        },
        _ => None,
    }
}

/// The nearest agent among the processes above this one.
#[cfg(unix)]
fn agent_above() -> Option<String> {
    let mut cmd = std::process::Command::new("ps");
    cmd.args(["-axo", "pid=,ppid=,args="]);
    let limit = super::proc::cmd_limit(std::time::Duration::from_secs(5));
    let opts = super::proc::Options {
        max_output: Some(16 * 1024 * 1024),
        isolate_group: true,
    };
    let ran = super::proc::run_with(cmd, None, limit, opts).ok()?;
    if ran.truncated {
        return None;
    }
    let text = String::from_utf8_lossy(&ran.stdout);
    let table: std::collections::HashMap<u32, (u32, &str)> = text
        .lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let (pid, rest) = line.split_once(char::is_whitespace)?;
            let rest = rest.trim_start();
            let (ppid, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            Some((pid.parse().ok()?, (ppid.parse().ok()?, args.trim())))
        })
        .collect();
    let mut pid = table.get(&std::process::id())?.0;
    for _ in 0..24 {
        let (parent, args) = *table.get(&pid)?;
        if let Some(agent) = agent_of(args) {
            return Some(agent.to_string());
        }
        if parent <= 1 {
            return None;
        }
        pid = parent;
    }
    None
}

#[cfg(not(unix))]
fn agent_above() -> Option<String> {
    None
}

/// The first word of a unit's request, when the writer is known:
/// `who=<kind>[,<agent>[,<model>[,<cluster>]]]`. `cluster` is this unit's
/// own (its conf), for a writer that did not say one.
pub fn word(cluster: Option<&str>) -> Option<String> {
    let who = here()?;
    let cluster = who.cluster.clone().or_else(|| cluster.and_then(clean));
    let fields = [
        who.agent.as_deref(),
        who.model.as_deref(),
        cluster.as_deref(),
    ];
    let last = fields.iter().rposition(Option::is_some);
    let mut word = format!("{WORD}{}", who.kind);
    for field in &fields[..last.map_or(0, |at| at + 1)] {
        word.push(',');
        word.push_str(field.unwrap_or(""));
    }
    Some(word)
}

/// Is this the first word `word()` makes?
pub fn is_word(word: &str) -> bool {
    word.starts_with(WORD)
}

/// What a unit said about its writer. A word that does not parse is no
/// claim at all.
pub fn from_word(word: &str) -> Option<Who> {
    let mut parts = word.strip_prefix(WORD)?.split(',');
    let kind = parts.next()?.to_string();
    if !KINDS.contains(&kind.as_str()) {
        return None;
    }
    let agent = parts.next().and_then(clean);
    let model = parts.next().and_then(clean);
    let cluster = parts.next().and_then(clean);
    if parts.next().is_some() {
        return None;
    }
    Some(Who {
        agent: agent.filter(|_| kind == "agent"),
        model: model.filter(|_| kind == "agent"),
        kind,
        cluster,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_line_is_an_agent_or_not() {
        assert_eq!(agent_of("claude --continue"), Some("claude"));
        assert_eq!(agent_of("node /opt/bin/codex exec"), Some("codex"));
        assert_eq!(agent_of("kimi-code"), Some("kimi"));
        assert_eq!(
            agent_of("/usr/bin/octoscode --profile-id kimi"),
            Some("octoscode")
        );
        assert_eq!(agent_of("octoscode olp outer watch log"), None);
        assert_eq!(agent_of("octoscode outer-duty hold -- claude"), None);
        assert_eq!(agent_of("-zsh"), None);
        assert_eq!(agent_of(""), None);
    }

    #[test]
    fn a_request_word_round_trips_and_a_bad_one_claims_nothing() {
        let who = Who {
            kind: "agent".to_string(),
            agent: Some("codex".to_string()),
            model: Some("gpt-5.2".to_string()),
            cluster: None,
        };
        assert_eq!(from_word("who=agent,codex,gpt-5.2"), Some(who));
        // A person in a lower cluster: the empty fields keep their places.
        assert_eq!(
            from_word("who=human,,,city-b"),
            Some(Who {
                kind: "human".to_string(),
                agent: None,
                model: None,
                cluster: Some("city-b".to_string()),
            })
        );
        assert_eq!(
            from_word("who=human,codex"),
            Some(Who {
                kind: "human".to_string(),
                agent: None,
                model: None,
                cluster: None,
            })
        );
        assert_eq!(from_word("who=root"), None);
        assert_eq!(
            from_word("who=agent,a b"),
            Some(Who {
                kind: "agent".to_string(),
                agent: None,
                model: None,
                cluster: None,
            })
        );
        assert_eq!(from_word("who=agent,a,b,c,d"), None);
        assert_eq!(from_word("ack"), None);
    }
}
