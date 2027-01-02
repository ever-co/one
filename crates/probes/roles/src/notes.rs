//! What a person should read first: the notes a scan attaches to items.
//!
//! A note is a code with data (the words belong to the surface that shows it). Every note here
//! is derived from facts other probes reported, so the refiner is a pure function of the items
//! and the time.

use std::collections::BTreeMap;
use std::sync::Arc;

use ever_one_discovery_api::exposure::{self, Exposure};
use ever_one_discovery_api::inventory::{Item, Level, Note, State, class, rel};
use ever_one_discovery_api::{Refiner, kinds};
use serde_json::Value;

use crate::exposure::Judge;

/// A running container that will not come back after a reboot.
pub const RESTART_NONE: &str = "restart.none";
/// A port reachable beyond the machine.
pub const PORT_PUBLIC: &str = "port.public";
/// A certificate within [`EXPIRING_DAYS`] of its end.
pub const CERTIFICATE_EXPIRING: &str = "certificate.expiring";
/// A certificate past its end.
pub const CERTIFICATE_EXPIRED: &str = "certificate.expired";
/// The program on disk was replaced or removed since the process started.
pub const BINARY_DELETED: &str = "binary.deleted";
/// Started by something the platform can watch but not control.
pub const OBSERVE_ONLY: &str = "manager.observe_only";
/// Some of a stack's containers do not run.
pub const STACK_DEGRADED: &str = "stack.degraded";
/// A container's own health check fails.
pub const HEALTH_FAILING: &str = "health.failing";
/// A database nobody is known to back up.
pub const BACKUP_UNKNOWN: &str = "backup.unknown";

/// A certificate this close to its end is worth a warning.
pub const EXPIRING_DAYS: i64 = 21;

/// Seconds since the Unix epoch, now.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Attaches notes. Built with the system clock, or a fixed one in tests.
#[derive(Clone)]
pub struct Notes {
    clock: Clock,
    judge: Judge,
}

impl std::fmt::Debug for Notes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Notes").finish_non_exhaustive()
    }
}

impl Default for Notes {
    fn default() -> Self {
        Self::new()
    }
}

impl Notes {
    /// Notes by the system clock.
    #[must_use]
    pub fn new() -> Self {
        Self {
            clock: Arc::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |since| {
                        i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
                    })
            }),
            judge: Judge::default(),
        }
    }

    /// Notes as if it were `now` (seconds since the Unix epoch).
    #[must_use]
    pub fn at(now: i64) -> Self {
        Self {
            clock: Arc::new(move || now),
            judge: Judge::default(),
        }
    }

    /// These notes, judging how far a port is reachable with `judge` (the host firewall's
    /// reader, once one is installed).
    #[must_use]
    pub fn judging(mut self, judge: Judge) -> Self {
        self.judge = judge;
        self
    }
}

/// `port.public` for `port`, unless `verdict` proves it unreachable (spec 080: never under-report,
/// so `unknown` keeps it). The note carries the verdict (`exposure`), so a surface says whether
/// anything checked it.
fn port_public(verdict: Exposure, level: Level, port: Value) -> Option<Note> {
    (!verdict.unreachable()).then(|| {
        Note::new(PORT_PUBLIC, level)
            .with("port", port)
            .with(exposure::ATTR, verdict.as_str())
    })
}

/// Seconds since the Unix epoch of an RFC 3339 UTC time (`2027-02-11T09:30:00Z`); fractions and
/// offsets other than `Z` are not read.
#[must_use]
pub fn parse_utc(text: &str) -> Option<i64> {
    let text = text.trim();
    let bytes = text.as_bytes();
    if bytes.len() < 20 || bytes.get(4) != Some(&b'-') || bytes.get(7) != Some(&b'-') {
        return None;
    }
    if !matches!(bytes.get(10), Some(b'T' | b't' | b' ')) || !text.ends_with(['Z', 'z']) {
        return None;
    }
    let number = |from: usize, to: usize| text.get(from..to)?.parse::<i64>().ok();
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    // Days from the civil date (the usual era arithmetic, valid for every Gregorian date).
    let shifted_year = if month <= 2 { year - 1 } else { year };
    let era = shifted_year.div_euclid(400);
    let year_of_era = shifted_year.rem_euclid(400);
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second)
}

fn is_data_role(item: &Item) -> bool {
    item.role
        .as_ref()
        .is_some_and(|role| role.class == class::DATABASE || role.class == class::CACHE)
}

impl Refiner for Notes {
    fn id(&self) -> &'static str {
        "notes"
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one arm per note; splitting hides the list"
    )]
    fn refine(&self, items: &mut Vec<Item>) {
        let now = (self.clock)();
        let index: BTreeMap<String, usize> = items
            .iter()
            .enumerate()
            .map(|(at, item)| (item.key.clone(), at))
            .collect();
        // Notes for other items than the one being read are collected, then applied.
        let mut later: Vec<(String, Note)> = Vec::new();

        for at in 0..items.len() {
            let Some(item) = items.get(at) else { continue };
            let mut own: Vec<Note> = Vec::new();
            match item.kind.as_str() {
                kinds::CONTAINER => {
                    let restart = item.text("restart").unwrap_or("no");
                    if item.state == State::Running && (restart == "no" || restart.is_empty()) {
                        own.push(Note::new(RESTART_NONE, Level::Warning));
                    }
                    if item.text("health") == Some("unhealthy") {
                        own.push(Note::new(HEALTH_FAILING, Level::Warning));
                    }
                    let data = is_data_role(item);
                    for port in item
                        .attrs
                        .get("ports")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        let level = if data { Level::Critical } else { Level::Info };
                        let host = port.get("host").cloned().unwrap_or(Value::Null);
                        own.extend(port_public(self.judge.published(port), level, host));
                    }
                }
                kinds::LISTENER => {
                    let deleted = item
                        .attrs
                        .get("process")
                        .and_then(|process| process.get("exe_deleted"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if deleted {
                        own.push(Note::new(BINARY_DELETED, Level::Warning));
                        for owner in item.linked(rel::OWNED_BY) {
                            later.push((
                                owner.to_owned(),
                                Note::new(BINARY_DELETED, Level::Warning),
                            ));
                        }
                    }
                    let verdict = self.judge.listener(item);
                    if !verdict.unreachable() {
                        let port = item.attrs.get("port").cloned().unwrap_or(Value::Null);
                        let mut data_owner = is_data_role(item);
                        for owner in item.linked(rel::OWNED_BY) {
                            let owner_item = index.get(owner).and_then(|at| items.get(*at));
                            let data = owner_item.is_some_and(is_data_role);
                            data_owner |= data;
                            // A container's own published ports already say it.
                            if owner_item.is_some_and(|owner| owner.kind != kinds::CONTAINER) {
                                let level = if data { Level::Critical } else { Level::Info };
                                later.extend(
                                    port_public(verdict, level, port.clone())
                                        .map(|note| (owner.to_owned(), note)),
                                );
                            }
                        }
                        let level = if data_owner {
                            Level::Critical
                        } else {
                            Level::Info
                        };
                        own.extend(port_public(verdict, level, port));
                    }
                }
                kinds::CERTIFICATE => {
                    if let Some(end) = item.text("not_after").and_then(parse_utc) {
                        let days = (end - now).div_euclid(86_400);
                        if end <= now {
                            own.push(Note::new(CERTIFICATE_EXPIRED, Level::Critical));
                        } else if days <= EXPIRING_DAYS {
                            own.push(
                                Note::new(CERTIFICATE_EXPIRING, Level::Warning).with("days", days),
                            );
                        }
                    }
                }
                kinds::PROCESS => own.push(
                    Note::new(OBSERVE_ONLY, Level::Info)
                        .with("manager", item.text("manager").unwrap_or("unknown")),
                ),
                kinds::STACK => {
                    if item.attrs.get("degraded").and_then(Value::as_bool) == Some(true) {
                        own.push(Note::new(STACK_DEGRADED, Level::Warning));
                    }
                }
                kinds::DATABASE => {
                    // An `unknown` for want of a read is no sign of reach (`exposure::UNREAD`). The
                    // note stands for an `unknown` only: a wider verdict was seen, and keeps its
                    // note.
                    let unread = item.notes.iter().any(|n| n.code == exposure::UNREAD);
                    if let Some(verdict) = item
                        .text(exposure::ATTR)
                        .and_then(Exposure::parse)
                        .filter(|verdict| !(unread && *verdict == Exposure::Unknown))
                    {
                        let port = item.attrs.get("port").cloned().unwrap_or(Value::Null);
                        own.extend(port_public(verdict, Level::Critical, port));
                    }
                    own.push(Note::new(BACKUP_UNKNOWN, Level::Info));
                }
                _ => {}
            }
            if let Some(item) = items.get_mut(at) {
                for note in own {
                    item.note(note);
                }
            }
        }
        for (key, note) in later {
            if let Some(item) = index.get(&key).and_then(|at| items.get_mut(*at)) {
                item.note(note);
            }
        }
        // A site whose certificate is in trouble says so too.
        let troubled: BTreeMap<String, Note> = items
            .iter()
            .filter(|item| item.kind == kinds::CERTIFICATE)
            .filter_map(|item| {
                item.notes
                    .iter()
                    .find(|note| {
                        note.code == CERTIFICATE_EXPIRED || note.code == CERTIFICATE_EXPIRING
                    })
                    .map(|note| (item.key.clone(), note.clone()))
            })
            .collect();
        for site in items.iter_mut().filter(|item| item.kind == kinds::SITE) {
            let notes: Vec<Note> = site
                .linked(rel::SECURED_BY)
                .filter_map(|certificate| troubled.get(certificate).cloned())
                .collect();
            for note in notes {
                site.note(note);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_discovery_api::inventory::{Item, Level, State, rel};
    use ever_one_discovery_api::{Refiner, kinds};
    use serde_json::json;

    use std::sync::Arc;

    use ever_one_discovery_api::exposure::{Admits, FirewallReader, UNREAD};
    use ever_one_discovery_api::inventory::Note;

    use super::{
        BACKUP_UNKNOWN, BINARY_DELETED, CERTIFICATE_EXPIRED, CERTIFICATE_EXPIRING, HEALTH_FAILING,
        Notes, OBSERVE_ONLY, PORT_PUBLIC, RESTART_NONE, STACK_DEGRADED, parse_utc,
    };
    use crate::classify::{Databases, Roles};
    use crate::exposure::Judge;

    fn codes(item: &Item) -> Vec<(&str, Level)> {
        item.notes
            .iter()
            .map(|note| (note.code.as_str(), note.level))
            .collect()
    }

    fn find<'a>(items: &'a [Item], key: &str) -> &'a Item {
        items.iter().find(|item| item.key == key).unwrap()
    }

    #[test]
    fn utc_times() {
        assert_eq!(parse_utc("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_utc("2000-03-01T00:00:00Z"), Some(951_868_800));
        assert_eq!(parse_utc("2027-02-11T09:30:00Z"), Some(1_802_338_200));
        assert_eq!(parse_utc("2024-02-29T23:59:59Z"), Some(1_709_251_199));
        for bad in [
            "",
            "2027-02-11",
            "2027-02-11T09:30:00+01:00",
            "2027-13-01T00:00:00Z",
            "soon",
        ] {
            assert_eq!(parse_utc(bad), None, "{bad}");
        }
    }

    #[test]
    fn notes_follow_the_facts() {
        let now = parse_utc("2026-11-13T12:00:00Z").unwrap();
        let mut items = vec![
            Item::new(kinds::CONTAINER, "db", "db")
                .in_state(State::Running)
                .attr("image", "postgres:16")
                .attr("restart", "no")
                .attr("health", "unhealthy")
                .attr(
                    "ports",
                    json!([{"host_ip": "0.0.0.0", "host": 5432, "container": 5432}]),
                ),
            Item::new(kinds::CONTAINER, "web", "web")
                .in_state(State::Running)
                .attr("image", "acme/web:1")
                .attr("restart", "unless-stopped")
                .attr(
                    "ports",
                    json!([{"host_ip": "127.0.0.1", "host": 3000, "container": 3000}]),
                ),
            Item::new(kinds::UNIT, "redis-server.service", "redis-server")
                .attr("program", "redis-server"),
            Item::new(kinds::LISTENER, "tcp/*:6379", ":6379/tcp")
                .attr("port", 6379)
                .attr("scope", "any")
                .attr(
                    "process",
                    json!({"comm": "redis-server", "exe_deleted": true}),
                )
                .link(rel::OWNED_BY, "unit:redis-server.service"),
            Item::new(kinds::LISTENER, "tcp/127.0.0.1:9000", ":9000/tcp")
                .attr("port", 9000)
                .attr("scope", "loopback"),
            Item::new(kinds::CERTIFICATE, "/etc/ssl/soon.pem", "soon.example")
                .attr("not_after", "2026-11-20T12:00:00Z"),
            Item::new(kinds::CERTIFICATE, "/etc/ssl/old.pem", "old.example")
                .attr("not_after", "2026-11-01T00:00:00Z"),
            Item::new(kinds::CERTIFICATE, "/etc/ssl/fine.pem", "fine.example")
                .attr("not_after", "2027-06-01T00:00:00Z"),
            Item::new(kinds::SITE, "nginx/soon.example/443", "soon.example")
                .link(rel::SECURED_BY, "certificate:/etc/ssl/soon.pem"),
            Item::new(kinds::PROCESS, "pm2/deploy/worker", "worker").attr("manager", "pm2"),
            Item::new(kinds::STACK, "shop", "shop").attr("degraded", true),
        ];
        Roles.refine(&mut items);
        Databases::default().refine(&mut items);
        Notes::at(now).refine(&mut items);

        assert_eq!(
            codes(find(&items, "container:db")),
            [
                (RESTART_NONE, Level::Warning),
                (HEALTH_FAILING, Level::Warning),
                (PORT_PUBLIC, Level::Critical)
            ]
        );
        assert!(
            codes(find(&items, "container:web")).is_empty(),
            "the control: nothing to say"
        );
        assert_eq!(
            codes(find(&items, "listener:tcp/*:6379")),
            [
                (BINARY_DELETED, Level::Warning),
                (PORT_PUBLIC, Level::Critical)
            ]
        );
        assert_eq!(
            codes(find(&items, "unit:redis-server.service")),
            [
                (BINARY_DELETED, Level::Warning),
                (PORT_PUBLIC, Level::Critical)
            ]
        );
        assert_eq!(
            codes(find(&items, "listener:tcp/127.0.0.1:9000")),
            Vec::<(&str, ever_one_discovery_api::Level)>::new()
        );
        let soon = find(&items, "certificate:/etc/ssl/soon.pem");
        assert_eq!(codes(soon), [(CERTIFICATE_EXPIRING, Level::Warning)]);
        assert_eq!(soon.notes[0].data["days"], 7);
        assert_eq!(
            codes(find(&items, "certificate:/etc/ssl/old.pem")),
            [(CERTIFICATE_EXPIRED, Level::Critical)]
        );
        assert_eq!(
            codes(find(&items, "certificate:/etc/ssl/fine.pem")),
            Vec::<(&str, ever_one_discovery_api::Level)>::new()
        );
        assert_eq!(
            codes(find(&items, "site:nginx/soon.example/443")),
            [(CERTIFICATE_EXPIRING, Level::Warning)]
        );
        assert_eq!(
            codes(find(&items, "process:pm2/deploy/worker")),
            [(OBSERVE_ONLY, Level::Info)]
        );
        assert_eq!(
            codes(find(&items, "stack:shop")),
            [(STACK_DEGRADED, Level::Warning)]
        );
        assert_eq!(
            codes(find(&items, "database:postgres/container:db")),
            [
                (PORT_PUBLIC, Level::Critical),
                (BACKUP_UNKNOWN, Level::Info)
            ]
        );

        // A second run adds no note twice.
        let before = items.clone();
        Notes::at(now).refine(&mut items);
        assert_eq!(items, before);
    }

    /// A firewall that lets nobody in.
    #[derive(Debug)]
    struct Drops;

    impl FirewallReader for Drops {
        fn admits(
            &self,
            _proto: &str,
            _bind: Option<std::net::IpAddr>,
            _port: u16,
            _published: bool,
        ) -> Option<Admits> {
            Some(Admits::Nobody)
        }
    }

    /// The verdict of each `port.public` a scan writes: kept, with the verdict it carries.
    fn public_ports(item: &Item) -> Vec<(String, String)> {
        item.notes
            .iter()
            .filter(|n| n.code == PORT_PUBLIC)
            .map(|n| {
                (
                    n.data["port"].to_string(),
                    n.data["exposure"].as_str().unwrap_or("").to_owned(),
                )
            })
            .collect()
    }

    /// Spec 080: `port.public` is dropped only where the verdict proves the port unreachable
    /// (`local`, `private`, `filtered`, `restricted`); `unknown` keeps it at today's severity, and
    /// every one carries its verdict.
    #[test]
    fn port_public_follows_the_verdict_and_unknown_keeps_it() {
        let now = parse_utc("2026-11-30T12:00:00Z").unwrap();
        let items = || {
            vec![
                // An item carries one note per code: the first port that keeps it names it.
                Item::new(kinds::CONTAINER, "db", "db")
                    .in_state(State::Running)
                    .attr("image", "postgres:16")
                    .attr("restart", "always")
                    .attr(
                        "ports",
                        json!([
                            {"host_ip": "127.0.0.1", "host": 6000, "container": 6000, "proto": "tcp"},
                            {"host_ip": "10.0.0.5", "host": 7000, "container": 7000, "proto": "tcp"},
                            {"host_ip": "203.0.113.9", "host": 8000, "container": 8000, "proto": "tcp"}
                        ]),
                    ),
                Item::new(kinds::CONTAINER, "db2", "db2")
                    .in_state(State::Running)
                    .attr("image", "postgres:16")
                    .attr("restart", "always")
                    .attr(
                        "ports",
                        json!([{"host_ip": "0.0.0.0", "host": 5432, "container": 5432, "proto": "tcp"}]),
                    ),
                Item::new(kinds::LISTENER, "tcp/*:9000", ":9000/tcp")
                    .attr("port", 9000)
                    .attr("scope", "any"),
                Item::new(kinds::LISTENER, "tcp/10.0.0.5:9001", ":9001/tcp")
                    .attr("port", 9001)
                    .attr("scope", "private"),
                Item::new(kinds::LISTENER, "tcp/*:9002", ":9002/tcp")
                    .attr("port", 9002)
                    .attr("scope", "any")
                    .attr("exposure", "restricted"),
                Item::new(kinds::LISTENER, "tcp/*:9003", ":9003/tcp")
                    .attr("port", 9003)
                    .attr("scope", "any")
                    .attr("exposure", "filtered"),
                Item::new(kinds::LISTENER, "tcp/*:9004", ":9004/tcp")
                    .attr("port", 9004)
                    .attr("scope", "any")
                    .attr("exposure", "public"),
                // No scope and no verdict (an inventory no host probe of ours wrote).
                Item::new(kinds::LISTENER, "tcp/9005", ":9005/tcp").attr("port", 9005),
                Item::new(kinds::DATABASE, "postgres/k8s:a", "a")
                    .attr("port", 5432)
                    .attr("exposure", "unknown"),
                Item::new(kinds::DATABASE, "postgres/k8s:b", "b")
                    .attr("port", 5432)
                    .attr("exposure", "restricted"),
                Item::new(kinds::DATABASE, "postgres/k8s:c", "c")
                    .attr("port", 5432)
                    .attr("exposure", "private"),
                Item::new(kinds::DATABASE, "postgres/k8s:d", "d")
                    .attr("port", 5432)
                    .attr("exposure", "public"),
                // Unknown only because the cluster's Services could not be read.
                {
                    let mut unread = Item::new(kinds::DATABASE, "postgres/k8s:e", "e")
                        .attr("port", 5432)
                        .attr("exposure", "unknown");
                    unread.note(Note::new(UNREAD, Level::Info));
                    unread
                },
                // A verdict wider than `unknown` beside the info note: the note stands for an
                // `unknown` only.
                {
                    let mut seen = Item::new(kinds::DATABASE, "postgres/k8s:f", "f")
                        .attr("port", 5432)
                        .attr("exposure", "public");
                    seen.note(Note::new(UNREAD, Level::Info));
                    seen
                },
            ]
        };
        let mut found = items();
        Roles.refine(&mut found);
        Notes::at(now).refine(&mut found);
        let unknown = |port: &str| (port.to_owned(), "unknown".to_owned());
        // Loopback and private addresses are proof; a public address and a wildcard are not
        // checked: kept, `unknown`, at today's severity (a database's port is critical).
        assert_eq!(
            public_ports(find(&found, "container:db")),
            [unknown("8000")]
        );
        assert_eq!(
            public_ports(find(&found, "container:db2")),
            [unknown("5432")]
        );
        for db in ["container:db", "container:db2"] {
            assert!(
                codes(find(&found, db)).contains(&(PORT_PUBLIC, Level::Critical)),
                "{db}"
            );
        }
        assert_eq!(
            public_ports(find(&found, "listener:tcp/*:9000")),
            [unknown("9000")]
        );
        for proven in [
            "listener:tcp/10.0.0.5:9001",
            "listener:tcp/*:9002",
            "listener:tcp/*:9003",
        ] {
            assert!(public_ports(find(&found, proven)).is_empty(), "{proven}");
        }
        assert_eq!(
            public_ports(find(&found, "listener:tcp/*:9004")),
            [("9004".to_owned(), "public".to_owned())]
        );
        // A listener whose scope nobody wrote proves nothing either: `unknown`, kept. Develop
        // wrote no note for it (it asked the scope alone).
        assert_eq!(
            public_ports(find(&found, "listener:tcp/9005")),
            [unknown("9005")]
        );
        assert_eq!(
            public_ports(find(&found, "database:postgres/k8s:a")),
            [unknown("5432")]
        );
        for proven in ["database:postgres/k8s:b", "database:postgres/k8s:c"] {
            assert!(public_ports(find(&found, proven)).is_empty(), "{proven}");
        }
        assert_eq!(
            public_ports(find(&found, "database:postgres/k8s:d")),
            [("5432".to_owned(), "public".to_owned())]
        );
        // `unknown` only because the Services could not be read is no sign of reach: no
        // `port.public`, the info note stays.
        let unread = find(&found, "database:postgres/k8s:e");
        assert_eq!(public_ports(unread), Vec::<(String, String)>::new());
        assert!(codes(unread).contains(&(UNREAD, Level::Info)));
        // A public load balancer seen in a read that was not whole keeps the database `public`, and
        // its critical note stays whatever else was not read.
        assert_eq!(
            public_ports(find(&found, "database:postgres/k8s:f")),
            [("5432".to_owned(), "public".to_owned())]
        );

        // With a reader that lets nobody in, the binds beyond the machine are proven too.
        let mut read = items();
        Roles.refine(&mut read);
        Notes::at(now)
            .judging(Judge::reading(Arc::new(Drops)))
            .refine(&mut read);
        assert_eq!(
            public_ports(find(&read, "container:db")),
            Vec::<(String, String)>::new()
        );
        assert_eq!(
            public_ports(find(&read, "container:db2")),
            Vec::<(String, String)>::new()
        );
        assert_eq!(
            public_ports(find(&read, "listener:tcp/*:9000")),
            Vec::<(String, String)>::new()
        );
    }
}
