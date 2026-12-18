//! Reminders on this computer: a nudge when a recording made here is ready to
//! review, and each working morning what's waiting in Debrief. Debrief is
//! asked every two minutes; what's been shown is kept in reminders.json, so a
//! restart doesn't repeat it.

use anyhow::{anyhow, Result};
use chrono::{DateTime, Duration as Span, Utc};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Deserialize)]
pub struct Reply {
    pub ready: Vec<Ready>,
    pub waiting: Waiting,
    pub today: String,
    #[serde(rename = "digestDue")]
    pub digest_due: bool,
}

#[derive(Debug, Deserialize)]
pub struct Ready {
    pub id: String,
    pub title: String,
    #[serde(rename = "pendingTasks")]
    pub pending_tasks: u32,
}

#[derive(Debug, Deserialize)]
pub struct Waiting {
    /// "2 recordings to review · 5 action items to approve", empty when nothing is.
    pub line: String,
}

/// What's been shown already.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Seen {
    /// The last time Debrief answered; recordings ready after it are new.
    pub since: Option<DateTime<Utc>>,
    /// Recordings already nudged about.
    pub notified: Vec<String>,
    /// The day the morning reminder last came up.
    pub digest_day: Option<String>,
}

impl Seen {
    pub fn load(path: &Path) -> Self {
        std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) {
        if let Ok(b) = serde_json::to_vec(self) {
            let _ = std::fs::write(path, b);
        }
    }
}

/// One reminder for the popup: a heading, a line, and the page Open goes to.
#[derive(Debug, PartialEq)]
pub struct Notice {
    pub heading: String,
    pub message: String,
    pub url: String,
}

fn plural(n: u32, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

/// What to show for this reply, if anything: new recordings first, else the
/// morning reminder once a day. Updates `seen` either way.
pub fn next(reply: &Reply, seen: &mut Seen, server: &str, now: DateTime<Utc>) -> Option<Notice> {
    // A little overlap, so a recording that became ready during the request isn't missed; `notified` stops repeats.
    seen.since = Some(now - Span::minutes(2));
    let new: Vec<&Ready> = reply.ready.iter().filter(|r| !seen.notified.contains(&r.id)).collect();
    if !new.is_empty() {
        seen.notified.extend(new.iter().map(|r| r.id.clone()));
        let keep = seen.notified.len().saturating_sub(200);
        seen.notified.drain(..keep);
        return Some(match new.as_slice() {
            [r] => Notice {
                heading: "Ready to review".into(),
                message: if r.pending_tasks > 0 { format!("{} · {} to approve", r.title, plural(r.pending_tasks, "action item")) } else { r.title.clone() },
                url: format!("{server}/recordings/{}", r.id),
            },
            many => Notice {
                heading: "Ready to review".into(),
                message: format!("{} recordings from this computer", many.len()),
                url: format!("{server}/recordings?show=new"),
            },
        });
    }
    if reply.digest_due && seen.digest_day.as_deref() != Some(reply.today.as_str()) {
        seen.digest_day = Some(reply.today.clone());
        if !reply.waiting.line.is_empty() {
            return Some(Notice { heading: "Waiting in Debrief".into(), message: reply.waiting.line.clone(), url: format!("{server}/") });
        }
    }
    None
}

/// Asks one server what to remind of.
pub fn fetch(server: &str, key: &str, device: &str, since: DateTime<Utc>) -> Result<Reply> {
    let url = format!("{server}/api/recorder/reminders");
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_connect(Some(Duration::from_secs(10))).timeout_global(Some(Duration::from_secs(30))).build().into();
    agent
        .get(&url)
        .query("device", device)
        .query("since", since.to_rfc3339())
        .header("Authorization", &format!("Bearer {}", key.trim()))
        .call()
        .map_err(|e| anyhow!("{url}: {e}"))?
        .body_mut()
        .read_json()
        .map_err(|e| anyhow!("{url}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(ready: &[(&str, u32)], line: &str, due: bool) -> Reply {
        Reply {
            ready: ready.iter().map(|(id, n)| Ready { id: id.to_string(), title: format!("Call {id}"), pending_tasks: *n }).collect(),
            waiting: Waiting { line: line.into() },
            today: "2026-12-18".into(),
            digest_due: due,
        }
    }

    #[test]
    fn each_recording_once_then_the_morning_reminder_once_a_day() {
        let mut seen = Seen::default();
        let now = Utc::now();
        let s = "https://d.example";
        let n = next(&reply(&[("a", 3)], "1 recording to review", true), &mut seen, s, now).unwrap();
        assert_eq!(n.message, "Call a · 3 action items to approve");
        assert_eq!(n.url, "https://d.example/recordings/a");
        // The same recording isn't shown again; the morning reminder comes next, once.
        let n = next(&reply(&[("a", 3)], "1 recording to review", true), &mut seen, s, now).unwrap();
        assert_eq!((n.heading.as_str(), n.url.as_str()), ("Waiting in Debrief", "https://d.example/"));
        assert_eq!(next(&reply(&[("a", 3)], "1 recording to review", true), &mut seen, s, now), None);
        // Several at once are one reminder.
        let n = next(&reply(&[("b", 0), ("c", 1)], "", false), &mut seen, s, now).unwrap();
        assert_eq!(n.url, "https://d.example/recordings?show=new");
        assert_eq!(n.message, "2 recordings from this computer");
    }

    #[test]
    fn nothing_waiting_or_not_yet_morning_shows_nothing() {
        let mut seen = Seen::default();
        assert_eq!(next(&reply(&[], "", true), &mut seen, "s", Utc::now()), None);
        assert_eq!(seen.digest_day.as_deref(), Some("2026-12-18"));
        let mut seen = Seen::default();
        assert_eq!(next(&reply(&[], "2 recordings to review", false), &mut seen, "s", Utc::now()), None);
        assert_eq!(seen.digest_day, None);
    }
}
