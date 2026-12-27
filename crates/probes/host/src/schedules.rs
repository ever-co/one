//! The [`Schedules`] probe: commands the host runs on a schedule (crontabs, the periodic cron
//! directories, and locally made timers of the service manager).

use std::collections::BTreeSet;

use async_trait::async_trait;
use ever_one_discovery_api::inventory::{key_of, rel};
use ever_one_discovery_api::{Host, Item, Probe, Skip, kinds, redact};

use crate::ini;
use crate::text::{MAX_TEXT, clip, fnv1a, found_by, name, stem};

/// The most schedules one scan reports.
pub const MAX_SCHEDULES: usize = 1_000;

/// The length of an item's name, in characters: the start of its command.
const NAME_CHARS: usize = 80;

/// The words that replace the five time fields of a crontab line.
const KEYWORDS: &[&str] = &[
    "@reboot",
    "@yearly",
    "@annually",
    "@monthly",
    "@weekly",
    "@daily",
    "@midnight",
    "@hourly",
];

/// The periodic directories and the schedule each one runs on.
const PERIODIC: &[(&str, &str)] = &[
    ("/etc/cron.hourly", "@hourly"),
    ("/etc/cron.daily", "@daily"),
    ("/etc/cron.weekly", "@weekly"),
    ("/etc/cron.monthly", "@monthly"),
];

/// The user crontab directories (Debian's, then Red Hat's).
const SPOOLS: &[&str] = &["/var/spool/cron/crontabs", "/var/spool/cron"];

/// The `[Timer]` settings that say when a timer fires.
const TRIGGERS: &[&str] = &[
    "OnCalendar",
    "OnActiveSec",
    "OnBootSec",
    "OnStartupSec",
    "OnUnitActiveSec",
    "OnUnitInactiveSec",
];

/// Housekeeping the distribution installs: scripts of these names in the periodic directories,
/// and files of these names in `/etc/cron.d`, are not reported.
pub const HOUSEKEEPING: &[&str] = &[
    "logrotate",
    "man-db",
    "apt-compat",
    "dpkg",
    "0anacron",
    "anacron",
    "apport",
    "popularity-contest",
    "mlocate",
    "plocate",
    "e2scrub_all",
    "update-notifier-common",
    "sysstat",
    "bsdmainutils",
    "apt-xapian-index",
];

/// Scheduled commands (probe id `schedules`), as items of kind [`kinds::SCHEDULE`], all in
/// [`ever_one_discovery_api::State::Unknown`] (files do not say whether the last run worked).
///
/// - **Crontabs:** `/etc/crontab` and `/etc/cron.d/*` in the system format (five time fields or
///   an `@keyword`, the user, the command); user crontabs in `/var/spool/cron/crontabs/<user>`
///   and `/var/spool/cron/<user>` (no user field: the file is named after the user). Comments,
///   blank lines and `NAME=value` lines are skipped; so are `/etc/cron.d` files whose name holds
///   a `.` or a `~` (cron ignores them), [`HOUSEKEEPING`] files, and the `run-parts` lines of
///   `/etc/crontab` that start the periodic directories (their scripts are reported one by one).
///   Item: native name `cron/<file>#<FNV-1a of when, user and the redacted command>`, named after
///   the first 80 characters of the redacted command; attrs `source`, `when`, `user`, `command`
///   (redacted, at most 500 characters), `manager: "cron"`.
/// - **Periodic directories:** each script in `/etc/cron.{hourly,daily,weekly,monthly}/` is one
///   item of the same shape (`when` is `@hourly` …, `user` is `root`, the command is the script's
///   path), except `.placeholder`, names with a `.` or `~` (`run-parts` skips them) and
///   [`HOUSEKEEPING`] scripts.
/// - **Timers:** `*.timer` files in `/etc/systemd/system` only (the ones made on this host).
///   Item: native name `timer/<name>.timer`, named `<name>`; attrs `source`, `when` (the
///   `OnCalendar=`, `OnActiveSec=`, `OnBootSec=`, `OnStartupSec=`, `OnUnitActiveSec=` and
///   `OnUnitInactiveSec=` settings as `key=value`, joined with `; `), `unit` (`Unit=`, else the
///   timer's name with `.service`), `manager: "timer"`; a [`rel::STARTS`] link to that unit.
/// - **Bounds:** at most [`MAX_SCHEDULES`] items, 2,000 entries per directory.
#[derive(Debug, Clone, Copy, Default)]
pub struct Schedules;

/// One line of a crontab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CronLine {
    /// The five time fields joined with one space, or the `@keyword`.
    pub(crate) when: String,
    /// The user field of a system crontab.
    pub(crate) user: Option<String>,
    /// The command, as written.
    pub(crate) command: String,
}

/// The lines of the crontab `text`; `system` for the format with a user field.
pub(crate) fn parse_crontab(text: &str, system: bool) -> Vec<CronLine> {
    text.lines()
        .filter_map(|line| cron_line(line.trim(), system))
        .collect()
}

fn cron_line(line: &str, system: bool) -> Option<CronLine> {
    if line.is_empty() || line.starts_with('#') || environment(line) {
        return None;
    }
    let (first, mut rest) = word(line)?;
    let when = if first.starts_with('@') {
        KEYWORDS.contains(&first).then(|| first.to_owned())?
    } else {
        let mut fields = vec![first];
        for _ in 0..4 {
            let (field, after) = word(rest)?;
            fields.push(field);
            rest = after;
        }
        let valid = fields.iter().all(|field| {
            field
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '*' | '/' | ',' | '-'))
        });
        valid.then(|| fields.join(" "))?
    };
    let user = if system {
        let (user, after) = word(rest)?;
        rest = after;
        Some(user.to_owned())
    } else {
        None
    };
    let command = rest.trim();
    (!command.is_empty()).then(|| CronLine {
        when,
        user,
        command: command.to_owned(),
    })
}

/// Whether a crontab line sets a variable (`NAME=value`, `NAME = "value"`).
fn environment(line: &str) -> bool {
    line.split_once('=').is_some_and(|(name, _)| {
        let name = name.trim();
        let mut chars = name.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// The first whitespace-separated word of `text` and what follows it.
fn word(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    if text.is_empty() {
        return None;
    }
    Some(text.split_at(text.find(char::is_whitespace).unwrap_or(text.len())))
}

/// What a timer unit file says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Timer {
    /// The triggers, as `key=value`, in order.
    pub(crate) when: Vec<String>,
    /// `Unit=`.
    pub(crate) unit: Option<String>,
}

/// The triggers and the unit of the timer file `text`. An empty trigger assignment resets the
/// triggers before it, as the service manager does.
pub(crate) fn parse_timer(text: &str) -> Timer {
    let mut timer = Timer::default();
    for entry in ini::parse(text) {
        if entry.section != "Timer" {
            continue;
        }
        if entry.key == "Unit" {
            timer.unit = (!entry.value.is_empty()).then_some(entry.value);
        } else if TRIGGERS.contains(&entry.key.as_str()) {
            if entry.value.is_empty() {
                timer.when.clear();
            } else {
                timer.when.push(format!("{}={}", entry.key, entry.value));
            }
        }
    }
    timer
}

/// The items one scan builds, with their keys, up to [`MAX_SCHEDULES`].
#[derive(Default)]
struct Found {
    keys: BTreeSet<String>,
    items: Vec<Item>,
}

impl Found {
    fn full(&self) -> bool {
        self.items.len() >= MAX_SCHEDULES
    }

    fn push(&mut self, item: Item) {
        if !self.full() && self.keys.insert(item.key.clone()) {
            self.items.push(item);
        }
    }

    /// One item per line of the crontab at `source`.
    fn crontab(&mut self, host: &Host, source: &str, owner: Option<&str>) {
        let Some(text) = host.read(source) else {
            return;
        };
        for line in parse_crontab(&text, owner.is_none()) {
            if source == "/etc/crontab" && starts_periodic(&line.command) {
                continue;
            }
            let user = owner.or(line.user.as_deref()).unwrap_or_default();
            self.push(cron_item(source, &line.when, user, &line.command));
        }
    }
}

/// Whether a command is the `run-parts` call that starts a periodic directory.
fn starts_periodic(command: &str) -> bool {
    command.contains("run-parts") && command.contains("/etc/cron.")
}

/// Whether cron and `run-parts` would skip a file of this name.
fn ignored_name(name: &str) -> bool {
    name.contains('.') || name.contains('~') || HOUSEKEEPING.contains(&name)
}

/// The item of one crontab line or periodic script.
fn cron_item(source: &str, when: &str, user: &str, command: &str) -> Item {
    let safe = redact::command_line(command);
    let hash = fnv1a(&[when, user, &safe]);
    Item::new(
        kinds::SCHEDULE,
        &format!("cron/{source}#{hash}"),
        name(&clip(&safe, NAME_CHARS), source),
    )
    .attr("source", clip(source, MAX_TEXT))
    .attr("when", clip(when, MAX_TEXT))
    .attr("user", (!user.is_empty()).then(|| clip(user, MAX_TEXT)))
    .attr("command", clip(&safe, MAX_TEXT))
    .attr("manager", "cron")
}

/// The item of one timer file.
fn timer_item(source: &str, short: &str, timer: Timer) -> Item {
    let unit = timer.unit.unwrap_or_else(|| format!("{short}.service"));
    let when = timer.when.join("; ");
    Item::new(
        kinds::SCHEDULE,
        &format!("timer/{short}.timer"),
        name(short, source),
    )
    .attr("source", clip(source, MAX_TEXT))
    .attr("when", (!when.is_empty()).then(|| clip(&when, MAX_TEXT)))
    .attr("unit", clip(&unit, MAX_TEXT))
    .attr("manager", "timer")
    .link(rel::STARTS, key_of(kinds::UNIT, &unit))
}

#[async_trait]
impl Probe for Schedules {
    fn id(&self) -> &'static str {
        "schedules"
    }

    async fn scan(&self, host: &Host) -> Result<Vec<Item>, Skip> {
        let any_source = host.is_file("/etc/crontab")
            || host.is_dir("/etc/cron.d")
            || host.is_dir("/etc/systemd/system")
            || SPOOLS.iter().any(|dir| host.is_dir(dir))
            || PERIODIC.iter().any(|(dir, _)| host.is_dir(dir));
        if !any_source {
            return Err(Skip::because("no crontab, cron directory or timer"));
        }
        let mut found = Found::default();
        found.crontab(host, "/etc/crontab", None);
        for name in host.list("/etc/cron.d") {
            if !ignored_name(&name) {
                found.crontab(host, &format!("/etc/cron.d/{name}"), None);
            }
        }
        for spool in SPOOLS {
            for user in host.list(spool) {
                if !user.starts_with('.') {
                    found.crontab(host, &format!("{spool}/{user}"), Some(&user));
                }
            }
        }
        for (dir, when) in PERIODIC {
            for name in host.list(dir) {
                let path = format!("{dir}/{name}");
                if !ignored_name(&name) && host.is_file(&path) {
                    found.push(cron_item(&path, when, "root", &path));
                }
            }
        }
        for name in host.list("/etc/systemd/system") {
            let Some(short) = stem(&name, ".timer") else {
                continue;
            };
            let source = format!("/etc/systemd/system/{name}");
            if short.ends_with('@') || found.full() {
                continue;
            }
            if let Some(text) = host.read(&source) {
                found.push(timer_item(&source, short, parse_timer(&text)));
            }
        }
        Ok(found_by(found.items, self.id()))
    }
}

#[cfg(test)]
mod tests {
    use ever_one_discovery_api::{Host, Item, Probe, State};
    use serde_json::json;

    use super::{CronLine, Schedules, Timer, cron_item, parse_crontab, parse_timer};
    use crate::testing::{fixture, put};
    use crate::text::fnv1a;

    fn line(when: &str, user: Option<&str>, command: &str) -> CronLine {
        CronLine {
            when: when.into(),
            user: user.map(Into::into),
            command: command.into(),
        }
    }

    #[test]
    fn a_system_crontab_has_a_user_field() {
        let text = "# m h dom mon dow user command\n\
                    SHELL=/bin/sh\n\
                    MAILTO = \"ops@example.com\"\n\
                    PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin\n\
                    \n\
                    17 *\t* * *\troot    cd / && run-parts --report /etc/cron.hourly\n\
                    */5 1-5 * jan,feb mon-fri  app  /srv/app/bin/sync --since=1h\n\
                    @reboot root /usr/local/bin/warm-cache\n\
                    @sometimes root /bin/true\n\
                    1 2 3 * * root\n\
                    1 2 3 4 root /missing/a/field\n\
                    1 2 3 * ? root /bad/field\n";
        assert_eq!(
            parse_crontab(text, true),
            vec![
                line(
                    "17 * * * *",
                    Some("root"),
                    "cd / && run-parts --report /etc/cron.hourly"
                ),
                line(
                    "*/5 1-5 * jan,feb mon-fri",
                    Some("app"),
                    "/srv/app/bin/sync --since=1h"
                ),
                line("@reboot", Some("root"), "/usr/local/bin/warm-cache"),
            ]
        );
    }

    #[test]
    fn a_user_crontab_has_no_user_field() {
        let text = "# DO NOT EDIT THIS FILE - edit the master and reinstall.\n\
                    MAILTO=\"\"\n\
                    0 3 * * * /home/app/bin/backup --token abc123 > /dev/null 2>&1\n\
                    @daily cleanup.sh\n";
        assert_eq!(
            parse_crontab(text, false),
            vec![
                line(
                    "0 3 * * *",
                    None,
                    "/home/app/bin/backup --token abc123 > /dev/null 2>&1"
                ),
                line("@daily", None, "cleanup.sh"),
            ]
        );
        // Windows line ends are read the same.
        assert_eq!(
            parse_crontab("@hourly a\r\n", false),
            vec![line("@hourly", None, "a")]
        );
    }

    #[test]
    fn a_timer_names_its_triggers_and_unit() {
        let text = "[Unit]\nDescription=Nightly report\n\
                    [Timer]\nOnBootSec=1h\nOnBootSec=\nOnCalendar=*-*-* 03:00:00\n\
                    OnCalendar=Sat *-*-* 12:00:00\nOnUnitActiveSec=1d\nPersistent=true\n\
                    Unit=report-run.service\n\
                    [Install]\nWantedBy=timers.target\n";
        assert_eq!(
            parse_timer(text),
            Timer {
                when: vec![
                    "OnCalendar=*-*-* 03:00:00".into(),
                    "OnCalendar=Sat *-*-* 12:00:00".into(),
                    "OnUnitActiveSec=1d".into(),
                ],
                unit: Some("report-run.service".into()),
            }
        );
        assert_eq!(parse_timer("[Timer]\nOnBootSec=5min\n").unit, None);
    }

    fn find<'a>(items: &'a [Item], source: &str) -> Vec<&'a Item> {
        items
            .iter()
            .filter(|item| item.text("source") == Some(source))
            .collect()
    }

    /// A host with a schedule in every source, and housekeeping that is not reported.
    async fn scan_every_source(name: &str) -> Vec<Item> {
        let root = fixture(name);
        put(
            &root,
            "/etc/crontab",
            "SHELL=/bin/sh\n\
             17 * * * * root cd / && run-parts --report /etc/cron.hourly\n\
             25 6 * * * root test -x /usr/sbin/anacron || { cd / && run-parts --report /etc/cron.daily; }\n\
             30 2 * * * root /usr/local/bin/backup-db --password=hunter2\n",
        );
        put(
            &root,
            "/etc/cron.d/shop",
            "*/10 * * * * shop /srv/shop/bin/reindex\n",
        );
        put(&root, "/etc/cron.d/shop.dpkg-old", "* * * * * root /old\n");
        put(
            &root,
            "/etc/cron.d/e2scrub_all",
            "10 3 * * 0 root /sbin/e2scrub_all\n",
        );
        put(&root, "/etc/cron.d/.placeholder", "");
        put(
            &root,
            "/var/spool/cron/crontabs/app",
            "# DO NOT EDIT\n0 * * * * /home/app/sync.sh\n",
        );
        put(
            &root,
            "/var/spool/cron/deploy",
            "@reboot /home/deploy/start.sh\n",
        );
        put(&root, "/etc/cron.daily/backup-files", "#!/bin/sh\n");
        put(&root, "/etc/cron.daily/logrotate", "#!/bin/sh\n");
        put(&root, "/etc/cron.daily/.placeholder", "");
        put(&root, "/etc/cron.weekly/report.sh", "#!/bin/sh\n");
        put(
            &root,
            "/etc/systemd/system/report.timer",
            "[Timer]\nOnCalendar=daily\n",
        );
        put(
            &root,
            "/etc/systemd/system/sync.timer",
            "[Timer]\nOnBootSec=5min\nOnUnitActiveSec=15min\nUnit=sync-run.service\n",
        );
        put(
            &root,
            "/etc/systemd/system/each@.timer",
            "[Timer]\nOnCalendar=daily\n",
        );
        put(&root, "/etc/systemd/system/report.service", "[Service]\n");
        let items = Schedules.scan(&Host::at(&root)).await.unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        items
    }

    #[tokio::test]
    async fn a_scan_reads_every_crontab_and_periodic_directory() {
        let items = scan_every_source("schedules-cron").await;
        assert_eq!(items.len(), 7, "{items:#?}");
        assert!(
            items
                .iter()
                .all(|item| item.state == State::Unknown && item.probe == "schedules")
        );

        let system = find(&items, "/etc/crontab");
        assert_eq!(
            system.len(),
            1,
            "the run-parts lines are not schedules of their own"
        );
        let backup = system[0];
        let hash = fnv1a(&[
            "30 2 * * *",
            "root",
            "/usr/local/bin/backup-db --password=***",
        ]);
        assert_eq!(backup.key, format!("schedule:cron//etc/crontab#{hash}"));
        assert_eq!(backup.name, "/usr/local/bin/backup-db --password=***");
        assert_eq!(
            serde_json::to_value(&backup.attrs).unwrap(),
            json!({
                "source": "/etc/crontab",
                "when": "30 2 * * *",
                "user": "root",
                "command": "/usr/local/bin/backup-db --password=***",
                "manager": "cron",
            })
        );
        assert_eq!(
            find(&items, "/etc/cron.d/shop")[0].text("user"),
            Some("shop")
        );
        assert_eq!(
            find(&items, "/var/spool/cron/crontabs/app")[0].text("user"),
            Some("app")
        );
        let deploy = find(&items, "/var/spool/cron/deploy");
        assert_eq!(
            (deploy[0].text("user"), deploy[0].text("when")),
            (Some("deploy"), Some("@reboot"))
        );
        let daily = find(&items, "/etc/cron.daily/backup-files");
        assert_eq!(
            (
                daily[0].text("when"),
                daily[0].text("command"),
                daily[0].text("user")
            ),
            (
                Some("@daily"),
                Some("/etc/cron.daily/backup-files"),
                Some("root")
            )
        );
        let text = serde_json::to_string(&items).unwrap();
        assert!(!text.contains("hunter2"), "{text}");
        assert!(
            text.contains("--password=***"),
            "the control is there: {text}"
        );
    }

    /// A password given as a one-letter option, a `user:password` pair or a header reaches no
    /// part of the item: not its key, its name or its command.
    #[test]
    fn a_cron_line_never_carries_a_password_in_a_short_option_or_header() {
        let item = cron_item(
            "/etc/cron.d/backup",
            "0 3 * * *",
            "root",
            "mysqldump -uroot -pS3cret shop | curl -u ops:S3cret \
             -H \"Authorization: Bearer S3cret\" -T - https://files.internal/shop.sql",
        );
        let text = serde_json::to_string(&item).unwrap();
        assert!(!text.contains("S3cret"), "{text}");
        assert_eq!(
            item.text("command"),
            Some(
                "mysqldump -uroot -p*** shop | curl -u ops:*** \
                 -H \"Authorization:***\" -T - https://files.internal/shop.sql"
            ),
            "the control: the line keeps its shape"
        );
    }

    #[tokio::test]
    async fn a_scan_reads_locally_made_timers() {
        let items = scan_every_source("schedules-timers").await;
        let timers: Vec<&str> = items
            .iter()
            .filter(|item| item.text("manager") == Some("timer"))
            .map(|item| item.key.as_str())
            .collect();
        assert_eq!(
            timers,
            vec!["schedule:timer/report.timer", "schedule:timer/sync.timer"],
            "a template timer is not one"
        );
        let report = items
            .iter()
            .find(|item| item.key == "schedule:timer/report.timer")
            .unwrap();
        assert_eq!(report.name, "report");
        assert_eq!(
            serde_json::to_value(&report.attrs).unwrap(),
            json!({
                "source": "/etc/systemd/system/report.timer",
                "when": "OnCalendar=daily",
                "unit": "report.service",
                "manager": "timer",
            })
        );
        assert_eq!(
            report.linked("starts").collect::<Vec<_>>(),
            vec!["unit:report.service"]
        );
        let sync = items
            .iter()
            .find(|item| item.key == "schedule:timer/sync.timer")
            .unwrap();
        assert_eq!(
            sync.text("when"),
            Some("OnBootSec=5min; OnUnitActiveSec=15min")
        );
        assert_eq!(
            sync.linked("starts").collect::<Vec<_>>(),
            vec!["unit:sync-run.service"]
        );
    }

    #[tokio::test]
    async fn a_host_without_schedules_is_skipped() {
        let root = fixture("schedules-none");
        assert!(Schedules.scan(&Host::at(&root)).await.is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
