//! Cards from the event log. Replaying the events gives the same picture a
//! scan of the Markdown board gives — entries, the verdicts about them,
//! pending questions — with an event's sequence number where the board had
//! a line number, so every command judges both stores by the same rules.
//!
//! Event kinds read here (others are ignored; of `progress`, only the
//! `claimed` and `undelivered` nodes are read):
//!
//! | kind | card | data |
//! |---|---|---|
//! | `dispatched` | N | `title`, `body`, `impl`, `review` (and `unit` on the event) |
//! | `assigned` | N | the event's `unit` is the card's unit from now on |
//! | `ack` | N | `result`: done / wontdo / blocked |
//! | `pushed` | N | the event's `unit` pushed its verified branch |
//! | `accepted`, `returned`, `voided` | N | |
//! | `snoozed` | N | `text`, starting `至 YYYY-MM-DD` |
//! | `archived` | N | a stub left by the Markdown archiver (imports only) |
//! | `asked` | – | `id`, `question`; `answered` / `timed_out`: `id` |

use super::board::{Ack, Entry, Event as BoardEvent, EventKind, Question, Scan};
use super::log::Event;

fn text<'a>(event: &'a Event, field: &str) -> &'a str {
    event.data.get(field).and_then(|v| v.as_str()).unwrap_or("")
}

/// The board picture of a log: `line` everywhere is the event's `seq`.
pub fn scan(events: &[Event]) -> Scan {
    let mut scan = Scan::default();
    for event in events {
        let at = event.seq as usize;
        let Some(card) = event.card else { continue };
        let mut verdict = |kind: EventKind| {
            scan.events
                .entry(card)
                .or_default()
                .push(BoardEvent { line: at, kind });
        };
        match event.kind.as_str() {
            "dispatched" => {
                if let Some(first) = scan.entries.get(&card) {
                    scan.warnings.push(format!(
                        "编号 #{card} 派出了两次(第 {} 条与第 {at} 条事件),以第一次为准",
                        first.line
                    ));
                    continue;
                }
                let review = event
                    .data
                    .get("review")
                    .and_then(|v| v.as_array())
                    .map(|names| {
                        names
                            .iter()
                            .filter_map(|n| n.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let implementer = Some(text(event, "impl")).filter(|s| !s.is_empty());
                scan.entries.insert(
                    card,
                    Entry {
                        title: text(event, "title").to_string(),
                        line: at,
                        unit: event.unit.clone(),
                        implementer: implementer.map(str::to_string),
                        review,
                        ..Entry::default()
                    },
                );
            }
            "archived" => {
                if let Some(entry) = scan.entries.get_mut(&card) {
                    entry.archive_line = Some(at);
                }
            }
            "ack" => {
                let kind = match text(event, "result") {
                    "done" => Ack::Done,
                    "wontdo" => Ack::Wontdo,
                    "blocked" => Ack::Blocked,
                    _ => continue,
                };
                match scan.entries.get_mut(&card) {
                    Some(entry) => entry.acks.push((at, kind)),
                    None => verdict(EventKind::Dangling),
                }
            }
            "accepted" => verdict(EventKind::Accepted),
            "returned" => verdict(EventKind::Returned),
            "voided" => verdict(EventKind::Voided),
            "snoozed" => verdict(EventKind::Snooze(text(event, "text").to_string())),
            "pushed" => verdict(EventKind::Pushed(event.unit.clone().unwrap_or_default())),
            "progress" => match text(event, "node") {
                "claimed" => verdict(EventKind::Claimed),
                "undelivered" => verdict(EventKind::Undelivered),
                _ => {}
            },
            _ => {}
        }
    }
    for (card, events) in &scan.events {
        if !scan.entries.contains_key(card) {
            scan.warnings.push(format!(
                "第 {} 条事件的判词指向 #{card},但没有这张卡",
                events[0].line
            ));
        }
    }
    scan
}

/// The unit card `n` is with now: `None` when there is no such card,
/// `Some(None)` when it was opened without a unit.
pub fn unit_of(events: &[Event], n: u64) -> Option<Option<String>> {
    // A card stays with the unit it was dispatched to: nothing on the log
    // moves one (a card for another unit is a new card).
    events
        .iter()
        .find(|e| e.card == Some(n) && e.kind == "dispatched")
        .map(|e| e.unit.clone())
}

/// What a unit may see: every event about a card that is with it now, and
/// its own events that name no card (its questions). Nothing about any
/// other unit's cards.
pub fn visible_to<'a>(events: &'a [Event], unit: &str) -> Vec<&'a Event> {
    let mut owner: std::collections::BTreeMap<u64, Option<String>> = Default::default();
    for event in events {
        if let Some(n) = event.card {
            owner
                .entry(n)
                .or_insert_with(|| unit_of(events, n).flatten());
        }
    }
    events
        .iter()
        .filter(|event| match event.card {
            Some(n) => owner.get(&n).is_some_and(|o| o.as_deref() == Some(unit)),
            None => event.unit.as_deref() == Some(unit),
        })
        .collect()
}

/// A card dispatched to a unit's pane that the unit has not claimed yet.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Pending {
    pub number: u64,
    pub title: String,
    pub pane: String,
    #[serde(rename = "impl")]
    pub implementer: Option<String>,
    pub review: Vec<String>,
    /// The card's text as dispatched: the inbox is where the unit reads it.
    pub body: String,
    /// What this card must not touch, as the outer loop listed it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub avoid: Vec<String>,
}

/// The unit's delivery inbox: its cards that are not voided and not
/// claimed (no `claimed` progress node) yet, in number order. The
/// log is the delivery — a card is in the inbox from the moment it is
/// written. A card dispatched without a pane has an empty `pane`: no
/// watcher wakes anyone for it, a host who asks for the whole unit sees it.
pub fn pending_for(events: &[Event], unit: &str) -> Vec<Pending> {
    let scan = scan(events);
    let mut out = Vec::new();
    for (number, entry) in &scan.entries {
        if entry.unit.as_deref() != Some(unit) {
            continue;
        }
        let about = || events.iter().filter(|e| e.card == Some(*number));
        let dispatched = about().find(|e| e.kind == "dispatched");
        let pane = dispatched
            .map(|e| text(e, "pane").to_string())
            .unwrap_or_default();
        let closed = about()
            .any(|e| e.kind == "voided" || (e.kind == "progress" && text(e, "node") == "claimed"));
        // No watcher speaks for a card without a pane, so nobody is waiting
        // on its claim: once the unit answered it, it is out of the inbox.
        let answered = pane.is_empty() && about().any(|e| e.kind == "ack");
        if closed || answered {
            continue;
        }
        out.push(Pending {
            number: *number,
            title: entry.title.clone(),
            pane,
            implementer: entry.implementer.clone(),
            review: entry.review.clone(),
            body: dispatched
                .map(|e| text(e, "body").trim().to_string())
                .unwrap_or_default(),
            avoid: dispatched
                .and_then(|e| e.data.get("avoid"))
                .and_then(|v| v.as_array())
                .map(|list| {
                    list.iter()
                        .filter_map(|a| a.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
        });
    }
    out
}

/// A card the unit claimed and still holds: no receipt yet, not voided.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Held {
    pub number: u64,
    pub title: String,
    pub pane: String,
    /// The card's text as dispatched, for a host that has to read it again.
    pub body: String,
    /// The last event about the card, and how long ago it was written.
    pub last_seq: u64,
    pub quiet_seconds: i64,
    /// The outer loop sent the card back and the unit has said nothing
    /// since: what it has to rework, in the outer loop's words.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub returned: Option<Returned>,
}

/// A return the unit has not acted on yet.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Returned {
    pub seq: u64,
    pub text: String,
}

/// Cards that are over: accepted, voided, or otherwise settled.
pub fn settled(events: &[Event], today: chrono::NaiveDate) -> std::collections::BTreeSet<u64> {
    let mut scan = scan(events);
    super::inbox::items(&mut scan, today, |_| true)
        .into_iter()
        .filter(|item| matches!(item.partition, super::inbox::Partition::Settled))
        .map(|item| item.number)
        .collect()
}

/// The cards `unit` took (claimed, or answered and got back) and still
/// owes a receipt for, in number order. The unit's watcher reads this to
/// follow up on a host that stopped half-way, and to say at once that a
/// card came back.
pub fn held_by(events: &[Event], unit: &str, now: chrono::DateTime<chrono::Utc>) -> Vec<Held> {
    let mut scan = scan(events);
    // A snooze runs to a local date, here as in the inbox.
    let today = now.with_timezone(&chrono::Local).date_naive();
    super::inbox::items(&mut scan, today, |e| e.unit.as_deref() == Some(unit))
        .into_iter()
        .filter(|item| matches!(item.partition, super::inbox::Partition::Working))
        .filter_map(|item| {
            let about = || events.iter().filter(|e| e.card == Some(item.number));
            about().find(|e| {
                e.kind == "ack" || (e.kind == "progress" && text(e, "node") == "claimed")
            })?;
            let dispatched = about().find(|e| e.kind == "dispatched")?;
            let last = about().next_back()?;
            let quiet = chrono::DateTime::parse_from_rfc3339(&last.ts)
                .map(|at| (now - at.with_timezone(&chrono::Utc)).num_seconds())
                .unwrap_or(0);
            Some(Held {
                number: item.number,
                title: item.title.clone(),
                pane: text(dispatched, "pane").to_string(),
                body: text(dispatched, "body").trim().to_string(),
                last_seq: last.seq,
                quiet_seconds: quiet,
                // Still the last word on the card: nothing was done about it.
                returned: (last.kind == "returned").then(|| Returned {
                    seq: last.seq,
                    text: text(last, "text").to_string(),
                }),
            })
        })
        .collect()
}

/// Questions asked through `ask_outer` that were neither answered nor
/// timed out, in the order they were first asked.
pub fn pending_questions(events: &[Event]) -> Vec<Question> {
    let mut asked: Vec<Question> = Vec::new();
    let mut closed: Vec<&str> = Vec::new();
    for event in events {
        let id = text(event, "id");
        match event.kind.as_str() {
            "asked" if !id.is_empty() => {
                let record = Question {
                    id: id.to_string(),
                    unit: event.unit.clone(),
                    question: text(event, "question").trim().to_string(),
                    line: event.seq as usize,
                };
                match asked.iter_mut().find(|q| q.id == record.id) {
                    Some(existing) => *existing = record,
                    None => asked.push(record),
                }
            }
            "answered" | "timed_out" => closed.push(id),
            _ => {}
        }
    }
    asked.retain(|q| !closed.contains(&q.id.as_str()));
    asked
}
