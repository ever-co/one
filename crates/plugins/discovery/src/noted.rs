//! What a scan newly notes on an item (spec 080, scenario 4: "the next scan records found, a
//! note, gone; subscribed people are told once"): the `discovery.item.noted` events.
//!
//! - **What is noted.** A note at `warning` or `critical` whose code the item did not carry at its
//!   last scan: on an item the place had (a certificate came within 21 days of its end), or on a
//!   newly found one (a new certificate that is already ending). A code that went away and
//!   came back is new again, and so is one whose level rose (warning to critical). Never on a
//!   place's first scan, nor on a probe's first look: what was already there is "found like this",
//!   and neither writes any `noted` ([`of_item`]). `info` notes are never noted, nor `port.public`
//!   (until the host firewall's reader, H30, can prove a verdict of `public`, it mostly says
//!   `exposure: unknown`), nor the platform's own `found.failed`.
//! - **Stages.** A `certificate.expiring` note has a stage: the smallest of 21, 14, 7, 3, 1 and 0
//!   that is at least its days (15 days is stage 21, 2 days stage 3); another note with `days` has
//!   none. Each time the stage steps down while the code stays, the scan writes `noted`
//!   again, with `restaged` set and `from_stage` the stage before. Only the appearance is told: a
//!   step is quiet, so people are told once, and a workflow trigger reads the steps
//!   ([`crate::triggers`]). The stage before is the stage of the stored note's `days`: the
//!   platform stores nothing of its own beside the notes the place reported, so the agent and the
//!   place's digest stay as they are. A place whose clock went back, so that its `days` rose over a
//!   step and fell again, writes that step twice.
//! - **What it says.** `said` is this plugin's own sentence for the codes the place raises at
//!   `warning` or above, made of the code and `days` only (never the item's name, never a fact),
//!   cleaned of control, bidirectional and zero-width characters and cut to [`SAID_MAX`]
//!   characters; any other code says its code.
//! - **At most [`NOTED_CAP`] a scan**, `critical` first ([`settle`]). One put off to a later scan
//!   is never lost: its item is stored with the note as it was before ([`put_off`]), and the scan
//!   stores no digest, so the place's next scan answers whole and the note is compared again. If
//!   the stage stepped down further meanwhile, that scan tells the current stage once, not each
//!   step it skipped: the stage before is still the stored one.
//! - **Warnings crowd, criticals and stages never**: a rollout or a drained node notes
//!   `workload.degraded` on every workload it catches, so a warning `noted` counts in the scan's
//!   crowd with the found and changed items (`scan::CROWD`), and past it the scan's summary tells
//!   them, covering `discovery.item.noted`: a rule that names `.noted` alone hears of the crowd
//!   through it. A critical `noted` is always told one by one, and so is a certificate's
//!   appearance: it is the only notice before the certificate ends (its steps are quiet). Those
//!   can come in a burst: certificates issued in one run cross 21 days together,
//!   so 40 with a broken renewal tell 40 in one scan, at most [`NOTED_CAP`]. Email and chat group
//!   them (the router's pacing), the inbox shows each; accepted, as each is a distinct certificate
//!   ending. Only `certificate.expiring` has a stage: another note that carries `days`
//!   crowds as any warning does, and is noted once, its later reports being no steps. Crowded or
//!   not, every `noted` reaches the outbox, so a workflow sees each.

use std::collections::BTreeSet;

use ever_one_discovery_api::inventory::{Level, Note, is_bidi_control};
use serde_json::Value;

use crate::compare::FOUND_FAILED;

/// The days a staged note steps through, from the first to the last.
pub(crate) const STAGES: [i64; 6] = [21, 14, 7, 3, 1, 0];

/// The most `noted` events one scan writes; the rest wait for a later scan ([`put_off`]). Below
/// the outbox cap (`scan::EVENT_CAP`), and the outbox takes `noted` first, so every one a scan
/// writes reaches the outbox and a workflow sees each crossing, while what went and came back
/// keeps room beside them.
pub(crate) const NOTED_CAP: usize = 100;

/// The longest `said` is, in characters.
pub(crate) const SAID_MAX: usize = 120;

/// The note whose stages a workflow trigger follows (`certificate.expiring`).
pub(crate) const CERTIFICATE_EXPIRING: &str = "certificate.expiring";

/// The codes never noted: `exposure.unread` (an info note: a cluster's Services could not be
/// read), `port.public` until the host firewall's reader (H30) proves a
/// verdict of `public` (spec 080: without it, a bind beyond the machine keeps the note with
/// `exposure: unknown`; telling starts with the reader, and only for `public`), and the platform's
/// own `found.failed`, which only a first look raises. A change of the `exposure` fact alone is
/// quiet unless the verdict leaves proof (`scan::quiet_verdict`), so a port that became
/// reachable from a proven verdict is told as a change. Notes compare code and level only: once
/// the reader lands, a `port.public` going from `unknown` to `public` (both critical) must be
/// told, which this comparison does not yet do.
const NEVER: &[&str] = &[
    "port.public",
    ever_one_discovery_api::exposure::UNREAD,
    FOUND_FAILED,
];

/// A note a scan newly writes for an item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Noted {
    /// The note's code.
    pub(crate) code: String,
    /// How much it matters (`warning` or `critical`).
    pub(crate) level: Level,
    /// The note's `days`, when it has them.
    pub(crate) days: Option<i64>,
    /// The stage of `days`, for `certificate.expiring` only.
    pub(crate) stage: Option<i64>,
    /// The stage it stepped down from; `None` when the code appeared.
    pub(crate) from_stage: Option<i64>,
    /// This plugin's sentence for it.
    pub(crate) said: String,
}

impl Noted {
    /// Whether it is a step down of a code the item already carried (not told again).
    pub(crate) const fn restaged(&self) -> bool {
        self.from_stage.is_some()
    }

    /// Its level as the events write it (`warning`, `critical`).
    pub(crate) const fn level_name(&self) -> &'static str {
        match self.level {
            Level::Critical => "critical",
            Level::Warning => "warning",
            Level::Info => "info",
        }
    }
}

/// The stage of `days`: the smallest of [`STAGES`] that is at least `days`; `None` above the
/// first.
pub(crate) fn stage(days: i64) -> Option<i64> {
    STAGES.iter().rev().copied().find(|s| days <= *s)
}

/// A note's `days`.
fn days_of(note: &Note) -> Option<i64> {
    note.data.get("days").and_then(Value::as_i64)
}

/// A note's stage: the stage of its `days`, for `certificate.expiring` only. Another code that
/// carries `days` has none: it crowds as any warning does, and its later reports are no steps.
fn stage_of(note: &Note) -> Option<i64> {
    days_of(note)
        .filter(|_| note.code == CERTIFICATE_EXPIRING)
        .and_then(stage)
}

/// What a scan newly notes on one item: `now` are the notes it stores for the item, `before` the
/// notes stored at its last scan (`None` for an item the place did not have). One per code.
pub(crate) fn noted(before: Option<&[Note]>, now: &[Note]) -> Vec<Noted> {
    let mut out = Vec::new();
    let mut codes = BTreeSet::new();
    for note in now {
        if note.level == Level::Info
            || NEVER.contains(&note.code.as_str())
            || !codes.insert(note.code.as_str())
        {
            continue;
        }
        let days = days_of(note);
        let to = stage_of(note);
        let from_stage = match before.and_then(|b| b.iter().find(|n| n.code == note.code)) {
            None => None,
            // A rise of the same code (warning to critical) appears at its new level: only what is
            // noted reaches a rule on criticals.
            Some(old) if note.level > old.level => None,
            Some(old) => match (stage_of(old), to) {
                (Some(from), Some(to)) if to < from => Some(from),
                _ => continue,
            },
        };
        out.push(Noted {
            code: note.code.clone(),
            level: note.level,
            days,
            stage: to,
            from_stage,
            said: said(&note.code, days),
        });
    }
    out
}

/// What a scan notes on one item, `first` when this is the place's first scan or the first look of
/// the item's probe at the place: nothing then, what was there is found like this;
/// otherwise [`noted`].
pub(crate) fn of_item(first: bool, before: Option<&[Note]>, now: &[Note]) -> Vec<Noted> {
    if first {
        return Vec::new();
    }
    noted(before, now)
}

/// Which of the `noted` events of a scan (their levels, in the scan's order) go out now: at most
/// `cap`, `critical` before `warning`, each in the scan's order.
pub(crate) fn budget(levels: &[Level], cap: usize) -> Vec<bool> {
    let mut order: Vec<usize> = (0..levels.len()).collect();
    order.sort_by_key(|i| levels[*i] != Level::Critical);
    let mut now = vec![false; levels.len()];
    for i in order.into_iter().take(cap) {
        now[i] = true;
    }
    now
}

/// `notes`, the notes stored for an item, as they must be stored when its `noted` `off` is put off
/// to a later scan: a code that appeared is left out, a code that stepped down keeps the note stored
/// before (`before`), so the later scan compares against what was told.
pub(crate) fn put_off(notes: &mut Vec<Note>, before: Option<&[Note]>, off: &Noted) {
    let old = before.and_then(|b| b.iter().find(|n| n.code == off.code));
    match (off.restaged(), old) {
        (true, Some(old)) => {
            for note in notes.iter_mut().filter(|n| n.code == off.code) {
                note.clone_from(old);
            }
        }
        _ => notes.retain(|n| n.code != off.code),
    }
}

/// One reported item's notes in a scan: what was stored for it before, what the scan stores, and
/// what it notes.
#[derive(Debug, Clone)]
pub(crate) struct ItemNotes<'a> {
    /// The notes stored at its last scan; `None` for an item the place did not have.
    pub(crate) before: Option<&'a [Note]>,
    /// The notes the scan stores for it.
    pub(crate) notes: Vec<Note>,
    /// What the scan writes as `noted` for it.
    pub(crate) noted: Vec<Noted>,
}

/// Keeps at most `cap` of the `noted` events of a scan's items, `critical` first, and puts off
/// the rest ([`put_off`]): each item then stores the notes that make its next scan note them
/// again. How many were put off.
pub(crate) fn settle(items: &mut [ItemNotes<'_>], cap: usize) -> usize {
    let at: Vec<(usize, usize)> = items
        .iter()
        .enumerate()
        .flat_map(|(i, item)| (0..item.noted.len()).map(move |j| (i, j)))
        .collect();
    let levels: Vec<Level> = at.iter().map(|(i, j)| items[*i].noted[*j].level).collect();
    let now = budget(&levels, cap);
    let mut later = 0;
    // From the last, so each removal leaves the positions before it as they were.
    for ((i, j), keep) in at.into_iter().zip(now).rev() {
        if keep {
            continue;
        }
        let item = &mut items[i];
        let off = item.noted.remove(j);
        put_off(&mut item.notes, item.before, &off);
        later += 1;
    }
    later
}

/// This plugin's sentence for the note `code` with `days`: made of the two alone, shown text.
pub(crate) fn said(code: &str, days: Option<i64>) -> String {
    let text = match (code, days) {
        (CERTIFICATE_EXPIRING, Some(d)) if d <= 0 => "the certificate ends today".to_owned(),
        (CERTIFICATE_EXPIRING, Some(1)) => "the certificate ends in 1 day".to_owned(),
        (CERTIFICATE_EXPIRING, Some(d)) => format!("the certificate ends in {d} days"),
        (CERTIFICATE_EXPIRING, None) => "the certificate ends soon".to_owned(),
        ("certificate.expired", _) => "the certificate has ended".to_owned(),
        ("restart.none", _) => "it will not start again after a reboot".to_owned(),
        ("health.failing", _) => "its health check fails".to_owned(),
        ("binary.deleted", _) => {
            "the program on disk was replaced or removed since it started".to_owned()
        }
        ("stack.degraded", _) => "some of its containers do not run".to_owned(),
        ("workload.degraded", _) => "some replicas are not ready".to_owned(),
        (other, _) => other.to_owned(),
    };
    shown(&text)
}

/// Whether `c` is a zero-width character (space, non-joiner, joiner, word joiner, byte order
/// mark).
const fn is_zero_width(c: char) -> bool {
    matches!(c, '\u{200B}'..='\u{200D}' | '\u{2060}' | '\u{FEFF}')
}

/// `text` as shown: no control, bidirectional or zero-width character, at most [`SAID_MAX`]
/// characters (ending with `…` when cut).
fn shown(text: &str) -> String {
    let clean: Vec<char> = text
        .chars()
        .filter(|c| !c.is_control() && !is_bidi_control(*c) && !is_zero_width(*c))
        .collect();
    if clean.len() <= SAID_MAX {
        return clean.into_iter().collect();
    }
    let mut out: String = clean.into_iter().take(SAID_MAX - 1).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use ever_one_discovery_api::inventory::{Level, Note};

    use super::{
        ItemNotes, NOTED_CAP, Noted, SAID_MAX, budget, noted, of_item, put_off, said, settle, stage,
    };

    fn expiring(days: i64) -> Note {
        Note::new("certificate.expiring", Level::Warning).with("days", days)
    }

    /// The steps, at their edges.
    #[test]
    fn a_notes_stage_is_the_smallest_step_at_least_its_days() {
        for (days, want) in [
            (40, None),
            (22, None),
            (21, Some(21)),
            (15, Some(21)),
            (14, Some(14)),
            (8, Some(14)),
            (7, Some(7)),
            (4, Some(7)),
            (3, Some(3)),
            (2, Some(3)),
            (1, Some(1)),
            (0, Some(0)),
            (-5, Some(0)),
        ] {
            assert_eq!(stage(days), want, "{days} days");
        }
    }

    /// A code the item did not carry is noted with its stage; one it carried is noted again only
    /// when its stage steps down, not when its days change within a stage.
    #[test]
    fn a_code_is_noted_when_it_appears_and_again_only_when_its_stage_steps_down() {
        let appeared = noted(Some(&[]), &[expiring(20)]);
        assert_eq!(
            appeared,
            vec![Noted {
                code: "certificate.expiring".into(),
                level: Level::Warning,
                days: Some(20),
                stage: Some(21),
                from_stage: None,
                said: "the certificate ends in 20 days".into(),
            }]
        );
        assert!(!appeared[0].restaged());
        assert!(
            noted(Some(&[expiring(20)]), &[expiring(15)]).is_empty(),
            "the same stage"
        );
        let stepped = noted(Some(&[expiring(15)]), &[expiring(12)]);
        assert_eq!(
            (stepped[0].from_stage, stepped[0].stage),
            (Some(21), Some(14))
        );
        assert!(stepped[0].restaged());
        // A jump over several steps is one event that crosses them all.
        let jumped = noted(Some(&[expiring(15)]), &[expiring(2)]);
        assert_eq!((jumped[0].from_stage, jumped[0].stage), (Some(21), Some(3)));
        // Days that rose (a clock gone back) write nothing.
        assert_eq!(
            noted(Some(&[expiring(2)]), &[expiring(9)]),
            [] as [crate::noted::Noted; 0]
        );
        // Cleared, then back: new again.
        assert!(noted(Some(&[]), &[expiring(5)])[0].from_stage.is_none());
    }

    /// Only `certificate.expiring` has a stage. Another warning
    /// that carries `days` has none: it appears once, as any note does, and a later report with
    /// fewer days is no step. Control: a certificate with the same days steps.
    #[test]
    fn only_a_certificate_has_a_stage() {
        let stale = |days: i64| Note::new("backup.stale", Level::Warning).with("days", days);
        let appeared = noted(Some(&[]), &[stale(10)]);
        assert_eq!(
            appeared
                .iter()
                .map(|n| (n.days, n.stage))
                .collect::<Vec<_>>(),
            [(Some(10), None)]
        );
        assert!(noted(Some(&[stale(10)]), &[stale(5)]).is_empty(), "no step");
        let stepped = noted(Some(&[expiring(10)]), &[expiring(5)]);
        assert_eq!(
            (stepped[0].from_stage, stepped[0].stage),
            (Some(14), Some(7))
        );
    }

    /// The same code at a higher level appears again, at its new level, as an
    /// appearance (told, not a step); the same level, or a lower one, is not noted.
    #[test]
    fn a_rise_of_a_notes_level_is_an_appearance() {
        let health = |level| Note::new("health.failing", level);
        let risen = noted(Some(&[health(Level::Warning)]), &[health(Level::Critical)]);
        assert_eq!(
            risen
                .iter()
                .map(|n| (n.level, n.from_stage, n.restaged()))
                .collect::<Vec<_>>(),
            [(Level::Critical, None, false)]
        );
        assert_eq!(
            noted(Some(&[health(Level::Info)]), &[health(Level::Warning)]).len(),
            1,
            "info to warning appears too"
        );
        assert_eq!(
            noted(Some(&[health(Level::Critical)]), &[health(Level::Warning)]),
            [] as [crate::noted::Noted; 0]
        );
        assert_eq!(
            noted(Some(&[health(Level::Warning)]), &[health(Level::Warning)]),
            [] as [crate::noted::Noted; 0]
        );
        // A certificate that rises within its stage appears; it keeps its stage, with none before.
        let mut ended = expiring(12);
        ended.level = Level::Critical;
        let rose = noted(Some(&[expiring(13)]), &[ended]);
        assert_eq!((rose[0].stage, rose[0].from_stage), (Some(14), None));
    }

    /// A newly found item's notes at warning or above are noted; info notes, `port.public` and
    /// `found.failed` never are, and a code is noted once however many notes carry it.
    #[test]
    fn only_new_warnings_and_criticals_are_noted_once_per_code() {
        let now = [
            Note::new("restart.none", Level::Warning),
            Note::new("certificate.expired", Level::Critical),
            Note::new("backup.unknown", Level::Info),
            Note::new("port.public", Level::Critical).with("port", "0.0.0.0:5432"),
            Note::new("found.failed", Level::Warning),
            Note::new("restart.none", Level::Warning),
        ];
        let codes: Vec<String> = noted(None, &now).into_iter().map(|n| n.code).collect();
        assert_eq!(codes, ["restart.none", "certificate.expired"]);
        // Control: kept codes are not noted again.
        assert_eq!(noted(Some(&now), &now), [] as [crate::noted::Noted; 0]);
    }

    /// The verdict changes nothing told. A `port.public` that now carries its verdict, one that
    /// appears where a verdict keeps it (`unknown`, `public`), and one that goes where a verdict
    /// proves the port unreachable note nothing; the control, a new warning beside them, is noted.
    #[test]
    fn the_exposure_verdict_tells_nothing_new() {
        let bare = Note::new("port.public", Level::Critical).with("port", 5432);
        let unknown = bare.clone().with("exposure", "unknown");
        let public = bare.clone().with("exposure", "public");
        let one = std::slice::from_ref;
        assert_eq!(
            noted(Some(one(&bare)), one(&unknown)),
            [] as [crate::noted::Noted; 0]
        );
        assert_eq!(
            noted(Some(&[]), one(&unknown)),
            [] as [crate::noted::Noted; 0]
        );
        // Code and level are compared, not the verdict: today `unknown` to `public` notes
        // nothing. The reader's change must tell it.
        assert_eq!(
            noted(Some(one(&unknown)), one(&public)),
            [] as [crate::noted::Noted; 0]
        );
        assert_eq!(noted(Some(&[bare]), &[]), [] as [crate::noted::Noted; 0]);
        let codes: Vec<String> = noted(
            Some(&[]),
            &[public, Note::new("restart.none", Level::Warning)],
        )
        .into_iter()
        .map(|n| n.code)
        .collect();
        assert_eq!(codes, ["restart.none"]);
    }

    /// A place's first scan and a probe's first look note nothing, whatever the item carries;
    /// the same item on a later scan is noted (the control).
    #[test]
    fn a_first_scan_or_a_first_look_notes_nothing() {
        let now = [
            Note::new("certificate.expired", Level::Critical),
            expiring(3),
        ];
        assert_eq!(of_item(true, None, &now), [] as [crate::noted::Noted; 0]);
        assert_eq!(
            of_item(true, Some(&[]), &now),
            [] as [crate::noted::Noted; 0]
        );
        assert_eq!(of_item(false, None, &now).len(), 2);
    }

    /// The cap: critical first, then the scan's order.
    #[test]
    fn the_cap_lets_criticals_out_first() {
        let levels = [
            Level::Warning,
            Level::Critical,
            Level::Warning,
            Level::Critical,
        ];
        assert_eq!(budget(&levels, 3), [true, true, false, true]);
        assert_eq!(budget(&levels, 10), [true; 4]);
        let many = vec![Level::Warning; NOTED_CAP + 5];
        assert_eq!(
            budget(&many, NOTED_CAP).iter().filter(|n| **n).count(),
            NOTED_CAP
        );
    }

    /// One put off is compared again next time: an appearance is stored without the code, a step
    /// with the note as it was.
    #[test]
    fn a_noted_put_off_leaves_the_stored_note_as_it_was() {
        let mut notes = vec![Note::new("restart.none", Level::Warning), expiring(12)];
        let before = [expiring(15)];
        let step = noted(Some(&before), &notes)
            .into_iter()
            .find(|n| n.code == "certificate.expiring")
            .unwrap();
        put_off(&mut notes, Some(&before), &step);
        assert_eq!(
            notes,
            [Note::new("restart.none", Level::Warning), expiring(15)]
        );
        let appeared = noted(Some(&before), &notes)
            .into_iter()
            .find(|n| n.code == "restart.none")
            .unwrap();
        put_off(&mut notes, Some(&before), &appeared);
        assert_eq!(notes, [expiring(15)]);
        // The next scan finds what the first one put off.
        let again = noted(
            Some(&notes),
            &[Note::new("restart.none", Level::Warning), expiring(12)],
        );
        assert_eq!(again.len(), 2);
    }

    /// More crossings than [`NOTED_CAP`] in one scan. The first scan tells `NOTED_CAP` of them,
    /// criticals first, and stores the rest as they were before; the second tells the rest. None is
    /// lost and none is told twice. A step put off while the certificate stepped down further is
    /// told once, at its current stage, from the stage that was told (condition 1).
    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "three scans of 140 items, each crossing followed to the scan that tells it"
    )]
    fn crossings_past_the_cap_are_told_by_the_next_scan_none_lost_none_twice() {
        // Item n: a warning appears on half, a certificate steps from 21 down on the others, and
        // every tenth gets a critical too.
        let count = NOTED_CAP + 40;
        let before: Vec<Vec<Note>> = (0..count)
            .map(|n| {
                if n % 2 == 0 {
                    Vec::new()
                } else {
                    vec![expiring(15)]
                }
            })
            .collect();
        let now = |n: usize, days: i64| {
            let mut notes = if n.is_multiple_of(2) {
                vec![Note::new("restart.none", Level::Warning)]
            } else {
                vec![expiring(days)]
            };
            if n.is_multiple_of(10) {
                notes.push(Note::new("certificate.expired", Level::Critical));
            }
            notes
        };
        let crossings = count + count.div_ceil(10);
        assert!(crossings > NOTED_CAP);

        // Scan 1: the certificates are at 12 days (stage 14).
        let mut first: Vec<ItemNotes<'_>> = (0..count)
            .map(|n| {
                let notes = now(n, 12);
                ItemNotes {
                    before: Some(&before[n]),
                    noted: of_item(false, Some(&before[n]), &notes),
                    notes,
                }
            })
            .collect();
        let later = settle(&mut first, NOTED_CAP);
        let told_first: Vec<(usize, Noted)> = first
            .iter()
            .enumerate()
            .flat_map(|(n, i)| i.noted.iter().map(move |x| (n, x.clone())))
            .collect();
        assert_eq!(told_first.len(), NOTED_CAP);
        assert_eq!(later, crossings - NOTED_CAP);
        assert!(
            told_first
                .iter()
                .filter(|(_, x)| x.level == Level::Critical)
                .count()
                == count.div_ceil(10),
            "every critical goes out first"
        );
        let stored: Vec<Vec<Note>> = first.into_iter().map(|i| i.notes).collect();
        let scan = |days: i64| -> Vec<(usize, Noted)> {
            let mut items: Vec<ItemNotes<'_>> = (0..count)
                .map(|n| {
                    let notes = now(n, days);
                    ItemNotes {
                        before: Some(&stored[n]),
                        noted: of_item(false, Some(&stored[n]), &notes),
                        notes,
                    }
                })
                .collect();
            assert_eq!(settle(&mut items, NOTED_CAP), 0, "the rest fit");
            items
                .iter()
                .enumerate()
                .flat_map(|(n, i)| i.noted.iter().map(move |x| (n, x.clone())))
                .collect()
        };

        // Scan 2, the place reporting the same: it tells what scan 1 put off, and nothing else.
        let told_second = scan(12);
        assert_eq!(told_second.len(), crossings - NOTED_CAP);
        let mut seen: BTreeMap<(usize, String), usize> = BTreeMap::new();
        for (n, x) in told_first.iter().chain(&told_second) {
            *seen.entry((*n, x.code.clone())).or_default() += 1;
        }
        let want: BTreeSet<(usize, String)> = (0..count)
            .flat_map(|n| now(n, 12).into_iter().map(move |note| (n, note.code)))
            .collect();
        assert_eq!(
            seen.keys().cloned().collect::<BTreeSet<_>>(),
            want,
            "none lost"
        );
        assert!(
            seen.values().all(|times| *times == 1),
            "none told twice: {seen:?}"
        );
        assert!(
            told_first
                .iter()
                .chain(&told_second)
                .filter(|(_, x)| x.code == "certificate.expiring")
                .all(|(_, x)| (x.from_stage, x.stage) == (Some(21), Some(14)))
        );

        // Scan 2 instead with the certificates down to 2 days (stage 3): a step that scan 1 put
        // off is told once, from the stage that was told (21) to the current one; a step scan 1
        // told goes on from where it was told (14).
        let told_first_at: BTreeSet<usize> = told_first
            .iter()
            .filter(|(_, x)| x.code == "certificate.expiring")
            .map(|(n, _)| *n)
            .collect();
        let steps: Vec<(usize, Noted)> = scan(2)
            .into_iter()
            .filter(|(_, x)| x.code == "certificate.expiring")
            .collect();
        assert_eq!(steps.len(), count / 2, "one step per certificate");
        for (n, x) in &steps {
            let from = if told_first_at.contains(n) { 14 } else { 21 };
            assert_eq!((x.from_stage, x.stage), (Some(from), Some(3)), "item {n}");
        }
        assert!(steps.iter().any(|(n, _)| !told_first_at.contains(n)));
    }

    /// The sentence is the code's and the days' alone, and shown text however it is fed.
    #[test]
    fn what_a_note_says_is_its_own_words_cleaned_and_cut() {
        assert_eq!(
            said("certificate.expiring", Some(12)),
            "the certificate ends in 12 days"
        );
        assert_eq!(
            said("certificate.expiring", Some(1)),
            "the certificate ends in 1 day"
        );
        assert_eq!(
            said("certificate.expiring", Some(0)),
            "the certificate ends today"
        );
        assert_eq!(
            said("certificate.expired", None),
            "the certificate has ended"
        );
        // The k8s note a rollout raises has words of its own.
        assert_eq!(
            said("workload.degraded", None),
            "some replicas are not ready"
        );
        assert_eq!(said("some.new_code", None), "some.new_code");
        let hostile = "a\u{202E}b\u{0007}c\u{200B}d\u{FEFF}e\u{2066}";
        assert_eq!(said(hostile, None), "abcde");
        let long = "x".repeat(500);
        let cut = said(&long, None);
        assert_eq!(cut.chars().count(), SAID_MAX);
        assert!(cut.ends_with('…'));
    }
}
