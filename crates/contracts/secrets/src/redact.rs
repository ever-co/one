//! The redactor (spec 030 / H09 decision 27): replaces every secret value of at least
//! [`MIN_REDACT_BYTES`] bytes, and its base64 (standard and URL-safe, in a text that holds it too,
//! wherever it sits), hex and URL-encoded forms, with `[redacted:NAME]` before a log line leaves
//! the place that saw it (H11 build logs, the node agents' log shippers, H16's runtime and edge
//! logs). A value that spans lines is also hidden line by line, and its base64 as tools wrap it,
//! since a log filters each line on its own: a line's value on its own only where it may be a
//! secret (its key names one, or it is shaped like one; spec 082 / H61), the line whole otherwise.
//!
//! A key names a secret when one of its words starts or ends with a secret word, so the short ones
//! match names that hold none too (`PWD`, `PWA_*`, `CREDIT_LIMIT`, `RANDOM_SEED`,
//! `PRIVATE_SUBNET`): such a name's long value becomes a pattern of its own, hidden wherever it is
//! printed. That only hides more, and only on the lines of a known value that spans lines; a flag
//! (`true`, `no`) under such a name hides nothing.
//!
//! Matching is Aho–Corasick (one pass, linear in the text), so a thousand secrets cost about the
//! same per byte as one. Every match counts, overlapping ones too: where two values overlap in the
//! text, the whole of both is replaced, with the label of the one that starts first (the longer at
//! one start), so no part of either is left (otherwise one value's tail would be left after
//! another's). [`RedactStream`] redacts a stream cut into arbitrary chunks: it holds back the last
//! `longest pattern − 1` bytes, and a replaced stretch that reaches into them, so a secret split
//! across two chunks is still caught, and never emits a prefix of a secret.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use aho_corasick::{AhoCorasick, AhoCorasickKind, MatchKind};
use base64::Engine as _;

use crate::SecretValue;

/// Values shorter than this are not redacted (too many false matches); setting one warns
/// (Q-H09-2: 8 bytes).
pub const MIN_REDACT_BYTES: usize = 8;

/// Redacts a fixed set of secret values.
#[derive(Debug, Clone)]
pub struct Redactor {
    matcher: Option<AhoCorasick>,
    labels: Vec<String>,
    longest: usize,
    /// Why its values were not built into a matcher, when they were not (spec 082 / H61): whatever
    /// it filters is then withheld, never shown as it is.
    unbuilt: Option<Unbuilt>,
    /// Its bound; a [`RedactStream`] of it holds back at most [`Budget::bytes`].
    budget: Budget,
    /// The heap bytes its matcher and labels take, counted when it was built ([`Self::memory`]).
    memory: usize,
}

/// The most matches one text, or the texts of one page or write together, are looked through for,
/// across the redactors that filter them. Values whose patterns nest (`a`×8 … `a`×1448, the lines
/// of one rendered file) give a match of each at each byte of a run of `a`: some 94 million for a
/// line of 64 KiB, each found on the thread that filters the line, so a line took seconds. Past
/// this many the text is withheld, saying so, never shown as it is ([`too_many`]); matching stops
/// there. A caller that filters a page of lines shares one count among them
/// ([`Redactor::redact_within`], [`Redactor::filter_cut_within`]): past it the rest of the page is
/// withheld ([`past_matches`]), so a page of lines each just under this bound costs no more than
/// one line at it. A text of secrets printed one after another meets a handful for each, far below
/// it; a run of `a` of 4 KiB against 193 nested values meets some 770,000.
pub const MATCHES: usize = 1 << 20;

/// What a text gives in place of itself once it meets more than [`MATCHES`] matches.
fn too_many() -> String {
    format!(
        "[text withheld: it matches the secret values more than {MATCHES} times, more than a text \
         is looked through for]"
    )
}

/// What a page or write of `lines` lines gives in place of itself when the task that filtered it
/// stopped before it was done (a panic, or the runtime shutting down): one line that says so, never
/// the lines as they were printed.
#[must_use]
pub fn unfiltered(lines: usize) -> String {
    let what = if lines == 1 { "line" } else { "lines" };
    format!("[{lines} {what} withheld: the task that filtered them stopped before it was done]")
}

/// What the rest of a page or write gives in place of itself once its texts together met more than
/// [`MATCHES`] matches: one line, whatever was left of the page.
#[must_use]
pub fn past_matches() -> String {
    format!(
        "[lines withheld: they match the secret values more than {MATCHES} times together, more \
         than one page of lines is looked through for]"
    )
}

/// What one redactor may be built from, and what a [`RedactStream`] of it may hold back (spec 082 /
/// H61): the bytes of its patterns, every form and wrapped chunk counted, and their number, counted
/// before anything is built. Past either, it builds nothing and withholds whatever it filters
/// ([`Unbuilt::Budget`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// The most bytes its patterns take together; also the most a stream holds back.
    pub bytes: usize,
    /// The most patterns.
    pub patterns: usize,
}

impl Budget {
    /// The bound of [`Redactor::new`], [`Redactor::with_held`] and [`Redactor::with_pieces`]: 32
    /// MiB of patterns, or 256 Ki patterns. Sized from a measured build of a 1 MiB value (the
    /// largest a workspace keeps: a plain file with `render: true`, or an external store's entry;
    /// release, a loaded machine), with `xxd -p` lines and a value made of pieces with no unaligned
    /// forms. As `name=value` lines whose keys name secrets, a plain value: 200,537 patterns of
    /// 24.3 MB, built in 12.5 to 16.3 s into a matcher of 269 MB; made of pieces, a secret of it
    /// held, as the run filters hold one: 130,642 of 17.3 MB, 9.4 s, 192 MB. On one line: 110,139
    /// of 19.2 MB, 7.6 to 9.6 s, 191 MB. Both plain: 43.5 MB, 28 to 31 s, 459 MB. A matcher takes
    /// about 11 bytes for each byte of patterns, so at most about 370 MB: any one such value fits,
    /// beside some 9 MB and 61 Ki patterns of others when it is plain and 16 MB when it is made of
    /// pieces. A larger budget would build past the deadline a step's filter is read and built in
    /// (`measure_the_build_of_a_1_mib_value`).
    pub const DEFAULT: Self = Self {
        bytes: 32 << 20,
        patterns: 256 << 10,
    };
}

/// The most bytes of patterns this process builds into matchers at once, every redactor counted:
/// flows' filters and builds share it, neither knowing the other. Twice [`Budget::DEFAULT`]'s
/// bytes, so two builds at the budget go at once (some 740 MB of matchers), and a third waits for
/// room. One build alone always goes, and one of under [`SMALL_BUILD_BYTES`] never waits. It bounds
/// the builds going, not the redactors kept: what a process keeps is its callers' to bound.
pub const IN_FLIGHT_BYTES: usize = 2 * Budget::DEFAULT.bytes;

/// The bytes of patterns under which a build never waits for room ([`IN_FLIGHT_BYTES`]): it takes
/// little and ends at once, so a small redactor built on a runtime's thread is never held behind
/// large ones.
pub const SMALL_BUILD_BYTES: usize = 64 << 10;

/// The most bytes of patterns one owner (a workspace) builds into matchers at once in a process:
/// half of [`IN_FLIGHT_BYTES`], so one workspace's builds never take all the room, however many it
/// starts. It is [`Budget::DEFAULT`]'s bytes, so an owner's build at the budget goes when none
/// other of its own does; and an owner's build alone always goes. The share bounds one workspace,
/// not one account: an account with several workspaces (its personal one and the teams it creates)
/// holds a share in each, and two can fill the room. What keeps them from holding another
/// workspace's builds back is the order the waiters go in: owners take turns, the waiting build of
/// the owner whose builds went longest ago first, so at most one build of each other owner goes
/// before it, and then it waits only for the builds going to free its room. An owner keeps its turn
/// while it has nothing going or waiting, so one that builds one at a time comes back behind the
/// owners whose builds went since; only past [`OWNERS_KEPT`] turns is the idle owner whose builds
/// went longest ago forgotten (otherwise the waiters would race for each room freed, and an owner
/// whose one build ended, or that builds one at a time, would go first again, as often as it
/// asked).
pub const SHARE_BYTES: usize = IN_FLIGHT_BYTES / 2;

/// The turns a gate keeps ([`SHARE_BYTES`]): past them, the turn of the owner with nothing going or
/// waiting whose builds went longest ago is forgotten, and that owner goes as one never seen when
/// it asks again. A turn is a workspace's id and a number, so the turns take a few hundred KiB at
/// most.
const OWNERS_KEPT: usize = 4096;

/// Whose build a redactor is, and how long it may wait for room in the process's builds
/// ([`Redactor::within_for`]).
#[derive(Debug, Clone)]
pub struct Room {
    owner: String,
    /// When it stops waiting, and the wait that was allowed.
    until: Option<(Instant, Duration)>,
}

impl Room {
    /// A build of `owner`'s (a workspace) that waits for room as long as it takes: its caller
    /// keeps what it builds, so the wait is never wasted.
    #[must_use]
    pub fn of(owner: impl Into<String>) -> Self {
        Self {
            owner: owner.into(),
            until: None,
        }
    }

    /// A build of `owner`'s that waits for room at most `wait` from now ([`Self::until`]).
    #[must_use]
    pub fn waiting(owner: impl Into<String>, wait: Duration) -> Self {
        let now = Instant::now();
        Self::until(owner, now.checked_add(wait).unwrap_or(now), wait)
    }

    /// A build of `owner`'s that waits for room no later than `until`, the end of its caller's
    /// `deadline`. Past it, the build gives up and the redactor withholds, saying it was not
    /// built within `deadline` ([`Unbuilt::Deadline`]), so nothing is queued that nobody waits
    /// for any more; the caller's next use tries again.
    #[must_use]
    pub fn until(owner: impl Into<String>, until: Instant, deadline: Duration) -> Self {
        Self {
            owner: owner.into(),
            until: Some((until, deadline)),
        }
    }
}

/// The room of the matcher builds going in a process ([`IN_FLIGHT_BYTES`]), and each owner's
/// share of it ([`SHARE_BYTES`]).
#[derive(Debug)]
struct Gate {
    used: Mutex<Used>,
    freed: Condvar,
    room: usize,
    /// The bytes under which a build never waits ([`SMALL_BUILD_BYTES`]).
    small: usize,
    /// The most one owner's builds take at once ([`SHARE_BYTES`]).
    share: usize,
}

/// The bytes the builds going take, in all and by owner, and the builds waiting for room.
#[derive(Debug)]
struct Used {
    all: usize,
    by: BTreeMap<String, usize>,
    /// The builds waiting, by ticket: the order they asked in ([`Used::next_in_line`]).
    waiting: BTreeMap<u64, Waiting>,
    /// The next ticket.
    next: u64,
    /// The builds that waited their turn and went, so far: the turn of the next to go.
    turns: u64,
    /// The turn of each owner's last build that waited its turn and went, kept while the owner has
    /// nothing going or waiting, [`OWNERS_KEPT`] turns at most ([`Used::next_in_line`],
    /// [`Used::keep_bounded`]).
    last: BTreeMap<String, u64>,
    /// The bytes each owner's builds took, ever: whose builds they were, for a test.
    #[cfg(feature = "testing")]
    admitted: BTreeMap<String, usize>,
}

/// A build waiting for room in a [`Gate`].
#[derive(Debug)]
struct Waiting {
    owner: Option<String>,
    bytes: usize,
}

impl Used {
    /// The bytes `owner`'s builds going take.
    fn own(&self, owner: Option<&str>) -> usize {
        owner.and_then(|o| self.by.get(o)).copied().unwrap_or(0)
    }

    /// Whether `bytes` of `owner`'s fit within the owner's share (at once when none of its own
    /// goes). A build of no owner has no share.
    fn in_share(&self, bytes: usize, owner: Option<&str>, gate: &Gate) -> bool {
        let own = self.own(owner);
        own == 0 || own + bytes <= gate.share
    }

    /// Whether `bytes` fit beside the builds going (at once when none goes).
    const fn in_room(&self, bytes: usize, gate: &Gate) -> bool {
        self.all == 0 || self.all + bytes <= gate.room
    }

    /// The waiting build that goes next, once there is room for it: of those within their owner's
    /// share, the first to ask of the owner whose builds went longest ago (one with none gone, or
    /// forgotten, first), so owners take turns, and each owner's go in the order they asked. No
    /// other goes before it, however small, so none overtakes another.
    fn next_in_line(&self, gate: &Gate) -> Option<u64> {
        self.waiting
            .iter()
            .filter(|(_, w)| self.in_share(w.bytes, w.owner.as_deref(), gate))
            .min_by_key(|(ticket, w)| (self.turn(w.owner.as_deref()), **ticket))
            .map(|(ticket, _)| *ticket)
    }

    /// Where `owner`'s waiting builds stand in the owners' turns: 0 for one with no build gone,
    /// or forgotten ([`Used::keep_bounded`]), and for a build of no owner; else after its last
    /// build that went, whether it had anything going or waiting since or not.
    fn turn(&self, owner: Option<&str>) -> u64 {
        owner
            .and_then(|o| self.last.get(o))
            .map_or(0, |last| last.saturating_add(1))
    }

    /// Keeps at most [`OWNERS_KEPT`] turns, more only for owners with builds going or waiting:
    /// past them, forgets the turn of the owner with nothing going or waiting whose builds went
    /// longest ago. `admitted` is the owner whose build is being let in.
    fn keep_bounded(&mut self, admitted: &str) {
        if self.last.len() <= OWNERS_KEPT {
            return;
        }
        let busy: BTreeSet<&str> = self
            .by
            .keys()
            .map(String::as_str)
            .chain(self.waiting.values().filter_map(|w| w.owner.as_deref()))
            .chain([admitted])
            .collect();
        let oldest = self
            .last
            .iter()
            .filter(|(owner, _)| !busy.contains(owner.as_str()))
            .min_by_key(|(_, turn)| **turn)
            .map(|(owner, _)| owner.clone());
        if let Some(oldest) = oldest {
            self.last.remove(&oldest);
        }
    }
}

/// The matcher builds of this process.
static BUILDS: Gate = Gate::new(IN_FLIGHT_BYTES, SMALL_BUILD_BYTES, SHARE_BYTES);

impl Gate {
    const fn new(room: usize, small: usize, share: usize) -> Self {
        Self {
            used: Mutex::new(Used {
                all: 0,
                by: BTreeMap::new(),
                waiting: BTreeMap::new(),
                next: 0,
                turns: 0,
                last: BTreeMap::new(),
                #[cfg(feature = "testing")]
                admitted: BTreeMap::new(),
            }),
            freed: Condvar::new(),
            room,
            small,
            share,
        }
    }

    /// Waits until `bytes` of `owner`'s are next in line and fit beside the builds going
    /// ([`Used::next_in_line`], [`Used::in_room`]; at once when they are under its small builds'
    /// bound, [`SMALL_BUILD_BYTES`] for the process's), then counts them while the permit lives.
    /// `None` once `until` passes first.
    fn enter(
        &self,
        bytes: usize,
        owner: Option<&str>,
        until: Option<Instant>,
    ) -> Option<Permit<'_>> {
        let bytes = bytes.min(self.room);
        let mut used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        if bytes >= self.small {
            let ticket = used.next;
            used.next = used.next.wrapping_add(1);
            used.waiting.insert(
                ticket,
                Waiting {
                    owner: owner.map(str::to_owned),
                    bytes,
                },
            );
            while used.next_in_line(self) != Some(ticket) || !used.in_room(bytes, self) {
                used = match until {
                    None => self
                        .freed
                        .wait(used)
                        .unwrap_or_else(PoisonError::into_inner),
                    Some(until) => {
                        let left = until.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            used.waiting.remove(&ticket);
                            drop(used);
                            // The line moved: the next may go.
                            self.freed.notify_all();
                            return None;
                        }
                        self.freed
                            .wait_timeout(used, left)
                            .unwrap_or_else(PoisonError::into_inner)
                            .0
                    }
                };
            }
            used.waiting.remove(&ticket);
            if let Some(owner) = owner {
                let turn = used.turns;
                used.turns = turn.wrapping_add(1);
                used.last.insert(owner.to_owned(), turn);
                used.keep_bounded(owner);
            }
        }
        used.all += bytes;
        if let Some(owner) = owner {
            *used.by.entry(owner.to_owned()).or_default() += bytes;
            #[cfg(feature = "testing")]
            {
                *used.admitted.entry(owner.to_owned()).or_default() += bytes;
            }
        }
        let others = !used.waiting.is_empty();
        drop(used);
        if others {
            // The next in line may fit too.
            self.freed.notify_all();
        }
        Some(Permit {
            gate: self,
            bytes,
            owner: owner.map(str::to_owned),
        })
    }
}

/// A build's place in a [`Gate`], freed when it is dropped.
struct Permit<'a> {
    gate: &'a Gate,
    bytes: usize,
    owner: Option<String>,
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut used = self
            .gate
            .used
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        used.all = used.all.saturating_sub(self.bytes);
        if let Some(owner) = &self.owner
            && let Some(own) = used.by.get_mut(owner)
        {
            *own = own.saturating_sub(self.bytes);
            if *own == 0 {
                used.by.remove(owner);
            }
        }
        drop(used);
        self.gate.freed.notify_all();
    }
}

/// The room `owner`'s builds hold in this process, taken in pieces of `piece` bytes for as long as
/// the process lets in more without waiting, held until it is dropped: a test's tenant whose builds
/// take all the room it may have.
#[cfg(feature = "testing")]
#[must_use]
pub fn occupy(owner: &str, piece: usize) -> Occupied {
    let piece = piece.max(SMALL_BUILD_BYTES);
    let mut permits = Vec::new();
    while permits.len() <= IN_FLIGHT_BYTES / piece {
        match BUILDS.enter(piece, Some(owner), Some(Instant::now())) {
            Some(permit) => permits.push(permit),
            None => break,
        }
    }
    Occupied(permits)
}

/// The bytes of `owner`'s builds the process's matcher builds took, ever: whose builds they were,
/// for a test.
#[cfg(feature = "testing")]
#[must_use]
pub fn admitted(owner: &str) -> usize {
    BUILDS
        .used
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .admitted
        .get(owner)
        .copied()
        .unwrap_or(0)
}

/// The room [`occupy`] holds, freed when it is dropped.
#[cfg(feature = "testing")]
pub struct Occupied(Vec<Permit<'static>>);

#[cfg(feature = "testing")]
impl Occupied {
    /// The bytes it holds.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.0.iter().map(|p| p.bytes).sum()
    }
}

/// `owner`'s whole share of the process's matcher builds, counted as its own and not as room the
/// builds take, until it is dropped: a test's workspace whose builds wait for room until their
/// deadline, while the builds of the tests beside it go as before ([`occupy`] fills the room every
/// test shares).
#[cfg(feature = "testing")]
#[must_use]
pub fn hold_share(owner: &str) -> HeldShare {
    let mut used = BUILDS.used.lock().unwrap_or_else(PoisonError::into_inner);
    *used.by.entry(owner.to_owned()).or_default() += BUILDS.share;
    HeldShare(owner.to_owned())
}

/// The share [`hold_share`] holds, given back when it is dropped.
#[cfg(feature = "testing")]
pub struct HeldShare(String);

#[cfg(feature = "testing")]
impl Drop for HeldShare {
    fn drop(&mut self) {
        let mut used = BUILDS.used.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(own) = used.by.get_mut(&self.0) {
            *own = own.saturating_sub(BUILDS.share);
            if *own == 0 {
                used.by.remove(&self.0);
            }
        }
        drop(used);
        BUILDS.freed.notify_all();
    }
}

/// Why a redactor holds no matcher for its values, so withholds whatever it filters.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Unbuilt {
    /// Its values' patterns pass `budget`: `bytes` and `patterns` are what it had counted when it
    /// stopped.
    Budget {
        /// The bytes counted.
        bytes: usize,
        /// The patterns counted.
        patterns: usize,
        /// The bound they passed.
        budget: Budget,
    },
    /// Its matcher could not be built (the error).
    Matcher(String),
    /// Its values were not read and built within this long ([`Redactor::withheld`]: the caller
    /// bounds the reading).
    Deadline(std::time::Duration),
}

impl std::fmt::Display for Unbuilt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.say(f, "the secret values")
    }
}

impl Unbuilt {
    /// Why, saying whose values they are: "the secret values of `whose` …", as
    /// [`Display`](std::fmt::Display) says it of no one. Past the budget, it says what was counted
    /// when the count stopped too.
    #[must_use]
    pub fn of(&self, whose: &str) -> String {
        let mut said = String::new();
        // Writing to a `String` does not fail.
        let _ = self.say(&mut said, &format!("the secret values of {whose}"));
        said
    }

    /// Says why `values` (who they are) were not built into a filter.
    fn say(&self, out: &mut impl std::fmt::Write, values: &str) -> std::fmt::Result {
        match self {
            Self::Budget {
                bytes,
                patterns,
                budget,
            } => write!(
                out,
                "{values} pass the filter's budget ({} bytes of patterns, or {} patterns; {bytes} \
                 bytes in {patterns} patterns counted)",
                budget.bytes, budget.patterns
            ),
            Self::Matcher(_) => write!(out, "{values} could not be built into a filter"),
            Self::Deadline(after) => write!(
                out,
                "{values} were not read and built into a filter within {} s",
                after.as_secs()
            ),
        }
    }
}

/// What a redactor that could not be built gives instead of the text it filters.
fn withheld_text(why: &Unbuilt) -> String {
    format!("[text withheld: {why}]")
}

/// Every form of `value` the redactor hides: as it is; its base64, standard and URL-safe, padded
/// and not; its hex in lower and upper case, on one line (`.hex()`, `%x`; [`xxd_lines`] cuts it as
/// `xxd -p` does); and percent-encoded: everything but RFC 3986's unreserved characters, with
/// upper- or lower-case hex digits; with a space written `+`; with `!'()*` kept as they are; and
/// with `/` kept.
fn forms(value: &str) -> Vec<String> {
    let bytes = value.as_bytes();
    let engines = [
        base64::engine::general_purpose::STANDARD,
        base64::engine::general_purpose::STANDARD_NO_PAD,
        base64::engine::general_purpose::URL_SAFE,
        base64::engine::general_purpose::URL_SAFE_NO_PAD,
    ];
    let mut out = vec![value.to_owned()];
    out.extend(engines.iter().map(|e| e.encode(bytes)));
    out.push(hex(bytes, LOWER_HEX));
    out.push(hex(bytes, UPPER_HEX));
    out.push(percent(value, LOWER_HEX));
    out.push(url_encode(value));
    out.push(percent_keeping(value, UPPER_HEX, b"", true));
    out.push(percent_keeping(value, UPPER_HEX, b"!'()*", false));
    out.push(percent_keeping(value, UPPER_HEX, b"/", false));
    out.sort();
    out.dedup();
    out
}

/// Hex digits, lower case.
const LOWER_HEX: &[u8; 16] = b"0123456789abcdef";

/// Hex digits, upper case.
const UPPER_HEX: &[u8; 16] = b"0123456789ABCDEF";

/// `bytes` as hex, two digits from `digits` a byte.
fn hex(bytes: &[u8], digits: &[u8; 16]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(digits[usize::from(b >> 4)]));
        out.push(char::from(digits[usize::from(b & 0x0f)]));
    }
    out
}

/// The widths tools wrap base64 at when they print it: PEM's 64 columns and MIME's 76.
const WRAPS: [usize; 2] = [64, 76];

/// The hex digits `xxd -p` prints a line: 30 bytes.
const XXD_COLUMNS: usize = 60;

/// Whether `line` is a PEM armor line (`-----BEGIN …-----` or `-----END …-----`): every block of
/// its kind has it, so it hides nothing.
fn armor(line: &str) -> bool {
    (line.starts_with("-----BEGIN ") || line.starts_with("-----END ")) && line.ends_with("-----")
}

/// Whether `line` is markup only (`<servers>`, `</server>`) or a section header (`[default]`):
/// every file of its format has such lines, so they hide nothing. A tag with an attribute (an `=`
/// or a quote inside it) is not markup only: its values may be secrets ([`attributes`]).
fn structure(line: &str) -> bool {
    if line.starts_with('[') && line.ends_with(']') {
        return !line.contains(['"', '\'', ',']);
    }
    if line.starts_with('<') && line.ends_with('>') {
        let mut inside = false;
        return line.chars().all(|c| match c {
            '<' => {
                inside = true;
                true
            }
            '>' => {
                inside = false;
                true
            }
            '=' | '"' | '\'' => false,
            c => inside || c.is_whitespace(),
        });
    }
    false
}

/// The words a key that names a secret holds, as the start or the end of one of its words
/// (`DB_PASSWORD`, `apiKey`, `passwd`, `credentials`, `MYSQLPWD`, `APP_CREDS`, `NONCE_SALT`,
/// `WALLET_SEED`, `WALLET_MNEMONIC`, `private`, `APP_DSN`). It errs toward hiding: a word such as
/// `monkey` counts too, which makes a value a pattern of its own wherever it is printed (see the
/// module documentation).
const SECRET_WORDS: [&str; 16] = [
    "password",
    "pass",
    "pwd",
    "pw",
    "pin",
    "secret",
    "token",
    "key",
    "auth",
    "credential",
    "cred",
    "salt",
    "seed",
    "mnemonic",
    "private",
    "dsn",
];

/// Whether `key` names a secret: one of its words (cut at anything but a letter or a digit, and
/// where a lower-case letter meets an upper-case one) starts or ends with one of [`SECRET_WORDS`].
fn names_a_secret(key: &str) -> bool {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut lower = false;
    for c in key.chars() {
        if !c.is_ascii_alphanumeric() || (lower && c.is_ascii_uppercase()) {
            words.push(std::mem::take(&mut word));
        }
        lower = c.is_ascii_lowercase() || c.is_ascii_digit();
        if c.is_ascii_alphanumeric() {
            word.push(c.to_ascii_lowercase());
        }
    }
    words.push(word);
    words.iter().any(|word| {
        SECRET_WORDS
            .iter()
            .any(|secret| word.starts_with(secret) || word.ends_with(secret))
    })
}

/// Whether a short value holds nothing a secret could be: none, a flag (`true`, `no`, `null`) or
/// a YAML block's indicator (`|`, `>-`), whose lines follow.
fn says_nothing(value: &str) -> bool {
    const FLAGS: [&str; 7] = ["true", "false", "yes", "no", "on", "off", "null"];
    value.is_empty()
        || FLAGS.iter().any(|flag| value.eq_ignore_ascii_case(flag))
        || value.strip_prefix(['|', '>']).is_some_and(|rest| {
            rest.bytes()
                .all(|b| matches!(b, b'-' | b'+') || b.is_ascii_digit())
        })
}

/// The quoted attributes of the tags in `line` (`name="value"` or `name='value'`), as (name,
/// value).
fn attributes(line: &str) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    let mut inside = false;
    let mut at = 0;
    while let Some(c) = line.get(at..).and_then(|rest| rest.chars().next()) {
        match c {
            '<' => inside = true,
            '>' => inside = false,
            '=' if inside => {
                let name = line.get(..at).unwrap_or_default().trim_end();
                let start = name
                    .char_indices()
                    .rev()
                    .find(|&(_, ch)| {
                        !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':'))
                    })
                    .map_or(0, |(i, ch)| i + ch.len_utf8());
                let after = line.get(at + 1..).unwrap_or_default().trim_start();
                let quoted = after
                    .chars()
                    .next()
                    .filter(|q| matches!(q, '"' | '\''))
                    .and_then(|q| after.get(1..)?.split_once(q));
                if let Some((value, rest)) = quoted {
                    out.push((name.get(start..).unwrap_or_default(), value));
                    at = line.len() - rest.len();
                    continue;
                }
            }
            _ => {}
        }
        at += c.len_utf8();
    }
    out
}

/// Whether `key` reads as a key: letters, digits and `_-./`, at least one.
fn key_like(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/'))
}

/// `text` without the double or single quotes around it, if it has them.
fn unquoted(text: &str) -> &str {
    ['"', '\'']
        .into_iter()
        .find_map(|q| text.strip_prefix(q).and_then(|t| t.strip_suffix(q)))
        .unwrap_or(text)
}

/// A line's key and value part ([`shaped`]).
struct Shape<'a> {
    /// The key, or the tag of `<tag>value</tag>`.
    key: &'a str,
    /// The value part as written after the key, without the white space around it ([`read_value`]
    /// reads it); empty for a key with no value.
    value: &'a str,
}

/// The key and value part of a line shaped `<tag>value</tag>`, `"key": value`, `key: value` or
/// `key=value` (after a list's `- ` or an `export `); `None` when the line has no such shape.
fn shaped(line: &str) -> Option<Shape<'_>> {
    if let Some(rest) = line.strip_prefix('<') {
        let open = rest.find('>')?;
        let tag = rest[..open].split_whitespace().next()?;
        let close = format!("</{tag}>");
        return rest[open + 1..]
            .strip_suffix(close.as_str())
            .map(|value| Shape {
                key: tag,
                value: value.trim(),
            });
    }
    if let Some(rest) = line.strip_prefix('"') {
        let end = rest.find('"')?;
        let value = rest[end + 1..].trim_start().strip_prefix(':')?.trim();
        return Some(Shape {
            key: &rest[..end],
            value,
        });
    }
    let line = line.strip_prefix("- ").unwrap_or(line);
    let line = line.strip_prefix("export ").unwrap_or(line);
    if let Some(key) = line.strip_suffix(':')
        && key_like(unquoted(key))
    {
        return Some(Shape {
            key: unquoted(key),
            value: "",
        });
    }
    if let Some((key, value)) = line.split_once(": ")
        && key_like(unquoted(key.trim()))
    {
        return Some(Shape {
            key: unquoted(key.trim()),
            value: value.trim(),
        });
    }
    let (key, value) = line.split_once('=')?;
    let value = value.trim();
    (key_like(key.trim()) && !value.is_empty() && !value.starts_with('=')).then(|| Shape {
        key: key.trim(),
        value,
    })
}

/// The text between the quotes of a value that is one quoted string (`"…"` or `'…'`), with nothing
/// after it but a comma or a `# comment`, and its quote. YAML's `''` and an escaped `\"` do not end
/// it.
fn quoted(value: &str) -> Option<(&str, char)> {
    let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let body = &value[1..];
    let mut from = 0;
    let end = loop {
        let at = from + body.get(from..)?.find(quote)?;
        let after = &body[at + 1..];
        if quote == '\'' && after.starts_with('\'') {
            from = at + 2;
            continue;
        }
        let escapes = body[..at].bytes().rev().take_while(|b| *b == b'\\').count();
        if quote == '"' && escapes % 2 == 1 {
            from = at + 1;
            continue;
        }
        break at;
    };
    let rest = body[end + 1..].trim_start();
    let rest = rest.strip_prefix(',').unwrap_or(rest).trim_start();
    (rest.is_empty() || rest.starts_with('#')).then(|| (&body[..end], quote))
}

/// A value part as written after its key, read: the text it stands for, and every form a log may
/// print it in. A quoted value ([`quoted`]): as printed between its quotes and as read (YAML's `''`
/// as `'`, a double-quoted value's escapes undone). Any other: as written, and without a trailing
/// comma or ` # comment`.
fn read_value(value: &str) -> (String, Vec<String>) {
    let value = value.trim();
    if let Some((inner, quote)) = quoted(value) {
        let read = if quote == '\'' {
            inner.replace("''", "'")
        } else if inner.contains('\\') {
            serde_json::from_str::<String>(&format!("\"{inner}\""))
                .unwrap_or_else(|_| inner.to_owned())
        } else {
            inner.to_owned()
        };
        let mut forms = vec![inner.to_owned()];
        if read != inner {
            forms.push(read.clone());
        }
        return (read, forms);
    }
    let uncommented = [" #", "\t#"]
        .iter()
        .filter_map(|mark| value.find(mark))
        .min()
        .map_or(value, |at| &value[..at]);
    let bare = uncommented.trim_end();
    let bare = bare.strip_suffix(',').unwrap_or(bare).trim_end();
    let mut forms = vec![value.to_owned()];
    if bare != value {
        forms.push(bare.to_owned());
    }
    (bare.to_owned(), forms)
}

/// Whether a value of a key that names no secret is shaped like one: a credential the shape
/// scrubber knows ([`key_at`]) as the whole of it; a token (no white space, and a run of at least
/// 16 letters and digits holding both); a URL whose authority holds a password; or settings one of
/// which names a secret (`Server=db;Password=…`).
fn secret_shaped(value: &str) -> bool {
    let bytes = value.as_bytes();
    if !bytes.is_empty() && key_at(bytes, 0) == Some(bytes.len()) {
        return true;
    }
    if !value.contains(char::is_whitespace) {
        let (mut run, mut letter, mut digit) = (0, false, false);
        for b in bytes {
            if b.is_ascii_alphanumeric() {
                run += 1;
                letter |= b.is_ascii_alphabetic();
                digit |= b.is_ascii_digit();
                if run >= 16 && letter && digit {
                    return true;
                }
            } else {
                (run, letter, digit) = (0, false, false);
            }
        }
    }
    if let Some((_, rest)) = value.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if authority
            .rsplit_once('@')
            .is_some_and(|(user, _)| user.contains(':'))
        {
            return true;
        }
    }
    value.split([';', '&', ',', '?', ' ', '\t']).any(|piece| {
        piece
            .split_once(['=', ':'])
            .is_some_and(|(key, setting)| !setting.trim().is_empty() && names_a_secret(key.trim()))
    })
}

/// What a value part hides, into `out`; answers whether its line must be hidden whole instead. A
/// value of a key that names a secret (`named`) or shaped like one ([`secret_shaped`]) is hidden on
/// its own, in every form a log may print it ([`read_value`]), with the credential after a scheme
/// (`Bearer …`) and, for a value that spans lines once read, what each of its lines hides; its line
/// whole when every form is under [`MIN_REDACT_BYTES`] and it could be a secret (`password:
/// hunter2`). Any other value is not a pattern of its own: a line that holds one of at least
/// [`MIN_REDACT_BYTES`] is hidden whole, so a common value (`production`) printed on its own is
/// kept.
fn value_part(named: bool, value: &str, out: &mut Vec<String>) -> bool {
    let (bare, mut forms) = read_value(value);
    if !named && !secret_shaped(&bare) {
        return bare.len() >= MIN_REDACT_BYTES;
    }
    if named
        && let Some((scheme, credential)) = bare.split_once(' ')
        && !scheme.is_empty()
        && scheme.bytes().all(|b| b.is_ascii_alphabetic())
        && !credential.trim().contains(char::is_whitespace)
    {
        forms.push(credential.trim().to_owned());
    }
    if bare.contains('\n') {
        text_parts(&bare, out);
    }
    forms.retain(|form| form.len() >= MIN_REDACT_BYTES);
    let short = forms.is_empty();
    out.extend(forms);
    short && !says_nothing(&bare)
}

/// What one line of a value that spans lines hides, without the white space around it, into `out`:
/// nothing for a line under [`MIN_REDACT_BYTES`], PEM armor, markup only or a header. For a
/// [`shaped`] line and each quoted attribute of a tag ([`attributes`]): what its value part hides
/// ([`value_part`]: the value itself only for a key that names a secret, or a value shaped like
/// one; the line whole otherwise), the key and its punctuation, which every file of the format
/// shares, never on their own. A line with no such shape (a token) is hidden whole, and a list
/// item's bare value too (`- item`, a JSON string). `after_name` says the line before was a `name`
/// or `key` that names a secret, whose `value` this line may be (`- name: DB_PASSWORD`, `value:
/// …`); answers whether this line is one.
fn line_parts(line: &str, after_name: bool, out: &mut Vec<String>) -> bool {
    let line = line.trim();
    if line.len() < MIN_REDACT_BYTES || armor(line) || structure(line) {
        return false;
    }
    let attributes = if line.starts_with('<') {
        attributes(line)
    } else {
        Vec::new()
    };
    let shape = shaped(line);
    if attributes.is_empty() && shape.is_none() {
        if let Some(item) = line
            .strip_prefix("- ")
            .or_else(|| quoted(line).map(|_| line))
        {
            let (_, forms) = read_value(item);
            out.extend(forms.into_iter().filter(|f| f.len() >= MIN_REDACT_BYTES));
        }
        out.push(line.to_owned());
        return false;
    }
    let is_name_field =
        |key: &str| key.eq_ignore_ascii_case("name") || key.eq_ignore_ascii_case("key");
    let secret_name = attributes
        .iter()
        .any(|(name, value)| is_name_field(name) && names_a_secret(value));
    let mut whole = false;
    for (name, value) in &attributes {
        let named = names_a_secret(name) || (secret_name && name.eq_ignore_ascii_case("value"));
        whole |= value_part(named, value, out);
    }
    let mut names_next = false;
    if let Some(Shape { key, value }) = shape {
        let named = names_a_secret(key) || (after_name && key.eq_ignore_ascii_case("value"));
        whole |= value_part(named, value, out);
        names_next = is_name_field(key) && names_a_secret(&read_value(value).0);
    }
    if whole {
        out.push(line.to_owned());
    }
    names_next
}

/// What each line of `text` hides ([`line_parts`]), a `name` line's answer carried to the next.
fn text_parts(text: &str, out: &mut Vec<String>) {
    let mut after_name = false;
    for line in text.lines() {
        after_name = line_parts(line, after_name, out);
    }
}

/// Every text the redactor hides for `value`, each in all its [`forms`]. A log keeps one line per
/// entry and filters each on its own, so beside the whole value: what each line of a value that
/// spans lines hides ([`line_parts`]; a file ending in a newline spans lines too: its one line is
/// not the value); and the value's standard base64 cut at [`WRAPS`] columns, as tools that wrap it
/// print it. A line, a value part or a chunk under [`MIN_REDACT_BYTES`] is not hidden on its own.
fn parts(value: &str) -> Vec<String> {
    let mut out = forms(value);
    if value.contains('\n') {
        let mut lines = Vec::new();
        text_parts(value, &mut lines);
        for line in lines {
            out.extend(forms(&line));
        }
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(value.as_bytes());
    for width in WRAPS {
        if encoded.len() > width {
            out.extend(
                (0..encoded.len())
                    .step_by(width)
                    .filter_map(|at| encoded.get(at..encoded.len().min(at + width)))
                    .map(str::to_owned),
            );
        }
    }
    out
}

/// `value`'s hex, lower and upper case (`xxd -p -u`), cut at [`XXD_COLUMNS`] digits as `xxd -p`
/// prints it, a line a log filters on its own; a piece of fewer than [`MIN_REDACT_BYTES`] bytes is
/// not hidden on its own. For a plain value and a held secret, as [`shifted`]: a value made of
/// pieces is not cut (its pieces would cost some 4 MiB of patterns for 1 MiB). The lines are cut
/// from the value's first byte, so a secret printed by `xxd -p` with other bytes before it (a file
/// that holds it, a value made of pieces) is hidden where its hex is whole on one line, not where a
/// line break falls inside it.
fn xxd_lines(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    for digits in [LOWER_HEX, UPPER_HEX] {
        let hex = hex(value.as_bytes(), digits);
        if hex.len() > XXD_COLUMNS {
            out.extend(
                (0..hex.len())
                    .step_by(XXD_COLUMNS)
                    .filter_map(|at| hex.get(at..hex.len().min(at + XXD_COLUMNS)))
                    .filter(|piece| piece.len() >= 2 * MIN_REDACT_BYTES)
                    .map(str::to_owned),
            );
        }
    }
    out
}

/// The base64 of `value`, standard and URL-safe, wherever it sits inside the base64 of a longer
/// text that holds it: a value made of pieces that holds a secret, and any text that holds a plain
/// secret (a registry's `auth` field, `base64(user:password)`; a `.env` file encoded whole; a
/// token's claim). Base64 encodes three bytes at a time from the start of the whole, so `value`'s
/// own encoding is in the whole's only where it starts a group of three: about one placement in
/// three. Its whole groups from each of the three places a group may start in it are there wherever
/// it sits, so all of it is hidden but at most two bytes at each end, which may show. Each such run
/// of groups covers at least `floor` of the value's bytes: [`MIN_REDACT_BYTES`] for a plain value
/// (for an 8-byte value a run of 6 matched unrelated base64), so one of 8 bytes has none, and one
/// of 9 or 10 bytes has them from one or two of the three places only; [`HELD_RUN_BYTES`] for a
/// held secret, so one of 8 to 10 bytes has them from all three. Base64 wrapped at columns is not
/// covered where a line break falls inside the value's groups.
fn shifted(value: &str, floor: usize) -> Vec<String> {
    let bytes = value.as_bytes();
    let wholes: Vec<&[u8]> = (0..3)
        .filter_map(|skip| {
            let rest = bytes.get(skip..)?;
            rest.get(..rest.len() / 3 * 3)
        })
        .filter(|whole| whole.len() >= floor)
        .collect();
    [
        base64::engine::general_purpose::STANDARD_NO_PAD,
        base64::engine::general_purpose::URL_SAFE_NO_PAD,
    ]
    .iter()
    .flat_map(|engine| wholes.iter().map(move |whole| engine.encode(whole)))
    .collect()
}

/// The fewest of a held secret's bytes that one of its [`shifted`] runs covers: two groups. The
/// value made of pieces that holds it has no runs of its own ([`Redactor::with_pieces`]), so the
/// secret's are all that hide it in that value's base64 wherever it sits; with a plain value's
/// floor ([`MIN_REDACT_BYTES`]), one of 8 to 10 bytes would be shown whole at two of the three
/// places it may start.
const HELD_RUN_BYTES: usize = 6;

/// Percent-encoding of everything but RFC 3986's unreserved characters (upper-case hex).
fn url_encode(value: &str) -> String {
    percent(value, UPPER_HEX)
}

/// Percent-encoding of everything but RFC 3986's unreserved characters, its hex digits from `hex`:
/// some encoders write them in lower case. Only the digits: lower-casing the whole encoded value
/// would miss one with capitals.
fn percent(value: &str, hex: &[u8; 16]) -> String {
    percent_keeping(value, hex, b"", false)
}

/// Percent-encoding of everything but RFC 3986's unreserved characters and `keep`, its hex digits
/// from `hex`, a space written `+` where `plus`. An encoder that keeps more as it is, or writes a
/// space as `+`, prints a value no other form matches.
fn percent_keeping(value: &str, hex: &[u8; 16], keep: &[u8], plus: bool) -> String {
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') || keep.contains(&b)
        {
            out.push(char::from(b));
        } else if plus && b == b' ' {
            out.push('+');
        } else {
            out.push('%');
            out.push(char::from(hex[usize::from(b >> 4)]));
            out.push(char::from(hex[usize::from(b & 0x0f)]));
        }
    }
    out
}

/// The patterns of a redactor for `values`, `made` and `held` ([`Redactor::with_pieces`]), and the
/// label of each: each value's [`parts`], and its [`xxd_lines`] and [`shifted`] forms unless it is
/// one of `made` (a held secret's runs from [`HELD_RUN_BYTES`]); values and forms under
/// [`MIN_REDACT_BYTES`] skipped, a form already seen given once, with the label of the first value
/// that has it. They are counted as they are made: past `budget`, by their bytes or their number,
/// what was counted when it stopped.
fn patterns<'a>(
    values: impl IntoIterator<Item = (&'a str, &'a SecretValue)>,
    made: impl IntoIterator<Item = (&'a str, &'a SecretValue)>,
    held: impl IntoIterator<Item = (&'a str, &'a SecretValue)>,
    budget: Budget,
) -> Result<(Vec<String>, Vec<String>), Unbuilt> {
    let mut patterns: Vec<String> = Vec::new();
    let mut labels: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut bytes = 0_usize;
    // The fewest bytes a run of its whole base64 groups covers, for each; none for `made`.
    let values = values
        .into_iter()
        .map(|(name, value)| (name, value, Some(MIN_REDACT_BYTES)));
    let made = made.into_iter().map(|(name, value)| (name, value, None));
    let held = held
        .into_iter()
        .map(|(name, value)| (name, value, Some(HELD_RUN_BYTES)));
    for (name, value, runs) in values.chain(made).chain(held) {
        if value.expose().len() < MIN_REDACT_BYTES {
            continue;
        }
        let mut forms = parts(value.expose());
        if let Some(floor) = runs {
            forms.extend(xxd_lines(value.expose()));
            forms.extend(shifted(value.expose(), floor));
        }
        for form in forms {
            if form.len() >= MIN_REDACT_BYTES && seen.insert(form.clone()) {
                bytes += form.len();
                patterns.push(form);
                labels.push(format!("[redacted:{name}]"));
                if bytes > budget.bytes || patterns.len() > budget.patterns {
                    return Err(Unbuilt::Budget {
                        bytes,
                        patterns: patterns.len(),
                        budget,
                    });
                }
            }
        }
    }
    Ok((patterns, labels))
}

impl Redactor {
    /// A redactor for `(name, value)` pairs: each value, each line of one that spans lines, and
    /// their encodings ([`parts`]), each value's hex as `xxd -p` prints it ([`xxd_lines`]), and
    /// each value in the base64 of a text that holds it wherever it sits ([`shifted`]). Values,
    /// lines and forms under [`MIN_REDACT_BYTES`] are skipped.
    #[must_use]
    pub fn new<'a>(values: impl IntoIterator<Item = (&'a str, &'a SecretValue)>) -> Self {
        Self::with_held(values, std::iter::empty())
    }

    /// A redactor for `values`, as [`Self::new`], and for `held`: the secrets that values made of
    /// text and secrets hold (a variable that references one, a plain file with `render: true`),
    /// each hidden as a value is, so in that value's base64 wherever it sits in it too
    /// ([`shifted`]).
    #[must_use]
    pub fn with_held<'a>(
        values: impl IntoIterator<Item = (&'a str, &'a SecretValue)>,
        held: impl IntoIterator<Item = (&'a str, &'a SecretValue)>,
    ) -> Self {
        Self::with_pieces(values, std::iter::empty(), held)
    }

    /// A redactor for `values` and `held`, as [`Self::with_held`], and for `made`: values made of
    /// text and secrets, each of whose secrets is in `held`. Each is hidden as a value is, but not
    /// in the base64 of a longer text wherever it sits ([`shifted`]), nor its hex cut as `xxd -p`
    /// prints it ([`xxd_lines`]): that would cost up to 8 MiB of patterns for a value of 1 MiB. The
    /// secrets it holds are hidden there, each but at most two bytes at each end
    /// ([`HELD_RUN_BYTES`]), which the value's own runs would have hidden too, and one under
    /// [`MIN_REDACT_BYTES`] not at all. It is built within [`Budget::DEFAULT`] ([`Self::within`]).
    #[must_use]
    pub fn with_pieces<'a>(
        values: impl IntoIterator<Item = (&'a str, &'a SecretValue)>,
        made: impl IntoIterator<Item = (&'a str, &'a SecretValue)>,
        held: impl IntoIterator<Item = (&'a str, &'a SecretValue)>,
    ) -> Self {
        Self::within(values, made, held, Budget::DEFAULT)
    }

    /// A redactor for `values`, `made` and `held`, as [`Self::with_pieces`], within `budget`: its
    /// patterns are counted as each value's are made, before anything is built, and past the budget
    /// it builds nothing. A redactor that was not built, past its budget or because its matcher
    /// could not be built, withholds whatever it filters ([`Self::unbuilt`]).
    #[must_use]
    pub fn within<'a>(
        values: impl IntoIterator<Item = (&'a str, &'a SecretValue)>,
        made: impl IntoIterator<Item = (&'a str, &'a SecretValue)>,
        held: impl IntoIterator<Item = (&'a str, &'a SecretValue)>,
        budget: Budget,
    ) -> Self {
        Self::within_room(&BUILDS, None, values, made, held, budget)
    }

    /// [`Self::within`] for `room`'s owner (a workspace): its matcher is built when there is room
    /// beside the builds going in the process and among the owner's own, which take at most
    /// [`SHARE_BYTES`] at once, so one tenant's builds never hold another's back. It waits no
    /// longer than `room` allows: past that, it builds nothing and withholds
    /// ([`Unbuilt::Deadline`]).
    #[must_use]
    pub fn within_for<'a>(
        room: &Room,
        values: impl IntoIterator<Item = (&'a str, &'a SecretValue)>,
        made: impl IntoIterator<Item = (&'a str, &'a SecretValue)>,
        held: impl IntoIterator<Item = (&'a str, &'a SecretValue)>,
        budget: Budget,
    ) -> Self {
        Self::within_room(&BUILDS, Some(room), values, made, held, budget)
    }

    /// [`Self::within`], its matcher built when there is room for it in `gate`, within `room`'s
    /// owner's share and wait when there is one.
    fn within_room<'a>(
        gate: &Gate,
        room: Option<&Room>,
        values: impl IntoIterator<Item = (&'a str, &'a SecretValue)>,
        made: impl IntoIterator<Item = (&'a str, &'a SecretValue)>,
        held: impl IntoIterator<Item = (&'a str, &'a SecretValue)>,
        budget: Budget,
    ) -> Self {
        match patterns(values, made, held, budget) {
            Ok((patterns, labels)) if patterns.is_empty() => {
                Self::assemble(&patterns, labels, None, budget)
            }
            Ok((patterns, labels)) => {
                let until = room.and_then(|room| room.until);
                let Some(entered) = gate.enter(
                    patterns.iter().map(String::len).sum(),
                    room.map(|room| room.owner.as_str()),
                    until.map(|(at, _)| at),
                ) else {
                    let waited = until.map_or(Duration::ZERO, |(_, wait)| wait);
                    return Self::withholding(Unbuilt::Deadline(waited), budget);
                };
                let built = Self::matcher(&patterns);
                drop(entered);
                Self::assemble(&patterns, labels, Some(built), budget)
            }
            Err(why) => Self::withholding(why, budget),
        }
    }

    /// A redactor of no value that withholds whatever it filters, saying why: for a caller whose
    /// values were not read in time ([`Unbuilt::Deadline`]).
    #[must_use]
    pub fn withheld(why: Unbuilt) -> Self {
        Self::withholding(why, Budget::DEFAULT)
    }

    /// A redactor that withholds whatever it filters, saying why.
    fn withholding(why: Unbuilt, budget: Budget) -> Self {
        Self {
            matcher: None,
            labels: Vec::new(),
            longest: 0,
            unbuilt: Some(why),
            budget,
            memory: 0,
        }
    }

    /// The matcher of `patterns`, or why it could not be built.
    fn matcher(patterns: &[String]) -> Result<AhoCorasick, String> {
        // Standard: the only kind that reports overlapping matches. A contiguous NFA, never the DFA
        // the builder picks for 100 patterns or fewer: that build follows each state's failure
        // chain for each byte the state has no transition on, without keeping what it found, so it
        // grows with the square of a value that repeats a short text (its wrapped base64 repeats
        // too, which keeps the patterns few); three such values of 64 KiB took over 18 minutes in a
        // debug build. A contiguous NFA is built in one pass and follows failure transitions as it
        // searches, which stays linear in the text. Should one not fit, a non-contiguous NFA.
        let build = |kind| {
            AhoCorasick::builder()
                .match_kind(MatchKind::Standard)
                .kind(Some(kind))
                .build(patterns)
        };
        build(AhoCorasickKind::ContiguousNFA)
            .or_else(|_| build(AhoCorasickKind::NoncontiguousNFA))
            .map_err(|e| e.to_string())
    }

    /// The redactor of `patterns`, labelled by `labels`, with `built` its matcher (`None`: no
    /// pattern), or, when that could not be built, one that withholds whatever it filters (an empty
    /// one would hide nothing).
    fn assemble(
        patterns: &[String],
        labels: Vec<String>,
        built: Option<Result<AhoCorasick, String>>,
        budget: Budget,
    ) -> Self {
        let longest = patterns.iter().map(String::len).max().unwrap_or(0);
        let matcher = match built {
            None => None,
            Some(Ok(matcher)) => Some(matcher),
            Some(Err(e)) => return Self::withholding(Unbuilt::Matcher(e), budget),
        };
        let memory = matcher.as_ref().map_or(0, AhoCorasick::memory_usage)
            + labels.capacity() * std::mem::size_of::<String>()
            + labels.iter().map(String::capacity).sum::<usize>();
        Self {
            matcher,
            labels,
            longest,
            unbuilt: None,
            budget,
            memory,
        }
    }

    /// Whether a value is too short to be hidden (the caller warns, decision 27).
    #[must_use]
    pub fn too_short(value: &SecretValue) -> bool {
        value.expose().len() < MIN_REDACT_BYTES
    }

    /// Whether there is nothing to redact: no value, and nothing withheld.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.matcher.is_none() && self.unbuilt.is_none()
    }

    /// Why its values were not built into a matcher, so it withholds whatever it filters, or `None`
    /// when they were.
    #[must_use]
    pub fn unbuilt(&self) -> Option<&Unbuilt> {
        self.unbuilt.as_ref()
    }

    /// The heap bytes it holds: its matcher and its labels, counted when it was built (what a cache
    /// of redactors weighs them by). About 11 bytes for each byte of patterns, so at most about 370
    /// MB within [`Budget::DEFAULT`]; none for one that was not built.
    #[must_use]
    pub fn memory(&self) -> usize {
        self.memory
    }

    /// `text` with every secret replaced; withheld, saying so, past [`MATCHES`] matches.
    #[must_use]
    pub fn redact(&self, text: &str) -> String {
        let mut left = MATCHES;
        self.redact_within(text, &mut left).unwrap_or_else(too_many)
    }

    /// [`Self::redact`], counting the matches it looks through off `left`, which the texts of one
    /// page share: `None` once `left` runs out, and matching stopped there. The caller withholds
    /// this text and the rest of the page then ([`past_matches`]).
    #[must_use]
    pub fn redact_within(&self, text: &str, left: &mut usize) -> Option<String> {
        if let Some(why) = &self.unbuilt {
            return Some(withheld_text(why));
        }
        if self.matcher.is_none() {
            return Some(text.to_owned());
        }
        let mut found = Vec::new();
        if !self.matches(text, &mut found, left) {
            return None;
        }
        Some(replace(text, &merge(found)))
    }

    /// `text` with every value of this redactor and of `other` replaced, as one redactor of both
    /// would hide them (spec 082 / H61: a workspace's values, built once, and those of the
    /// resources a step acts on), overlaps between the two included.
    #[must_use]
    pub fn redact_with(&self, other: &Self, text: &str) -> String {
        if let Some(why) = self.unbuilt.as_ref().or(other.unbuilt.as_ref()) {
            return withheld_text(why);
        }
        let mut found = Vec::new();
        let mut left = MATCHES;
        if !(self.matches(text, &mut found, &mut left)
            && other.matches(text, &mut found, &mut left))
        {
            return too_many();
        }
        replace(text, &merge(found))
    }

    /// What a log keeps of `text` cut to at most `max` bytes, on a character boundary (spec 082 /
    /// H61): [`scrub_key_shapes`] of [`Self::redact_with`], cut where `text` is cut, never where
    /// its filtered form is. Each stage says where it replaces, and only what comes from
    /// `text[..max]` is kept: a value or a shape that starts before the cut is kept as its marker,
    /// whole, however far past the cut it runs, and a value hidden ahead of the cut, shrunk to its
    /// marker, pulls in no text from past the cut. So `text` must hold whole every value and shape
    /// that starts before the cut: read it past the cut by the longest of them. The result, plain
    /// text and markers only, is then cut to `max` bytes, which keeps less, never part of a value.
    /// A `text` shorter than `max` is kept whole once filtered, unless its markers make it longer
    /// than `max` (cut to `text`'s length, a marker longer than its value would cut the line's
    /// tail). With `usize::MAX`, it is the whole filter.
    #[must_use]
    pub fn filter_cut(&self, other: &Self, text: &str, max: usize) -> String {
        let mut left = MATCHES;
        self.filter_cut_within(other, text, max, &mut left)
            .unwrap_or_else(|| {
                let mut withheld = too_many();
                withheld.truncate(withheld.floor_char_boundary(max));
                withheld
            })
    }

    /// [`Self::filter_cut`], counting the matches it looks through off `left`, which the lines of
    /// one write share: `None` once `left` runs out, and matching stopped there. The caller
    /// withholds this line and the rest of the write then ([`past_matches`]).
    #[must_use]
    pub fn filter_cut_within(
        &self,
        other: &Self,
        text: &str,
        max: usize,
        left: &mut usize,
    ) -> Option<String> {
        if let Some(why) = self.unbuilt.as_ref().or(other.unbuilt.as_ref()) {
            // Withheld, saying why, at most `max` bytes as any result.
            let mut withheld = withheld_text(why);
            withheld.truncate(withheld.floor_char_boundary(max));
            return Some(withheld);
        }
        let cut = text.floor_char_boundary(max);
        let mut found = Vec::new();
        if !(self.matches(text, &mut found, left) && other.matches(text, &mut found, left)) {
            return None;
        }
        let (text, lands) = replace_cut(text, &merge(found), cut);
        let (mut text, lands) = SHAPES.iter().fold((text, lands), |(text, lands), spans| {
            replace_cut(&text, &spans(&text), lands)
        });
        text.truncate(text.floor_char_boundary(lands.min(max)));
        Some(text)
    }

    /// Every stretch of `text` this redactor's values match, overlapping ones included, added to
    /// `found`, each labelled as [`merge`] labels it. Overlapping matches are joined as they are
    /// found: values whose patterns nest (`a`×8 … `a`×1448) give a match of each at each byte of a
    /// run of `a`, which kept one by one took some 94 million spans for a line of 64 KiB. So what
    /// is kept grows with the text, never with the matches. At most `left` more matches are looked
    /// through, each counted off it: `false` when the text meets more, and matching stopped there
    /// ([`MATCHES`]), so its time is bounded too.
    fn matches<'a>(&'a self, text: &str, found: &mut Vec<Found<'a>>, left: &mut usize) -> bool {
        let Some(matcher) = &self.matcher else {
            return true;
        };
        let from = found.len();
        for m in matcher.find_overlapping_iter(text) {
            let Some(fewer) = left.checked_sub(1) else {
                return false;
            };
            *left = fewer;
            let mut stretch = Found {
                span: Span {
                    start: m.start(),
                    end: m.end(),
                    label: self.labels[m.pattern().as_usize()].as_str(),
                },
                lead: m.end(),
            };
            // Matches come by where they end, so those this one overlaps are the last kept.
            while found.len() > from
                && let Some(last) = found.last().copied()
                && stretch.span.start < last.span.end
                && last.span.start < stretch.span.end
            {
                found.pop();
                stretch = last.joined(stretch);
            }
            found.push(stretch);
        }
        true
    }

    /// A stream redactor over this redactor's values.
    #[must_use]
    pub fn stream(&self) -> RedactStream<'_> {
        RedactStream {
            redactor: self,
            pending: String::new(),
            over: false,
        }
    }
}

// ── the key-shape scrubber ──────────────────────────────────────────────────

/// What a credential found by its shape becomes.
pub const KEY_LABEL: &str = "[redacted:key]";
/// What a private key block becomes.
pub const PRIVATE_KEY_LABEL: &str = "[redacted:private-key]";

/// Prefixes that only begin a credential (common services' tokens and keys), each followed by at
/// least [`MIN_REDACT_BYTES`] token characters.
const KEY_PREFIXES: &[&str] = &[
    "sk_live_",
    "sk_test_",
    "rk_live_",
    "rk_test_",
    "whsec_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "xoxa-",
    "xoxb-",
    "xoxp-",
    "xoxr-",
    "xoxs-",
    // Spec 081: the first account provider's personal, OAuth and refresh tokens.
    "dop_v1_",
    "doo_v1_",
    "dor_v1_",
    "dp.st.",
    "dp.ct.",
    "dp.sa.",
    "hvs.",
    "hvb.",
    "shpat_",
    "AIza",
];

/// The platform's own keys after their prefix, each as the code that mints it makes it: a field no
/// action declares shown once, or a key a person pastes into the chat, is hidden all the same. Each
/// is matched by its whole shape, so an id or a name with a like prefix (`one_workspaces`,
/// `odh_wrong`) is kept. The API keys (`one_`, `oned_`) are in [`api_key_len`].
const PLATFORM_KEYS: &[(&str, Body)] = &[
    // `ever_one_auth::tokens::job_token`: a runner job's identity token.
    ("onej_", Body::Url43),
    // The deployments plugin's `hooks::PREFIX` and `tokens::generate`: a deploy hook's token.
    ("odh_", Body::Url43),
    // The inference gateway's `tokens::mint`: 32 random bytes.
    ("etlp_", Body::Url43),
    // `ever-one provision --mint-token`: an instance's enrolment token.
    ("etie_", Body::Url43),
    // The flows plugin's `save::new_secret`: a workflow webhook's secret, 32 bytes in hex.
    ("wfs_", Body::Hex64),
    // Spec 081 (a value without its prefix is not found by its shape): the deployments plugin's
    // `hooks::SECRET_PREFIX`: a deploy hook's signing secret;
    ("odhs_", Body::Url43),
    // the sources plugin's `webhooks::SECRET_PREFIX`: a Git hook's secret (also the one a Git
    // host is given when the hook is installed there);
    ("oswh_", Body::Url43),
    // the sources plugin's `images::HOOK_PREFIX`: a registry hook's URL token;
    ("orgh_", Body::Url43),
    // the compute plugin's `servers::ENROLMENT_PREFIX`: a server's or an agent's single-use
    // enrolment token;
    ("oenr_", Body::Url43),
    // the compute plugin's `servers::SERVER_TOKEN_PREFIX`: a server's own token;
    ("osrv_", Body::Url43),
    // the logs plugin's `INGEST_PREFIX`: a log ingest token;
    ("olog_", Body::Url43),
    // the console plugin's `OTLP_PREFIX`: a console run's trace (OTLP) token.
    ("otrc_", Body::Url43),
    // Spec 081 (a link without the prefix is not found by its shape):
    // `ever_one_auth::login::LINK_PREFIX`: a sign-in link's token, found inside the link too.
    ("osin_", Body::Url43),
];

/// The random part of a platform key.
#[derive(Clone, Copy)]
enum Body {
    /// 32 random bytes in URL-safe base64 without padding: 43 characters
    /// (`ever_one_auth::tokens::generate`).
    Url43,
    /// 32 random bytes in hex: 64 digits.
    Hex64,
}

/// How long the random part at the start of `bytes` is, when it is long enough to be `body`.
fn body_len(bytes: &[u8], body: Body) -> Option<usize> {
    let (len, min) = match body {
        Body::Url43 => (base64url_len(bytes), 43),
        Body::Hex64 => (
            bytes.iter().take_while(|b| b.is_ascii_hexdigit()).count(),
            64,
        ),
    };
    (len >= min).then_some(len)
}

/// How long a platform API key at the start of `rest` is (`ever_one_auth::api_keys`): `one_`
/// (a person's key) or `oned_` (a service account's deploy token), a lookup prefix of up to
/// eight letters or digits, `_`, and 43 URL-safe base64 characters.
fn api_key_len(rest: &[u8]) -> Option<usize> {
    let scheme = if rest.starts_with(b"oned_") {
        5
    } else if rest.starts_with(b"one_") {
        4
    } else {
        return None;
    };
    let lookup = rest[scheme..]
        .iter()
        .take(9)
        .take_while(|b| b.is_ascii_alphanumeric())
        .count();
    if lookup > 8 || rest.get(scheme + lookup) != Some(&b'_') {
        return None;
    }
    let at = scheme + lookup + 1;
    body_len(&rest[at..], Body::Url43).map(|len| at + len)
}

/// Whether `prefix` is one that only begins a credential found by its shape: a common service's
/// key prefix, a platform key's, or an API key's scheme (`one_`, `oned_`).
pub(crate) fn key_prefix(prefix: &str) -> bool {
    KEY_PREFIXES.contains(&prefix)
        || PLATFORM_KEYS.iter().any(|(key, _)| *key == prefix)
        || matches!(prefix, "one_" | "oned_")
}

/// How many base64url characters (letters, digits, `_` and `-`) `bytes` starts with: one part of
/// a JSON Web Token, or a platform key's body ([`Body::Url43`]).
fn base64url_len(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        .count()
}

/// Characters a token runs over once its prefix matched.
const fn token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+' | b'/' | b'=')
}

/// The end of a credential that starts at `i`, if one does.
fn key_at(bytes: &[u8], i: usize) -> Option<usize> {
    let rest = &bytes[i..];
    // An access key id: four letters and exactly sixteen upper-case letters or digits.
    if rest.starts_with(b"AKIA") || rest.starts_with(b"ASIA") {
        let body = &rest[4..];
        let shaped = body.len() >= 16
            && body[..16]
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            && body.get(16).is_none_or(|b| !b.is_ascii_alphanumeric());
        return shaped.then_some(i + 20);
    }
    // A JSON Web Token: three base64url parts, the first two JSON objects (`eyJ`), and any more
    // that follow it joined by `.`. Its answer depends only on where its header ends
    // ([`token_spans`] reads each run once).
    if rest.starts_with(b"eyJ") {
        let part = |from: usize| base64url_len(&rest[from..]);
        let header = part(0);
        if rest.get(header) == Some(&b'.') && rest[header + 1..].starts_with(b"eyJ") {
            let claims = part(header + 1);
            let at = header + 1 + claims;
            if claims >= 4 && rest.get(at) == Some(&b'.') {
                let signature = part(at + 1);
                if signature >= MIN_REDACT_BYTES {
                    // A match starts at the first `eyJ…` part it can, so the real token may start a
                    // part or two later: every further part is the token's too, its signature with
                    // it. A further part runs over every token character but `.`, so a credential
                    // glued on by a `.` (`.whsec_…+…`) is taken whole, not cut where base64url
                    // ends. A `.` that no part follows ends it.
                    let mut end = at + 1 + signature;
                    while rest.get(end) == Some(&b'.') {
                        let more = rest[end + 1..]
                            .iter()
                            .take_while(|b| **b != b'.' && token_char(**b))
                            .count();
                        if more == 0 {
                            break;
                        }
                        end += 1 + more;
                    }
                    return Some(i + end);
                }
            }
        }
        return None;
    }
    // An npm token: `npm_` and 36 letters or digits in a row. npm's own variables
    // (`npm_config_registry`, `npm_package_name`, `npm_execpath`) are words joined by `_`, never
    // 36 letters and digits, so they are kept.
    if let Some(body) = rest.strip_prefix(b"npm_") {
        let len = body
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric())
            .count();
        return (len >= 36 && body.get(len) != Some(&b'_')).then_some(i + 4 + len);
    }
    if let Some(len) = api_key_len(rest) {
        return Some(i + len);
    }
    if let Some(end) = PLATFORM_KEYS.iter().find_map(|(prefix, body)| {
        let after = rest.strip_prefix(prefix.as_bytes())?;
        body_len(after, *body).map(|len| i + prefix.len() + len)
    }) {
        return Some(end);
    }
    KEY_PREFIXES.iter().find_map(|prefix| {
        rest.starts_with(prefix.as_bytes()).then(|| {
            let len = rest[prefix.len()..]
                .iter()
                .take_while(|b| token_char(**b))
                .count();
            (len >= MIN_REDACT_BYTES).then_some(i + prefix.len() + len)
        })?
    })
}

/// Where PEM private key blocks are (an armor label that holds `PRIVATE KEY`, the PGP one too),
/// each to be hidden whole as [`PRIVATE_KEY_LABEL`] (to the end of the text when the block never
/// ends).
fn private_key_spans(text: &str) -> Vec<Span<'static>> {
    const BEGIN: &str = "-----BEGIN ";
    let mut spans = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find(BEGIN).map(|at| from + at) {
        let label = at + BEGIN.len();
        let Some(close) = text[label..].find("-----").map(|close| label + close) else {
            break;
        };
        // `… PRIVATE KEY` (PKCS #1 and #8, SEC 1) or `PGP PRIVATE KEY BLOCK` (OpenPGP).
        if !text[label..close].contains("PRIVATE KEY") {
            from = label;
            continue;
        }
        let body = close + 5;
        let end = text[body..]
            .find("-----END ")
            .and_then(|end| {
                let tail = body + end + 9;
                text[tail..].find("-----").map(|n| tail + n + 5)
            })
            .unwrap_or(text.len());
        spans.push(Span {
            start: at,
            end,
            label: PRIVATE_KEY_LABEL,
        });
        from = end;
    }
    spans
}

/// Whether a private key block is open at the end of `text`: one begins in it (`-----BEGIN …
/// PRIVATE KEY-----`) and does not end (`-----END …-----`), as [`private_key_spans`] reads it.
fn ends_in_private_key(text: &str) -> bool {
    const BEGIN: &str = "-----BEGIN ";
    let mut rest = text;
    while let Some(at) = rest.find(BEGIN) {
        let after = &rest[at + BEGIN.len()..];
        let Some(close) = after.find("-----") else {
            return false;
        };
        if !after[..close].contains("PRIVATE KEY") {
            rest = after;
            continue;
        }
        let body = &after[close + 5..];
        let Some(end) = body.find("-----END ") else {
            return true;
        };
        let tail = &body[end + 9..];
        let Some(n) = tail.find("-----") else {
            return false;
        };
        rest = &tail[n + 5..];
    }
    false
}

/// One line of a log that prints a private key block line by line (spec 082 / H61): a log filters
/// each line on its own, so [`scrub_key_shapes`] hides a block's `-----BEGIN … PRIVATE KEY-----`
/// line but not its body lines, which have no shape of their own. `open` says a block began on an
/// earlier line and has not ended. Answers the part of `line` to keep, to be filtered as any line
/// is (`None`: none of it), and whether a block is open after it. Inside a block, every line goes
/// up to the block's `-----END …-----` line, whose text after the armor is kept; a line that begins
/// a block keeps what [`scrub_key_shapes`] keeps of it (the text before it and the block's marker),
/// so the marker stands for the block as it does in one text.
#[must_use]
pub fn key_block_line(line: &str, open: bool) -> (Option<&str>, bool) {
    let line = if open {
        let Some(end) = line.find("-----END ") else {
            return (None, true);
        };
        let tail = &line[end + 9..];
        match tail.find("-----") {
            Some(n) if !tail[n + 5..].trim().is_empty() => &tail[n + 5..],
            _ => return (None, false),
        }
    } else {
        line
    };
    (Some(line), ends_in_private_key(line))
}

/// What a URL's password becomes.
const URL_PASSWORD_LABEL: &str = "[redacted]";

/// Where the password of every `scheme://user:password@host` is, to be hidden as
/// [`URL_PASSWORD_LABEL`].
fn url_password_spans(text: &str) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find("://") {
        let start = from + at + 3;
        let after = &text[start..];
        let end = after
            .find(|c: char| matches!(c, '/' | '?' | '#') || c.is_whitespace())
            .unwrap_or(after.len());
        let authority = &after[..end];
        if let Some((userinfo, _)) = authority.rsplit_once('@')
            && let Some((user, password)) = userinfo.split_once(':')
            && !password.is_empty()
        {
            let password_at = start + user.len() + 1;
            spans.push(Span {
                start: password_at,
                end: password_at + password.len(),
                label: URL_PASSWORD_LABEL,
            });
        }
        from = start + end;
    }
    spans
}

/// How many times a percent escape may have been encoded again before a key: `%253D` is once,
/// `%25253D` twice. Bounded, so a long run of `2525…` costs linear time, not quadratic.
const REENCODED_MAX: usize = 4;

/// Whether `bytes[..i]` ends with an escape: `%` or `=` and two hex digits, or a percent escape
/// encoded again, up to [`REENCODED_MAX`] times (`%253D`: a link encoded twice, as a wrapped link
/// that a second redirector wraps again; `%25253D`: three times).
fn after_escape(bytes: &[u8], i: usize) -> bool {
    if i < 3 || !bytes[i - 2].is_ascii_hexdigit() || !bytes[i - 1].is_ascii_hexdigit() {
        return false;
    }
    let mut at = i - 2;
    if bytes[at - 1] == b'=' {
        return true;
    }
    for _ in 0..REENCODED_MAX {
        if at < 3 || &bytes[at - 2..at] != b"25" {
            break;
        }
        at -= 2;
    }
    bytes[at - 1] == b'%'
}

/// Where a credential the shape scrubber knows ([`key_at`]) starts a token, each to be hidden as
/// [`KEY_LABEL`].
fn token_spans(text: &str) -> Vec<Span<'static>> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    // Where the header of the last `eyJ` that was no JSON Web Token ends. An `eyJ` that starts
    // before it (after a `-` in the same run) has the same header, so the same answer, and is not
    // read again: a run of `-eyJ-eyJ…` costs linear time, not quadratic. `i` still steps one byte,
    // so another shape in the run is still found.
    let mut no_token_before = 0;
    let mut i = 0;
    while i < bytes.len() {
        // A credential starts a token: `ask_test_…` is not `sk_test_…`. It may also start right
        // after an escape, `%XX` in a percent-encoded URL (a link a mail filter wraps into its own:
        // `…%3Ftoken%3Dosin_…`, or `%253D` wrapped again, up to `REENCODED_MAX` times) or `=XX` in
        // quoted-printable mail (`token=3Dosin_…`), whose last character is a letter or a digit.
        // This holds for every shape `key_at` knows.
        let starts = i == 0
            || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_')
            || after_escape(bytes, i);
        let read_already = i < no_token_before && bytes[i..].starts_with(b"eyJ");
        if starts && !read_already {
            if let Some(end) = key_at(bytes, i) {
                // Every prefix is ASCII, so `i` and `end` are character boundaries.
                spans.push(Span {
                    start: i,
                    end,
                    label: KEY_LABEL,
                });
                i = end;
                continue;
            }
            if bytes[i..].starts_with(b"eyJ") {
                no_token_before = i + base64url_len(&bytes[i..]);
            }
        }
        i += 1;
    }
    spans
}

/// The stages of [`scrub_key_shapes`], in order: each reads what the one before it left.
const SHAPES: [fn(&str) -> Vec<Span<'static>>; 3] =
    [private_key_spans, url_password_spans, token_spans];

/// `text` with everything that is shaped like a credential hidden, for text whose secret values are
/// not known to the caller (an agent's output, a pasted log, a comment it writes; spec 030 decision
/// 29): known token prefixes followed by at least 8 token characters, the platform's own keys by
/// their whole shape (`one_` and `oned_` API keys, `onej_`, `odh_`, `etlp_`, `etie_`, `wfs_`,
/// `odhs_`, `oswh_`, `orgh_`, `oenr_`, `osrv_`, `olog_`, `otrc_` and `osin_`), access key ids, JSON
/// Web Tokens and PEM private keys become [`KEY_LABEL`] or [`PRIVATE_KEY_LABEL`], and a URL's
/// password becomes `[redacted]`. A JSON Web Token takes any `.`-joined word after it too, such as
/// a file extension or a domain (`<token>.json`, `<token>.example.com`): that context is lost,
/// never a piece of a token. A [`Redactor`] built from the actual values is still the first line:
/// shapes cannot catch a password that looks like a word.
#[must_use]
pub fn scrub_key_shapes(text: &str) -> String {
    SHAPES
        .iter()
        .fold(text.to_owned(), |text, spans| replace(&text, &spans(&text)))
}

/// `text` with each of `spans` (in order, none overlapping) replaced by its label, and where `cut`,
/// a position in `text` on a character boundary, lands in it, keeping only what comes from
/// `text[..cut]`: a span that starts before the cut and ends past it lands it after its label, so
/// it is kept whole as its marker; one that starts at the cut or past it is not kept (spec 082 /
/// H61).
fn replace_cut(text: &str, spans: &[Span<'_>], cut: usize) -> (String, usize) {
    let (mut removed, mut added) = (0, 0);
    let mut lands = None;
    for span in spans {
        if span.start >= cut {
            break;
        }
        added += span.label.len();
        if span.end > cut {
            lands = Some(span.start + added - removed);
            break;
        }
        removed += span.end - span.start;
    }
    (replace(text, spans), lands.unwrap_or(cut + added - removed))
}

/// A stretch of text to replace, and its label.
#[derive(Debug, Clone, Copy)]
struct Span<'a> {
    start: usize,
    end: usize,
    label: &'a str,
}

/// A stretch matches cover ([`Redactor::matches`]), and where the match that labels it ends: the
/// one that starts first, the longer at one start, the first found of equal ones.
#[derive(Debug, Clone, Copy)]
struct Found<'a> {
    span: Span<'a>,
    lead: usize,
}

impl Found<'_> {
    /// This stretch and `then`, found after it, which it overlaps, as one, labelled by the match
    /// that labels [`merge`]'s stretch: as if every match were kept, then joined.
    fn joined(self, then: Self) -> Self {
        let named = if (then.span.start, Reverse(then.lead)) < (self.span.start, Reverse(self.lead))
        {
            then
        } else {
            self
        };
        Found {
            span: Span {
                end: self.span.end.max(then.span.end),
                ..named.span
            },
            lead: named.lead,
        }
    }
}

/// The stretches to replace: overlapping ones joined into one, labelled by the match that starts
/// first (the longer at one start, the first found of equal ones); in order, none overlapping
/// another.
fn merge(mut found: Vec<Found<'_>>) -> Vec<Span<'_>> {
    found.sort_by(|a, b| a.span.start.cmp(&b.span.start).then(b.lead.cmp(&a.lead)));
    let mut out: Vec<Span<'_>> = Vec::with_capacity(found.len());
    for Found { span, .. } in found {
        match out.last_mut() {
            Some(last) if span.start < last.end => last.end = last.end.max(span.end),
            _ => out.push(span),
        }
    }
    out
}

/// `text` with each of `spans` (in order, none overlapping) replaced by its label.
fn replace(text: &str, spans: &[Span<'_>]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for span in spans {
        out.push_str(&text[last..span.start]);
        out.push_str(span.label);
        last = span.end;
    }
    out.push_str(&text[last..]);
    out
}

/// Redacts text arriving in chunks (see the module documentation). No caller in production yet:
/// each push matches all it holds back with the chunk, and what it holds back may reach its
/// redactor's budget, so many small chunks cost the square of what is held, and one large chunk is
/// matched whole. What is kept while matching grows with that text, not with the matches
/// ([`Redactor::matches`]). Bound both before a caller streams through it.
#[derive(Debug)]
pub struct RedactStream<'a> {
    redactor: &'a Redactor,
    pending: String,
    /// The rest of the stream is withheld: what it held back passed its budget, or its redactor was
    /// not built. Its marker was emitted once.
    over: bool,
}

/// What a stream gives once what it holds back passes its redactor's budget: a value that overlaps
/// itself across a long stretch (`aaaa…`) keeps the stretch growing.
fn held_too_long(budget: Budget) -> String {
    format!(
        "[text withheld: what is held back to hide a secret passes the filter's budget ({} bytes)]",
        budget.bytes
    )
}

impl RedactStream<'_> {
    /// Takes a chunk; returns the text that is safe to emit now. Past its redactor's budget, or
    /// when its redactor was not built, the rest of the stream is withheld, saying why, once.
    pub fn push(&mut self, chunk: &str) -> String {
        if self.over {
            return String::new();
        }
        if let Some(why) = &self.redactor.unbuilt {
            self.over = true;
            return withheld_text(why);
        }
        self.pending.push_str(chunk);
        if self.redactor.matcher.is_none() {
            return std::mem::take(&mut self.pending);
        }
        let hold = self.redactor.longest.saturating_sub(1);
        let mut cut = self.pending.len().saturating_sub(hold);
        while !self.pending.is_char_boundary(cut) {
            cut -= 1;
        }
        let mut found = Vec::new();
        let mut left = MATCHES;
        if !self.redactor.matches(&self.pending, &mut found, &mut left) {
            // What it holds meets too many matches: the rest is withheld, as past the budget.
            self.over = true;
            self.pending = String::new();
            return too_many();
        }
        let spans = merge(found);
        // A match the next chunks complete starts at the cut or later (no pattern is longer than
        // `hold + 1`), so a stretch ending by the cut is final; one that reaches past it may still
        // grow, and waits with what follows it.
        let emit = spans
            .iter()
            .find(|span| span.end > cut)
            .map_or(cut, |span| span.start.min(cut));
        let done: Vec<Span<'_>> = spans
            .into_iter()
            .take_while(|span| span.end <= emit)
            .collect();
        let mut out = replace(&self.pending[..emit], &done);
        self.pending.drain(..emit);
        if self.pending.len() > self.redactor.budget.bytes {
            self.over = true;
            self.pending = String::new();
            out.push_str(&held_too_long(self.redactor.budget));
        }
        out
    }

    /// Ends the stream: the rest, redacted (nothing once the rest is withheld).
    #[must_use]
    pub fn finish(self) -> String {
        if self.over {
            return String::new();
        }
        self.redactor.redact(&self.pending)
    }
}

#[cfg(test)]
mod tests {
    use aho_corasick::AhoCorasick;
    use base64::Engine as _;

    use super::{
        Budget, Gate, HELD_RUN_BYTES, KEY_LABEL, MIN_REDACT_BYTES, PRIVATE_KEY_LABEL,
        REENCODED_MAX, Redactor, Room, SMALL_BUILD_BYTES, Unbuilt, key_block_line, patterns,
        scrub_key_shapes, shifted, url_encode,
    };
    use crate::SecretValue;

    /// No bound: for a test that counts patterns.
    const UNBOUNDED: Budget = Budget {
        bytes: usize::MAX,
        patterns: usize::MAX,
    };

    /// Spec 082 / H61: a value set whose patterns pass the budget, by their bytes or by their
    /// number, builds nothing and withholds whatever it would filter, saying so, alone, beside
    /// another redactor and as a stream. Control: within the default budget the same values are
    /// hidden.
    #[test]
    fn a_value_set_past_its_budget_builds_nothing_and_withholds_the_text() {
        let values: Vec<(String, SecretValue)> = (0..4)
            .map(|i| {
                let value = SecretValue::new(format!("budget-value-{i}-0123456789"));
                (format!("V{i}"), value)
            })
            .collect();
        let pairs = || values.iter().map(|(n, v)| (n.as_str(), v));
        let text = "x budget-value-3-0123456789 y";
        let fits = Redactor::within(pairs(), [], [], Budget::DEFAULT);
        assert_eq!(fits.redact(text), "x [redacted:V3] y", "control");
        for budget in [
            Budget {
                bytes: 200,
                patterns: 1 << 20,
            },
            Budget {
                bytes: 64 << 20,
                patterns: 10,
            },
        ] {
            let r = Redactor::within(pairs(), [], [], budget);
            assert!(
                matches!(r.unbuilt(), Some(Unbuilt::Budget { budget: b, .. }) if *b == budget),
                "{budget:?}"
            );
            let Some(Unbuilt::Budget {
                bytes, patterns, ..
            }) = r.unbuilt()
            else {
                panic!("past the budget");
            };
            let withheld = format!(
                "[text withheld: the secret values pass the filter's budget ({} bytes of patterns, \
                 or {} patterns; {bytes} bytes in {patterns} patterns counted)]",
                budget.bytes, budget.patterns
            );
            let mut stream = r.stream();
            let mut streamed = stream.push(text);
            streamed.push_str(&stream.push(text));
            streamed.push_str(&stream.finish());
            assert_eq!(
                [
                    r.redact(text),
                    r.redact_with(&fits, text),
                    fits.filter_cut(&r, text, usize::MAX),
                    streamed
                ],
                [
                    withheld.clone(),
                    withheld.clone(),
                    withheld.clone(),
                    withheld
                ],
                "{budget:?}"
            );
        }
    }

    /// A redactor whose matcher cannot be built withholds whatever it filters, saying so, rather
    /// than hiding nothing. Control: built, the same pattern is hidden.
    #[test]
    fn a_redactor_whose_matcher_cannot_be_built_withholds_the_text() {
        let patterns = vec!["matcher-secret-0123".to_owned()];
        let labels = vec!["[redacted:M]".to_owned()];
        let text = "x matcher-secret-0123 y";
        let built = Redactor::assemble(
            &patterns,
            labels.clone(),
            Some(Redactor::matcher(&patterns)),
            Budget::DEFAULT,
        );
        assert_eq!(built.redact(text), "x [redacted:M] y", "control");
        let failed = Redactor::assemble(
            &patterns,
            labels,
            Some(Err("scripted".to_owned())),
            Budget::DEFAULT,
        );
        let withheld = "[text withheld: the secret values could not be built into a filter]";
        assert_eq!(
            (
                failed.is_empty(),
                failed.redact(text),
                built.filter_cut(&failed, text, usize::MAX)
            ),
            (false, withheld.to_owned(), withheld.to_owned())
        );
    }

    /// A value that overlaps itself across a long stretch is hidden whole, and a stream holds back
    /// no more than its budget: past it, the rest is withheld, saying so. Control: a stretch within
    /// the budget streams hidden whole.
    #[test]
    fn a_stream_holds_back_no_more_than_its_budget() {
        let value = SecretValue::new("aaaaaaaa");
        let budget = Budget {
            bytes: 1024,
            patterns: 1 << 20,
        };
        let r = Redactor::within([("A", &value)], [], [], budget);
        let stream = |text: &str| {
            let mut s = r.stream();
            let (mut out, mut most) = (String::new(), 0);
            for chunk in text.as_bytes().chunks(100) {
                out.push_str(&s.push(std::str::from_utf8(chunk).unwrap_or_default()));
                most = most.max(s.pending.len());
            }
            out.push_str(&s.finish());
            (out, most)
        };
        let short = format!("x {} y", "a".repeat(600));
        assert_eq!(r.redact(&short), "x [redacted:A] y", "hidden whole");
        assert_eq!(stream(&short).0, "x [redacted:A] y", "control");
        let (out, most) = stream(&format!("x {} y", "a".repeat(4096)));
        assert_eq!(
            (out.as_str(), most <= budget.bytes),
            (
                "x [text withheld: what is held back to hide a secret passes the filter's budget \
                 (1024 bytes)]",
                true
            ),
            "held back at most {most} bytes"
        );
    }

    /// The values the budget is sized from: 1 MiB of `name=value` lines whose keys name secrets (a
    /// `.env` file, as a plain file with `render: true` may hold), each value 40 characters that
    /// look random, and 1 MiB of such characters on one line.
    fn mib_values() -> [(&'static str, SecretValue); 2] {
        const ALPHABET: &[u8; 62] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let at = usize::try_from(state % 62).unwrap_or_default();
            char::from(ALPHABET[at])
        };
        let mut lines = String::new();
        for i in 0.. {
            let value: String = (0..40).map(|_| next()).collect();
            let line = format!("SECRET_KEY_{i:05}={value}\n");
            if lines.len() + line.len() > 1 << 20 {
                break;
            }
            lines.push_str(&line);
        }
        let flat: String = (0..1 << 20).map(|_| next()).collect();
        [
            ("LINES", SecretValue::new(lines)),
            ("FLAT", SecretValue::new(flat)),
        ]
    }

    /// The default budget holds a value of the largest size a workspace keeps (1 MiB, a plain file
    /// with `render: true`), whether it spans lines or not, as a plain value with every form (its
    /// `xxd -p` lines too), counted before anything is built
    /// ([`measure_the_build_of_a_1_mib_value`] measures what building it takes).
    #[test]
    fn a_1_mib_value_fits_the_default_budget() {
        for (name, value) in &mib_values() {
            let counted =
                patterns([(*name, value)], [], [], Budget::DEFAULT).map(|(patterns, _)| {
                    (
                        patterns.len(),
                        patterns.iter().map(String::len).sum::<usize>(),
                    )
                });
            assert!(counted.is_ok(), "{name}: {counted:?}");
        }
    }

    /// What building a redactor of a 1 MiB value takes (its patterns, their bytes, the time and the
    /// matcher's memory), the measure `Budget::DEFAULT` is sized from: each value as a plain one
    /// (every form), and the lines as a value made of pieces, a secret of it held, as the run
    /// filters hold such a value. Run on a quiet machine: `cargo test -p ever-one-secrets-api
    /// --release -- --ignored --nocapture measure`.
    #[test]
    #[ignore = "a measure, run by hand on a quiet machine"]
    #[expect(clippy::print_stderr, reason = "a measure prints what it measured")]
    fn measure_the_build_of_a_1_mib_value() {
        type Pairs<'a> = Vec<(&'a str, &'a SecretValue)>;
        let values = mib_values();
        let lines: Pairs = vec![(values[0].0, &values[0].1)];
        // The first line's value, past `SECRET_KEY_00000=`.
        let secret = SecretValue::new(values[0].1.expose().get(17..57).unwrap_or_default());
        let sets: [(&str, Pairs, Pairs, Pairs); 4] = [
            ("lines", lines.clone(), vec![], vec![]),
            ("flat", vec![(values[1].0, &values[1].1)], vec![], vec![]),
            (
                "both",
                values.iter().map(|(n, v)| (*n, v)).collect(),
                vec![],
                vec![],
            ),
            (
                "lines made of pieces",
                vec![],
                lines,
                vec![("LINES", &secret)],
            ),
        ];
        for (set, plain, made, held) in sets {
            let started = std::time::Instant::now();
            let counted = patterns(plain.clone(), made.clone(), held.clone(), UNBOUNDED);
            let Ok((patterns, _)) = counted else {
                panic!("{set}: {counted:?}");
            };
            let bytes: usize = patterns.iter().map(String::len).sum();
            let made_in = started.elapsed();
            let started = std::time::Instant::now();
            let r = Redactor::within(plain, made, held, UNBOUNDED);
            let built = started.elapsed();
            let memory = r.matcher.as_ref().map(AhoCorasick::memory_usage);
            eprintln!(
                "measure {set}: {} patterns, {bytes} bytes, made in {made_in:?}, made and \
                 built in {built:?}, matcher {memory:?} bytes, unbuilt {:?}",
                patterns.len(),
                r.unbuilt()
            );
        }
    }

    /// Spec 082 / H61: a private key block printed line by line is followed across lines. A line
    /// that begins one and does not end it opens it; every line inside goes; its END line closes
    /// it, the text after the armor kept. Controls: a certificate opens nothing; a block that ends
    /// on its BEGIN line opens nothing; a plain line is kept.
    #[test]
    fn a_private_key_block_is_followed_across_lines() {
        assert_eq!(
            key_block_line("key: -----BEGIN PRIVATE KEY-----", false),
            (Some("key: -----BEGIN PRIVATE KEY-----"), true)
        );
        assert_eq!(
            key_block_line("-----BEGIN RSA PRIVATE KEY-----", false),
            (Some("-----BEGIN RSA PRIVATE KEY-----"), true)
        );
        assert_eq!(
            key_block_line("MIIEvQIBADANBgkqhkiG9w0BAQEFAASC", true),
            (None, true)
        );
        assert_eq!(
            key_block_line("-----END PRIVATE KEY-----", true),
            (None, false)
        );
        assert_eq!(
            key_block_line("-----END PRIVATE KEY----- then", true),
            (Some(" then"), false)
        );
        // Controls.
        assert_eq!(
            key_block_line("-----BEGIN CERTIFICATE-----", false),
            (Some("-----BEGIN CERTIFICATE-----"), false)
        );
        let one = "-----BEGIN PRIVATE KEY-----MIIE-----END PRIVATE KEY----- after";
        assert_eq!(key_block_line(one, false), (Some(one), false));
        assert_eq!(
            key_block_line("plain line", false),
            (Some("plain line"), false)
        );
        assert_eq!(
            scrub_key_shapes("key: -----BEGIN PRIVATE KEY-----"),
            format!("key: {PRIVATE_KEY_LABEL}"),
            "the line that opens a block keeps its marker"
        );
    }

    /// A PGP private key block (`-----BEGIN PGP PRIVATE KEY BLOCK-----`) is a private key block
    /// too, in one text and line by line: its label holds `PRIVATE KEY` without ending in it.
    /// Control: a public key block is kept.
    #[test]
    fn a_pgp_private_key_block_is_hidden() {
        let block = "key:\n-----BEGIN PGP PRIVATE KEY BLOCK-----\n\nlQOYBGVxZmUBCADQ\n=Ab3d\n\
                     -----END PGP PRIVATE KEY BLOCK-----\nnext";
        assert_eq!(
            scrub_key_shapes(block),
            format!("key:\n{PRIVATE_KEY_LABEL}\nnext")
        );
        assert_eq!(
            key_block_line("-----BEGIN PGP PRIVATE KEY BLOCK-----", false),
            (Some("-----BEGIN PGP PRIVATE KEY BLOCK-----"), true)
        );
        assert_eq!(key_block_line("lQOYBGVxZmUBCADQ", true), (None, true));
        assert_eq!(
            key_block_line("-----END PGP PRIVATE KEY BLOCK----- then", true),
            (Some(" then"), false)
        );
        // Control.
        let public = "-----BEGIN PGP PUBLIC KEY BLOCK-----\n\nmQENBGVxZmUBCADQ\n\
                      -----END PGP PUBLIC KEY BLOCK-----";
        assert_eq!(scrub_key_shapes(public), public, "control");
        assert_eq!(
            key_block_line("-----BEGIN PGP PUBLIC KEY BLOCK-----", false),
            (Some("-----BEGIN PGP PUBLIC KEY BLOCK-----"), false),
            "control"
        );
    }

    /// Amendment J: credentials found by their shape are hidden; text that only resembles one is
    /// left as it is (each control next to the shape it guards against).
    #[test]
    fn shaped_credentials_are_hidden_and_look_alikes_are_not() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJlLWJ5dGVz";
        for (secret, label) in [
            ("sk_live_51HxAbCdEfGh", KEY_LABEL),
            ("ghp_0123456789abcdefABCDEF", KEY_LABEL),
            ("github_pat_11ABCDEFG_0123456789", KEY_LABEL),
            ("glpat-0123456789abcdef", KEY_LABEL),
            ("xoxb-1234-5678-abcdefgh", KEY_LABEL),
            ("npm_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789", KEY_LABEL),
            ("hvs.CAESIAbcdef0123456789", KEY_LABEL),
            ("AKIAIOSFODNN7EXAMPLE", KEY_LABEL),
            (jwt, KEY_LABEL),
        ] {
            let out = scrub_key_shapes(&format!("before {secret} after"));
            assert_eq!(out, format!("before {label} after"), "{secret}");
        }
        let pem = "key:\n-----BEGIN RSA PRIVATE KEY-----\nMIIEow\nAAAA\n-----END RSA PRIVATE KEY-----\nnext";
        assert_eq!(
            scrub_key_shapes(pem),
            format!("key:\n{PRIVATE_KEY_LABEL}\nnext")
        );
        assert_eq!(
            scrub_key_shapes("cut: -----BEGIN PRIVATE KEY-----\nMIIE"),
            format!("cut: {PRIVATE_KEY_LABEL}"),
            "a block that never ends is hidden to the end"
        );
        assert_eq!(
            scrub_key_shapes("db postgres://app:hunter2@db:5432/app and https://user@host/x"),
            "db postgres://app:[redacted]@db:5432/app and https://user@host/x"
        );
        for kept in [
            "sk_live_short",
            "task_test_harness_runs_fine",
            "AKIAIOSFODNN7EXAMPLEX",
            "AKIA lowercase1234567",
            "eyJ.eyJ.not",
            "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----",
            "https://example.com/path?x=1",
            "ghp_ is a prefix",
            "naïve text with é and ghp",
        ] {
            assert_eq!(scrub_key_shapes(kept), kept, "{kept}");
        }
    }

    /// Spec 082 / H61: a cut keeps what comes from the text before it, stage by stage. A value, a
    /// private key block, a URL's password and a token, each cut one byte before its end, are kept
    /// as their markers, whole, and nothing after them (the values ahead, shrunk to their markers,
    /// pull in nothing past the cut); a cut in the text between keeps that text to the cut and no
    /// marker of what starts after it; the result is cut to the length asked, never to the line's,
    /// so a short line cut past its end keeps its tail when a marker is longer than the value it
    /// hides (cut to the line's length: `"password":"[redacted:DB_PASSWOR` and `app:[redacted]@d`).
    /// Controls: a cut past the end keeps what the whole filter keeps (as `scrub_key_shapes` of
    /// `redact_with`); a cut inside a character keeps neither half.
    #[test]
    fn a_cut_keeps_what_comes_from_before_it() {
        let value = "hunter2hunter2hunter2";
        let password = "pa55word-pa55word-pa55word";
        let token = "hvs.CAESIAbcdef0123456789abcdef0123456789";
        let block = "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBg\n-----END PRIVATE KEY-----";
        let text = format!("a {value} b {block} c postgres://app:{password}@db/x d {token} e ünï");
        let secret = SecretValue::new(value);
        let r = Redactor::new([("P", &secret)]);
        let none = Redactor::new([]);
        let whole = scrub_key_shapes(&r.redact_with(&none, &text));
        assert_eq!(
            whole,
            format!(
                "a [redacted:P] b {PRIVATE_KEY_LABEL} c postgres://app:[redacted]@db/x d \
                 {KEY_LABEL} e ünï"
            )
        );
        let end_of = |part: &str| text.find(part).map_or(0, |at| at + part.len());
        let upto = |part: &str| {
            let end = whole.find(part).map_or(0, |at| at + part.len());
            whole[..end].to_owned()
        };
        for (cut, kept) in [
            (0, String::new()),
            (end_of(value) - 1, upto("[redacted:P]")),
            (end_of(" b"), upto(" b")),
            (end_of(block) - 1, upto(PRIVATE_KEY_LABEL)),
            (end_of(password) - 1, upto("app:[redacted]")),
            (end_of(token) - 1, upto(KEY_LABEL)),
            (end_of(" e ü") - 1, upto(" e ")),
            (text.len(), whole.clone()),
            (text.len() + 10, whole.clone()),
        ] {
            let out = r.filter_cut(&none, &text, cut);
            assert_eq!(out, kept, "cut at {cut}");
            assert!(out.len() <= cut, "cut at {cut}: {out}");
        }
        // The result is cut to the length: a marker longer than its value, across the cut.
        let short = SecretValue::new("hunter2!");
        let r = Redactor::new([("DB_PASSWORD", &short)]);
        assert_eq!(r.filter_cut(&none, "ab hunter2! cd", 8), "ab [reda");
        // A short line cut past its end keeps its tail, a marker longer than its value or not: the
        // result is cut to the length asked, never to the line's.
        for (line, whole) in [
            (
                r#"answer: {"user":"app","password":"hunter2!","ok":true}"#,
                r#"answer: {"user":"app","password":"[redacted:DB_PASSWORD]","ok":true}"#,
            ),
            (
                "answer: postgres://app:pw12@db/x ok",
                "answer: postgres://app:[redacted]@db/x ok",
            ),
        ] {
            assert_eq!(r.filter_cut(&none, line, 4_104), whole);
        }
    }

    /// Spec 081: the first account provider's tokens (personal `dop_v1_`, OAuth
    /// `doo_v1_`, refresh `dor_v1_`, each 64 hex digits) are hidden. Controls: a word of the same
    /// length, and the prefix with too short a body, are kept.
    #[test]
    fn the_first_providers_tokens_are_hidden() {
        let hex = "0123456789abcdef".repeat(4);
        for prefix in ["dop_v1_", "doo_v1_", "dor_v1_"] {
            let token = format!("{prefix}{hex}");
            assert_eq!(
                scrub_key_shapes(&format!("token: {token} next")),
                format!("token: {KEY_LABEL} next"),
                "{token}"
            );
        }
        let word = "w".repeat(7 + 64);
        assert_eq!(scrub_key_shapes(&word), word);
        assert_eq!(scrub_key_shapes("dop_v1_abc"), "dop_v1_abc");
        assert_eq!(scrub_key_shapes("dop_v2_ is not it"), "dop_v2_ is not it");
    }

    /// The platform's own keys, each shaped as the code that mints it makes it, are hidden: a
    /// person's API key and a deploy token (`ever_one_auth::api_keys`), a job token
    /// (`tokens::job_token`), a deploy hook's token, an inference token, an instance's enrolment
    /// token (each a prefix and 32 random bytes in URL-safe base64), a workflow hook's secret (32
    /// bytes in hex) and a webhook endpoint's secret. Also a deploy hook's signing secret, a Git
    /// hook's secret, a registry hook's token, an enrolment token, a server's token, a log ingest
    /// token, a trace token and a sign-in link's token (inside the link too; after an escape, in a
    /// link percent-encoded in another or in a quoted-printable source, see
    /// `a_key_is_hidden_after_an_escape_in_every_shape_and_encoding`). Controls: names and ids with
    /// a like prefix, and the prefixes with too short a body, are kept.
    #[test]
    fn the_platforms_own_keys_are_hidden_and_ids_like_them_are_not() {
        let random = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([0xA7_u8; 32]);
        assert_eq!(random.len(), 43);
        // A body with `-` and `_` in it, starting with `-`.
        let marks = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([0xFB_u8; 32]);
        assert!(marks.starts_with("-_"), "{marks}");
        let signing = base64::engine::general_purpose::STANDARD.encode([0xFB_u8; 24]);
        for key in [
            format!("one_Ab3dEf9h_{random}"),
            format!("oned_Xy7zQw2e_{random}"),
            format!("one_Ab3_{random}"),
            format!("onej_{random}"),
            format!("odh_{random}"),
            format!("etlp_{random}"),
            format!("etie_{random}"),
            format!("wfs_{}", "0123456789abcdef".repeat(4)),
            format!("whsec_{signing}"),
            // Spec 081.
            format!("odhs_{random}"),
            format!("oswh_{random}"),
            format!("orgh_{random}"),
            format!("oenr_{random}"),
            format!("osrv_{random}"),
            format!("olog_{random}"),
            format!("otrc_{random}"),
            // Spec 081.
            format!("osin_{random}"),
            format!("osin_{marks}"),
        ] {
            assert_eq!(
                scrub_key_shapes(&format!("key: {key} next")),
                format!("key: {KEY_LABEL} next"),
                "{key}"
            );
        }
        // Spec 081: a sign-in link's token is hidden inside the link, and what follows it in the
        // query is kept.
        for body in [&random, &marks] {
            assert_eq!(
                scrub_key_shapes(&format!(
                    "https://one.example/auth/verify?token=osin_{body}&from=mail"
                )),
                format!("https://one.example/auth/verify?token={KEY_LABEL}&from=mail")
            );
        }
        for kept in [
            "SELECT name FROM one_workspaces WHERE id = $1",
            "one_api_keys and one_audit",
            "one_e2e_01jcmz5k3x8v2q7w9r4t6y1b0n",
            &format!("one_Ab3dEf9hX_{random}"),
            "one_Ab3dEf9h_short",
            "odh_wrong",
            "dhk_01JCMZ5K3X8V2Q7W9R4T6Y1B0N",
            "onej_0123456789abcdefghij",
            "etlp_short and etie_short",
            "wfs_deadbeef",
            &format!("wfs_{}", "z".repeat(64)),
            // Spec 081: names and short bodies with the new prefixes are kept.
            "odhs_short oswh_short orgh_short oenr_short osrv_short olog_short otrc_short",
            "olog_level and osrv_count are fields",
            "odh_wrong_odhs_",
            // Spec 081.
            "osin_short and osin_link_token",
        ] {
            assert_eq!(scrub_key_shapes(kept), kept, "{kept}");
        }
    }

    /// A key may start right after an escape (`%` or `=` and two hex digits), so it is hidden in a
    /// link that a mail filter's wrapper percent-encodes into its own, and in a quoted-printable
    /// mail source (`=3D` for `=`). Also after an escape encoded again (`%253D`, `%25253D`), up to
    /// `REENCODED_MAX` times, for every shape, not only the sign-in link's. Controls: a letter
    /// before the prefix, a body too short, `25` with no `%` before it, `%25` before a letter that
    /// is not a hex digit, and an escape encoded once more than the bound are kept.
    #[test]
    fn a_key_is_hidden_after_an_escape_in_every_shape_and_encoding() {
        let random = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([0xA7_u8; 32]);
        let marks = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([0xFB_u8; 32]);
        // A wrapped link, and a quoted-printable source.
        let wrapped = format!(
            "https://links.mail-filter.example/?url=https%3A%2F%2Fone.example%2Fauth%2Fverify\
             %3Ftoken%3Dosin_{random}&data=05"
        );
        let quoted = format!("https://one.example/auth/verify?token=3Dosin_{marks}&from=3Dmail");
        assert_eq!(
            [scrub_key_shapes(&wrapped), scrub_key_shapes(&quoted)],
            [
                format!(
                    "https://links.mail-filter.example/?url=https%3A%2F%2Fone.example%2Fauth%2F\
                     verify%3Ftoken%3D{KEY_LABEL}&data=05"
                ),
                format!("https://one.example/auth/verify?token=3D{KEY_LABEL}&from=3Dmail"),
            ]
        );
        // Also in a link encoded twice (`%253D` for `=`, as when a second redirector wraps a
        // wrapped link again), or more times.
        let twice = format!(
            "https://links.mail-filter.example/?url=https%253A%252F%252Fone.example%252Fauth\
             %252Fverify%253Ftoken%253Dosin_{random}%2526from%253Dmail"
        );
        let at_the_bound = format!("token%{}3D", "25".repeat(REENCODED_MAX));
        assert_eq!(
            [
                scrub_key_shapes(&twice),
                scrub_key_shapes(&format!("token%25253Dosin_{marks}")),
                scrub_key_shapes(&format!("{at_the_bound}osin_{marks}")),
            ],
            [
                format!(
                    "https://links.mail-filter.example/?url=https%253A%252F%252Fone.example%252F\
                     auth%252Fverify%253Ftoken%253D{KEY_LABEL}%2526from%253Dmail"
                ),
                format!("token%25253D{KEY_LABEL}"),
                format!("{at_the_bound}{KEY_LABEL}"),
            ]
        );
        // Every shape is found after an escape, not only the sign-in link's: an image hook's URL
        // token in a wrapped link, and an access key id after an encoded `=`.
        assert_eq!(
            [
                scrub_key_shapes(&format!(
                    "https://links.mail-filter.example/?url=https%3A%2F%2Fone.example%2Fv1\
                     %2Fhooks%2Fregistry%2Forgh_{random}&data=05"
                )),
                scrub_key_shapes("access_key_id%3DAKIAIOSFODNN7EXAMPLE%26region"),
            ],
            [
                format!(
                    "https://links.mail-filter.example/?url=https%3A%2F%2Fone.example%2Fv1\
                     %2Fhooks%2Fregistry%2F{KEY_LABEL}&data=05"
                ),
                format!("access_key_id%3D{KEY_LABEL}%26region"),
            ]
        );
        // Controls: a letter before the prefix still keeps it, after an escape too; an escape
        // before a body too short is kept; `25` with no `%` before it is no escape, nor `%25` and
        // a letter that is not a hex digit.
        for kept in [
            format!("verify%3Ftoken%3DXosin_{random}"),
            format!("token=Xosin_{random}"),
            "%3Dosin_short".to_owned(),
            "token=3Dosin_short".to_owned(),
            format!("token%25Xosin_{random}"),
            format!("tokenX253Dosin_{random}"),
            "%253Dosin_short".to_owned(),
            format!("token%{}3Dosin_{random}", "25".repeat(REENCODED_MAX + 1)),
        ] {
            assert_eq!(scrub_key_shapes(&kept), kept, "{kept}");
        }
    }

    /// The walk back over an escape encoded again is bounded, so a long run of `25` (a workflow's
    /// HTTP answer reaches the log filter with up to about 200 KB) is scrubbed in linear time.
    /// Walking back over the whole run at every second position would be quadratic in its length.
    /// It runs on a thread of its own, so a slow one fails at the bound. Control: nothing in it is
    /// a key, so it comes back unchanged.
    #[test]
    fn a_long_run_of_reencoded_escapes_is_scrubbed_in_time() {
        let bound = std::time::Duration::from_secs(if cfg!(debug_assertions) { 30 } else { 10 });
        let (done, scrubbed) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runs = ["25".repeat(500_000), format!("%{}", "25".repeat(500_000))];
            let started = std::time::Instant::now();
            let kept = runs.iter().all(|run| scrub_key_shapes(run) == run.as_str());
            let _ = done.send((started.elapsed(), kept));
        });
        let Ok((took, kept)) = scrubbed.recv_timeout(bound) else {
            panic!("a run of `25` was not scrubbed within {bound:?}");
        };
        assert!(
            kept,
            "control: a run of `25` is no key (scrubbed in {took:?})"
        );
    }

    /// A JSON Web Token's header is read once per run, so a long run of `-eyJ` (each `eyJ` after a
    /// `-` starts a token) is scrubbed in linear time, and so is one whose header run is followed
    /// by `.eyJ` and a long claims run. Reading the header to the run's end for each `eyJ`, then
    /// the claims, would be quadratic in the run's length. Both run on one thread, under one bound
    /// (the fix takes milliseconds), so a slow scan fails at the bound and a panic in it fails as a
    /// panic. Controls: nothing in them is a key, so they come back unchanged; a token after such a
    /// run is still hidden, and so is another shape inside one (the scan still steps one byte at a
    /// time); and so is a token that starts right after the `.` that ends a header run, as the
    /// header's own claims would (what is skipped ends at the header's end, never past its `.`).
    /// Under the same bound, a token followed by a long run of `.`-joined parts runs on over all of
    /// them, each read once, and is hidden whole (the runs above never match, so never reach that
    /// loop).
    #[test]
    fn a_long_run_of_token_headers_is_scrubbed_in_time() {
        let bound = std::time::Duration::from_secs(if cfg!(debug_assertions) { 30 } else { 2 });
        let (done, scrubbed) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runs = [
                "-eyJ".repeat(50_000),
                format!("{}.eyJ{}", "-eyJ".repeat(25_000), "a".repeat(100_000)),
            ];
            let run_on = format!(
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJlLWJ5dGVz{}",
                ".a".repeat(100_000)
            );
            let started = std::time::Instant::now();
            let kept = runs.iter().all(|run| scrub_key_shapes(run) == run.as_str());
            let hidden = scrub_key_shapes(&run_on) == KEY_LABEL;
            let _ = done.send((started.elapsed(), kept, hidden));
        });
        let (took, kept, hidden) = match scrubbed.recv_timeout(bound) {
            Ok(done) => done,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!("a run of `-eyJ` or of a token's parts was not scrubbed within {bound:?}")
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("the scrub of a run of `-eyJ` or of a token's parts panicked")
            }
        };
        assert!(
            kept,
            "control: a run of `-eyJ` is no key (scrubbed in {took:?})"
        );
        assert!(
            hidden,
            "a token with a long run of parts after it is hidden whole (in {took:?})"
        );

        let run = "-eyJ".repeat(8);
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJlLWJ5dGVz";
        let platform = format!("osin_{}", "p6en".repeat(11));
        assert_eq!(
            [
                scrub_key_shapes(&format!("{run} {jwt}")),
                scrub_key_shapes(&format!("{run}-{platform}")),
                scrub_key_shapes(&format!("{run}.eyJb.eyJc.c2lnbmF0dXJl")),
                scrub_key_shapes("eyJa.eyJb.eyJc.c2lnbmF0dXJl"),
            ],
            [
                format!("{run} {KEY_LABEL}"),
                format!("{run}-{KEY_LABEL}"),
                format!("{run}.{KEY_LABEL}"),
                format!("eyJa.{KEY_LABEL}"),
            ]
        );
    }

    /// A token match starts at the first `eyJ…` part it can; taking exactly three parts, a real
    /// token after an `eyJ…` part and a `.` would keep its signature
    /// (`[redacted:key].c2lnbmF0dXJlLWJ5dGVz`), and a signature with a payload that can be guessed
    /// may be enough to rebuild the token. A match runs on over every further `.`-joined part. A
    /// further part runs over every token character but `.`, so a credential glued on by a `.` is
    /// hidden whole, not cut where base64url ends (which would leave its tail:
    /// `[redacted:key]+defghijklmnop`). Controls: a token followed by `.` and a space, or by a `.`
    /// that ends the text, keeps that text; three `eyJ` parts with a short last one are still no
    /// token.
    #[test]
    fn a_token_after_an_eyj_part_is_hidden_to_its_end() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJlLWJ5dGVz";
        for (text, hidden) in [
            (format!("eyJx.{jwt}"), KEY_LABEL.to_owned()),
            (
                format!("before eyJx.{jwt} after"),
                format!("before {KEY_LABEL} after"),
            ),
            (format!("eyJx.eyJy.{jwt}"), KEY_LABEL.to_owned()),
            (format!("{jwt}.more.parts"), KEY_LABEL.to_owned()),
            (
                format!("{jwt}.whsec_abc+defghijklmnop"),
                KEY_LABEL.to_owned(),
            ),
            (
                format!("{jwt}.hvs.CAESIAbc/def0123456789"),
                KEY_LABEL.to_owned(),
            ),
            (
                format!("{jwt}.ghp_0123456789abcdef=ABCDEF"),
                KEY_LABEL.to_owned(),
            ),
        ] {
            let out = scrub_key_shapes(&text);
            assert_eq!(out, hidden, "{text}");
            for piece in jwt.split('.') {
                assert!(!out.contains(piece), "{piece} is left in {out}");
            }
        }
        for (text, kept) in [
            (format!("{jwt}. Next"), format!("{KEY_LABEL}. Next")),
            (format!("{jwt}."), format!("{KEY_LABEL}.")),
            ("eyJa.eyJb.eyJc".to_owned(), "eyJa.eyJb.eyJc".to_owned()),
        ] {
            assert_eq!(scrub_key_shapes(&text), kept, "control: {text}");
        }
    }

    /// Spec 081: an npm token is `npm_` and 36 letters or digits; npm's own
    /// environment variables (`npm_config_*`, `npm_package_*`, `npm_lifecycle_event`,
    /// `npm_execpath`) are not tokens and are kept.
    #[test]
    fn npm_tokens_are_hidden_and_npm_variables_are_not() {
        let token = "npm_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789";
        assert_eq!(token.len(), 4 + 36);
        assert_eq!(
            scrub_key_shapes(&format!("NPM_TOKEN={token} next")),
            format!("NPM_TOKEN={KEY_LABEL} next")
        );
        for kept in [
            "npm_config_registry=https://registry.example/",
            "npm_config_cache=/home/app/.npm",
            "npm_package_name=web",
            "npm_package_version=1.2.3",
            "npm_lifecycle_event=build",
            "npm_execpath=/usr/lib/node_modules/npm/bin/npm-cli.js",
            "npm_node_execpath=/usr/bin/node",
        ] {
            assert_eq!(scrub_key_shapes(kept), kept, "{kept}");
        }
    }

    fn redactor() -> Redactor {
        let token = SecretValue::new("npm_s3cr3t-T0KEN/with+chars");
        let short = SecretValue::new("1234567");
        let pw = SecretValue::new("correct horse battery");
        Redactor::new([("NPM_TOKEN", &token), ("PIN", &short), ("PASSWORD", &pw)])
    }

    #[test]
    fn values_and_their_encodings_are_hidden() {
        let r = redactor();
        let raw = "npm_s3cr3t-T0KEN/with+chars";
        let b64 = base64::engine::general_purpose::STANDARD.encode(raw);
        let b64url = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
        let line = format!(
            "token={raw} b64={b64} url={b64url} q={} pw=correct horse battery pin=1234567",
            url_encode(raw)
        );
        let out = r.redact(&line);
        assert!(!out.contains(raw), "{out}");
        assert!(!out.contains(&b64), "{out}");
        assert!(!out.contains(&b64url), "{out}");
        assert!(!out.contains(&url_encode(raw)), "{out}");
        assert!(!out.contains("correct horse battery"), "{out}");
        assert!(out.contains("[redacted:NPM_TOKEN]"), "{out}");
        assert!(out.contains("[redacted:PASSWORD]"), "{out}");
        // Known-good control: a value under 8 bytes is not hidden (and setting it warns).
        assert!(out.contains("pin=1234567"), "{out}");
        assert!(Redactor::too_short(&SecretValue::new("1234567")));
    }

    /// A secret held inside a longer value is hidden in that value's URL-safe base64 wherever it
    /// sits, not only where it starts a group of three bytes. The text around it is `?~>` over and
    /// over, whose URL-safe base64 holds `_` or `-` in every group, so the value's standard chunks
    /// match none of it; and the stream ends past the secret, before the value's end, so the
    /// value's own form does not match (as in a line past the window a step reads beyond a cut).
    /// The failure it guards against: `kept at [31, 32, 34, 35]` (at 30 and 33 the secret's own
    /// base64 matches). Control: the stream printed whole is hidden as the value.
    #[test]
    fn a_held_secret_is_hidden_in_the_url_safe_base64_of_its_value_wherever_it_sits() {
        let url_safe = |text: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text);
        let held = SecretValue::new("held-s3cret-Zq9");
        let around = "?~>".repeat(40);
        let mut kept = Vec::new();
        for at in 30..36 {
            let value = format!("{}{}{around}", &around[..at], held.expose());
            let whole = SecretValue::new(value.clone());
            let r = Redactor::with_held([("APP_URL", &whole)], [("APP_URL", &held)]);
            let stream = url_safe(&value);
            let end = at + held.expose().len();
            let inside = &stream[at.div_ceil(3) * 4..end / 3 * 4];
            let out = r.redact(&format!("token: {}", &stream[..end.div_ceil(3) * 4 + 8]));
            if out.contains(inside) || !out.contains("[redacted:APP_URL]") {
                kept.push(at);
            }
            assert_eq!(r.redact(&stream), "[redacted:APP_URL]", "control");
        }
        assert!(kept.is_empty(), "kept at {kept:?}");
    }

    /// A value with capitals, URL-encoded with lower-case hex digits, is hidden. Lower-casing the
    /// whole encoded value, its capitals too, would match only a value with none and keep
    /// `q=Pass%20Word%2f42%21Xyz`. Control: upper-case hex is hidden too.
    #[test]
    fn a_value_with_capitals_is_hidden_url_encoded_with_lower_case_hex() {
        let value = SecretValue::new("Pass Word/42!Xyz");
        let r = Redactor::new([("APP_PASSWORD", &value)]);
        assert_eq!(
            r.redact("q=Pass%20Word%2f42%21Xyz"),
            "q=[redacted:APP_PASSWORD]"
        );
        assert_eq!(
            r.redact("q=Pass%20Word%2F42%21Xyz"),
            "q=[redacted:APP_PASSWORD]",
            "control"
        );
    }

    /// A secret printed as hex (`xxd -p`, `.hex()`, `%x`), in lower or upper case, is hidden.
    /// Control: the value as it is.
    #[test]
    fn a_secret_printed_as_hex_is_hidden() {
        let value = SecretValue::new("hex-s3cret-Zq9");
        let r = Redactor::new([("APP_TOKEN", &value)]);
        // `hex-s3cret-Zq9`, as `xxd -p` prints it.
        let lower = "6865782d7333637265742d5a7139";
        let upper = lower.to_uppercase();
        let kept: Vec<String> = [format!("xxd={lower}"), format!("xxd={upper}")]
            .into_iter()
            .filter(|text| r.redact(text) != "xxd=[redacted:APP_TOKEN]")
            .collect();
        assert!(kept.is_empty(), "kept: {kept:?}");
        assert_eq!(
            r.redact("t=hex-s3cret-Zq9"),
            "t=[redacted:APP_TOKEN]",
            "control"
        );
    }

    /// A secret over 30 bytes printed with `xxd -p`, which writes 60 hex digits a line, is hidden
    /// line by line, in lower case and in upper case (`xxd -p -u`). Controls: its hex on one line
    /// is hidden; the last line of a 34-byte value holds 4 of its bytes and is kept, as a value
    /// under [`MIN_REDACT_BYTES`] is, a line of the value, so with the floor removed it fails:
    /// `left: "[redacted:APP_KEY]"`, `right: "68324a71"`.
    #[test]
    fn a_secret_printed_with_xxd_p_is_hidden_line_by_line() {
        let token = SecretValue::new("tok_4f9Qz7Lm2Xc8Vb1Nn6Rt3Yw5Ke0Pa-Sd_Gh!x");
        let r = Redactor::new([("API_TOKEN", &token)]);
        // `printf %s "$TOKEN" | xxd -p`.
        let printed = [
            "746f6b5f346639517a374c6d325863385662314e6e365274335977354b65",
            "3050612d53645f47682178",
        ];
        let kept: Vec<String> = printed
            .iter()
            .flat_map(|line| [(*line).to_owned(), line.to_uppercase()])
            .filter(|line| r.redact(line) != "[redacted:API_TOKEN]")
            .collect();
        assert!(kept.is_empty(), "kept: {kept:?}");
        assert_eq!(
            r.redact(&printed.concat()),
            "[redacted:API_TOKEN]",
            "control"
        );
        let value = SecretValue::new("k9Lm2Xc8Vb1Nn6Rt3Yw5Ke0Pa7Sd4Gh2Jq");
        let r = Redactor::new([("APP_KEY", &value)]);
        // Its last 4 bytes, `h2Jq`, on a line of their own: `xxd -p` prints `6b39…3447`, then
        // this.
        assert_eq!(r.redact("68324a71"), "68324a71", "control");
    }

    /// A plain secret inside a text that is base64-encoded whole (a registry's `auth` field,
    /// `base64(user:password)`; a `.env` file encoded whole; a token's claim) is hidden in that
    /// text's base64, standard and URL-safe, padded and not, wherever it starts in it: every whole
    /// group of three bytes it covers is, and at most two bytes at each end may show. Its bytes
    /// (`>?~`) encode to `+` and `/` in every group of three it may start, so the two alphabets
    /// differ wherever it sits (a secret with neither would let one alphabet pass for both). The
    /// failures it guards against: with the URL-safe alphabet alone, `shown: [(0, 1, "standard"),
    /// (0, 1, "standard, no padding"), …]`; with the standard one alone, `shown: [(0, 1,
    /// "url-safe"), …]`; one group short at the end, `shown: [(0, 1, "standard"), (0, 1, "standard,
    /// no padding"), (0, 1, "url-safe"), …]`.
    #[test]
    fn a_secret_is_hidden_in_the_base64_of_a_text_that_holds_it_wherever_it_sits() {
        let secret = SecretValue::new("k>?~s3cr>?~et-Zq>?~9");
        let bytes = secret.expose().as_bytes();
        let marker = "[redacted:REGISTRY_PASSWORD]";
        let r = Redactor::new([("REGISTRY_PASSWORD", &secret)]);
        let standard = base64::engine::general_purpose::STANDARD_NO_PAD;
        let url_safe = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        for skip in 0..3 {
            let whole = &bytes[skip..skip + (bytes.len() - skip) / 3 * 3];
            assert_ne!(standard.encode(whole), url_safe.encode(whole), "{skip}");
        }
        let engines = [
            ("standard", base64::engine::general_purpose::STANDARD),
            ("standard, no padding", standard),
            ("url-safe", base64::engine::general_purpose::URL_SAFE),
            ("url-safe, no padding", url_safe),
        ];
        let mut shown = Vec::new();
        for at in 0..6 {
            for after in [0, 1, 2, 5] {
                let text = [&b"ci12:"[..at], bytes, &b"@ex.c"[..after]].concat();
                let end = at + bytes.len();
                // The secret's whole groups: none of them may show.
                let (lo, hi) = (at.div_ceil(3) * 4, end / 3 * 4);
                for (name, engine) in &engines {
                    let encoded = engine.encode(&text);
                    let out = r.redact(&encoded);
                    let hidden = out.matches(marker).count() == 1
                        && out.find(marker).is_some_and(|a| {
                            let tail = &out[a + marker.len()..];
                            let b = encoded.len().saturating_sub(tail.len());
                            a <= lo
                                && b >= hi
                                && encoded.get(..a) == out.get(..a)
                                && encoded.get(b..) == Some(tail)
                        });
                    if !hidden {
                        shown.push((at, after, *name));
                    }
                }
            }
        }
        assert!(shown.is_empty(), "shown: {shown:?}");
    }

    /// A run of whole base64 groups looked for inside a longer text covers at least
    /// [`MIN_REDACT_BYTES`] of the value's bytes, so an 8-byte secret does not hide unrelated
    /// base64 that shares 6 of its bytes. The failure it guards against:
    /// `eyJw[redacted:P]ZCI6IngifQ==`. Controls: the secret's own base64 is hidden; values of 8, 9,
    /// 10 and 11 bytes have runs from none, one, two and all three of the places a group may start,
    /// in both alphabets.
    #[test]
    fn an_unaligned_base64_run_covers_at_least_8_bytes_of_a_value() {
        let r = Redactor::new([("P", &SecretValue::new("Password"))]);
        // `{"password":"x"}`.
        assert_eq!(
            r.redact("eyJwYXNzd29yZCI6IngifQ=="),
            "eyJwYXNzd29yZCI6IngifQ=="
        );
        assert_eq!(r.redact("UGFzc3dvcmQ="), "[redacted:P]", "control");
        let runs = |value: &str| shifted(value, MIN_REDACT_BYTES).len();
        assert_eq!(
            ["Password", "Password1", "Password12", "Password123"].map(runs),
            [0, 2, 4, 6],
            "control"
        );
    }

    /// A value percent-encoded with a space written `+`, with `!'()*` kept as they are, and with
    /// `/` kept, is hidden. The value holds each of `'()*` (with `!` alone kept, the second form
    /// would go untested: a matcher that keeps only `!` gives `kept:
    /// ["q=Pass%20Word%2F42!X(y)'z*"]`). Control: RFC 3986's form.
    #[test]
    fn a_value_is_hidden_percent_encoded_by_each_rule() {
        let value = SecretValue::new("Pass Word/42!X(y)'z*");
        let r = Redactor::new([("APP_PASSWORD", &value)]);
        let kept: Vec<&str> = [
            "q=Pass+Word%2F42%21X%28y%29%27z%2A",
            "q=Pass%20Word%2F42!X(y)'z*",
            "q=Pass%20Word/42%21X%28y%29%27z%2A",
        ]
        .into_iter()
        .filter(|text| r.redact(text) != "q=[redacted:APP_PASSWORD]")
        .collect();
        assert!(kept.is_empty(), "kept: {kept:?}");
        assert_eq!(
            r.redact("q=Pass%20Word%2F42%21X%28y%29%27z%2A"),
            "q=[redacted:APP_PASSWORD]",
            "control"
        );
    }

    /// Letters and digits from a fixed seed, not repeating: patterns of a value that repeats a
    /// short text collapse, and its cost does not show.
    fn noise(seed: u64, len: usize) -> String {
        const DIGITS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
        let mut x = seed | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                char::from(DIGITS[usize::try_from(x % 62).unwrap_or(0)])
            })
            .collect()
    }

    /// A rendered configuration of about `size` bytes: `secret` in its first line, then lines of
    /// `NAME=value` that do not repeat.
    fn rendered_config(secret: &str, size: usize) -> String {
        use std::fmt::Write as _;
        let mut out = format!("DATABASE_URL=postgres://app:{secret}@db.example.com/app\n");
        let mut i = 0u64;
        while out.len() < size - 64 {
            let _ = writeln!(out, "SERVICE_{i:05}_TOKEN={}", noise(i + 7, 40));
            i += 1;
        }
        out
    }

    /// A value made of text and secrets is not looked for at every place in a longer base64, and
    /// its hex is not cut as `xxd -p` prints it: the secrets it holds are, and the rest of it is
    /// text. No such form of it is a pattern, every one of its secret's is, and in the base64 of a
    /// text that holds it one byte in, its secret is hidden and the text before it is not. Taken as
    /// plain ones, the made values give `left: 272` forms of it.
    #[test]
    fn a_value_made_of_pieces_is_looked_for_inside_a_longer_text_by_its_secrets() {
        let secret = SecretValue::new(noise(99, 40));
        let value = SecretValue::new(rendered_config(secret.expose(), 4096));
        let Ok((patterns, _)) = patterns(
            [],
            [("APP_CONFIG", &value)],
            [("APP_CONFIG", &secret)],
            UNBOUNDED,
        ) else {
            panic!("no bound");
        };
        // Its forms from a group's start are its own base64, which it keeps.
        let aligned = super::parts(value.expose());
        let own: std::collections::HashSet<String> = shifted(value.expose(), MIN_REDACT_BYTES)
            .into_iter()
            .chain(super::xxd_lines(value.expose()))
            .filter(|form| !aligned.contains(form))
            .collect();
        assert_eq!(patterns.iter().filter(|p| own.contains(*p)).count(), 0);
        let held: Vec<String> = shifted(secret.expose(), HELD_RUN_BYTES)
            .into_iter()
            .chain(super::xxd_lines(secret.expose()))
            .collect();
        assert!(held.iter().all(|form| patterns.contains(form)), "control");
        let r = Redactor::with_pieces([], [("APP_CONFIG", &value)], [("APP_CONFIG", &secret)]);
        let at = 1 + "DATABASE_URL=postgres://app:".len();
        let text = format!("x{}", value.expose());
        let encoded = base64::engine::general_purpose::STANDARD.encode(&text);
        let out = r.redact(&encoded);
        let (lo, hi) = (at.div_ceil(3) * 4, (at + 40) / 3 * 4);
        assert!(out.starts_with(&encoded[..lo]), "{out}");
        assert!(!out.contains(&encoded[lo..hi]), "{out}");
        assert!(out.contains("[redacted:APP_CONFIG]"), "{out}");
    }

    /// A held secret of 8, 9 or 10 bytes inside a value made of pieces is hidden in the base64 of a
    /// text that holds that value, standard and URL-safe, wherever it sits: at most two bytes at
    /// each end may show. The value has no runs of its own, so its secret's runs cover two groups,
    /// not a plain value's 8 bytes. The failure it guards against: `shown: [(8, 0, "standard"), (8,
    /// 0, "url-safe"), (8, 2, "standard"), (8, 2, "url-safe"), (9, 0, "standard"), (9, 0,
    /// "url-safe"), (9, 2, "standard"), (9, 2, "url-safe"), (10, 2, "standard"), (10, 2,
    /// "url-safe")]`. Control: with one `x` the secret starts a group of three, and is hidden
    /// either way.
    #[test]
    fn a_short_secret_held_in_a_value_made_of_pieces_is_hidden_in_its_base64_wherever_it_sits() {
        let marker = "[redacted:DATABASE_URL]";
        let mut shown = Vec::new();
        for secret in ["Zq9xK2mW", "Zq9xK2mWa", "Zq9xK2mWab"].map(SecretValue::new) {
            let value = SecretValue::new(format!(
                "postgres://app:{}@db.example.com:5432/app",
                secret.expose()
            ));
            let r =
                Redactor::with_pieces([], [("DATABASE_URL", &value)], [("DATABASE_URL", &secret)]);
            for k in 0..3 {
                let head = format!("APP_ENV=prod{}\nDATABASE_URL=", "x".repeat(k));
                let text = format!("{head}{}\nOTHER=1\n", value.expose());
                let at = head.len() + "postgres://app:".len();
                let end = at + secret.expose().len();
                let (lo, hi) = (at.div_ceil(3) * 4, end / 3 * 4);
                for (engine, alphabet) in [
                    (base64::engine::general_purpose::STANDARD, "standard"),
                    (base64::engine::general_purpose::URL_SAFE, "url-safe"),
                ] {
                    let encoded = engine.encode(&text);
                    let out = r.redact(&encoded);
                    let hidden = out.matches(marker).count() == 1
                        && out.split_once(marker).is_some_and(|(before, after)| {
                            before.len() <= lo
                                && encoded.starts_with(before)
                                && encoded.ends_with(after)
                                && encoded.len() - after.len() >= hi
                        });
                    if !hidden {
                        shown.push((secret.expose().len(), k, alphabet));
                    }
                }
            }
        }
        assert!(shown.is_empty(), "shown: {shown:?}");
    }

    /// The cost of a redactor for values that do not repeat. A random 64 KiB value of letters and
    /// digits, the longest the platform writes, builds into a matcher of at most 16 MiB (11.6 MiB);
    /// a rendered configuration of 1 MiB made of pieces ([`crate::config::MAX_RESOLVED_BYTES`], the
    /// most one holds), held with its secret, makes at most 20 MiB of patterns, counted, not built
    /// (a debug build takes a minute); taken as plain ones, the made values come to `left:
    /// 25241072` bytes. It guards these two shapes against growth, not every value: 64 KiB of
    /// JSON-like text is 17.1 MiB, and an external store's entry, read up to 1 MiB, 182.5 MiB.
    #[test]
    fn a_redactor_for_values_that_do_not_repeat_stays_within_its_cost() {
        let random = SecretValue::new(noise(5, crate::MAX_VALUE_BYTES));
        let r = Redactor::new([("RANDOM", &random)]);
        let memory = r.matcher.as_ref().map_or(0, AhoCorasick::memory_usage);
        assert!(memory <= 16 << 20, "{memory}");
        let secret = SecretValue::new(noise(99, 40));
        let value = SecretValue::new(rendered_config(
            secret.expose(),
            crate::config::MAX_RESOLVED_BYTES,
        ));
        let Ok((patterns, _)) = patterns(
            [],
            [("APP_CONFIG", &value)],
            [("APP_CONFIG", &secret)],
            UNBOUNDED,
        ) else {
            panic!("no bound");
        };
        let bytes: usize = patterns.iter().map(String::len).sum();
        assert!(bytes <= 20 << 20, "left: {bytes}");
    }

    /// A log keeps one line per entry and filters each on its own, so a value that spans lines (a
    /// key, JSON credentials, a file ending in a newline) is hidden line by line, its indentation
    /// and a line's `\r` kept, each line in its encodings too (a JSON line by its value part), and
    /// its base64 wrapped at 64 or 76 columns line by line as well. Controls: the whole value is
    /// still hidden in one text; the armor lines and a line under 8 bytes are kept (they hide
    /// nothing); the shape scrubber alone leaves a key's body line as it is.
    #[test]
    fn a_value_that_spans_lines_is_hidden_line_by_line() {
        let body = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7";
        let key = SecretValue::new(format!(
            "-----BEGIN PRIVATE KEY-----\r\n{body}\r\nZm9vYmFyYmF6cXV4\r\n-----END PRIVATE KEY-----\r\n"
        ));
        let creds = SecretValue::new(
            "{\n  \"account\": \"deployer@example.com\",\n  \"token\": \"tok-0123456789abcdef\"\n}\n",
        );
        let token = SecretValue::new("tok-one-line-0123\n");
        let r = Redactor::new([("KEY", &key), ("CREDS", &creds), ("TOKEN", &token)]);
        for (line, hidden) in [
            (format!("{body}\r"), "[redacted:KEY]\r".to_owned()),
            ("Zm9vYmFyYmF6cXV4".to_owned(), "[redacted:KEY]".to_owned()),
            // `account` names no secret and an address is not shaped like one: its line is hidden
            // whole, the address alone kept.
            (
                "  \"account\": \"deployer@example.com\",".to_owned(),
                "  [redacted:CREDS]".to_owned(),
            ),
            (
                "  \"token\": \"tok-0123456789abcdef\"".to_owned(),
                "  \"token\": \"[redacted:CREDS]\"".to_owned(),
            ),
            (
                "tok-one-line-0123".to_owned(),
                "[redacted:TOKEN]".to_owned(),
            ),
            (
                format!(
                    "b64={}",
                    base64::engine::general_purpose::STANDARD.encode("tok-one-line-0123")
                ),
                "b64=[redacted:TOKEN]".to_owned(),
            ),
        ] {
            assert_eq!(r.redact(&line), hidden, "{line}");
        }
        let wrapped = base64::engine::general_purpose::STANDARD.encode(creds.expose());
        for width in [64, 76] {
            let lines: Vec<&str> = (0..wrapped.len())
                .step_by(width)
                .map(|at| &wrapped[at..(at + width).min(wrapped.len())])
                .collect();
            assert!(lines.len() > 1, "the base64 is wrapped at {width}");
            for line in lines.iter().filter(|line| line.len() >= 8) {
                assert_eq!(r.redact(line), "[redacted:CREDS]", "{width}: {line}");
            }
        }
        // Controls.
        let whole = r.redact(&format!("start {} end", key.expose()));
        assert!(
            !whole.contains(body) && whole.contains("[redacted:KEY]"),
            "{whole}"
        );
        for kept in [
            "-----BEGIN PRIVATE KEY-----",
            "-----END PRIVATE KEY-----",
            "}",
            "deployer@example.com",
        ] {
            assert_eq!(r.redact(kept), kept);
        }
        assert_eq!(scrub_key_shapes(body), body);
    }

    /// A line of a value that spans lines shaped `key: value`, `"key": "value",`, `key=value` or
    /// `<tag>value</tag>` is hidden by its value part, not as the whole line, where the value may
    /// be a secret (its key names one): the value printed on its own (a query tool's raw output, a
    /// JSON string's lines) or in compacted JSON is hidden too, and a line of structure that every
    /// file of its format shares hides nothing in other steps' output. A value of a key that names
    /// no secret, not shaped like one, hides its line whole and is kept on its own
    /// (`client_email`). Lines of markup only and section headers hide nothing; a line with no such
    /// shape (a token) is still hidden whole. Control: a printed manifest that shares the secrets'
    /// structure is kept as it is.
    #[test]
    fn a_shaped_line_hides_its_value_and_never_its_structure() {
        let manifest = SecretValue::new(
            "apiVersion: v1\nkind: Config\nservers:\n- name: main\n  token: tok-9f8e7d6c5b4a3210\n",
        );
        let creds = SecretValue::new(
            "{\n  \"type\": \"robot\",\n  \"client_email\": \"robot@example.com\",\n  \"private_key\": \
             \"-----BEGIN PRIVATE KEY-----\\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcw\\n-----END PRIVATE \
             KEY-----\\n\"\n}\n",
        );
        let env = SecretValue::new("always-auth=true\nexport DB_PASSWORD=\"env-pa55w0rd-0123\"\n");
        let ini = SecretValue::new("[default]\nsecret_key = ini-secret-0123456789\n");
        let xml = SecretValue::new(
            "<servers>\n  <server>\n    <password>xml-pa55w0rd-0123</password>\n  </server>\n</servers>\n",
        );
        let token = SecretValue::new("first-token-line-0123\nsecond-token-line-4567\n");
        let r = Redactor::new([
            ("MANIFEST", &manifest),
            ("CREDS", &creds),
            ("ENV", &env),
            ("INI", &ini),
            ("XML", &xml),
            ("TOKEN", &token),
        ]);
        for (text, hidden) in [
            ("tok-9f8e7d6c5b4a3210", "[redacted:MANIFEST]"),
            (
                "  token: tok-9f8e7d6c5b4a3210",
                "  token: [redacted:MANIFEST]",
            ),
            (
                "  \"client_email\": \"robot@example.com\",",
                "  [redacted:CREDS]",
            ),
            // The key printed raw, its JSON string's escapes undone: line by line.
            ("MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcw", "[redacted:CREDS]"),
            ("env-pa55w0rd-0123", "[redacted:ENV]"),
            (
                "DB_PASSWORD=env-pa55w0rd-0123",
                "DB_PASSWORD=[redacted:ENV]",
            ),
            ("ini-secret-0123456789", "[redacted:INI]"),
            ("xml-pa55w0rd-0123", "[redacted:XML]"),
            ("first-token-line-0123", "[redacted:TOKEN]"),
        ] {
            assert_eq!(r.redact(text), hidden, "{text}");
        }
        // Control: another step's manifest, of the same formats, is kept line by line.
        for kept in [
            "apiVersion: v1",
            "kind: Config",
            "servers:",
            "- name: main",
            "[default]",
            "<servers>",
            "  <server>",
            "  </server>",
            "always-auth=true",
            "  \"type\": \"robot\",",
            "-----BEGIN PRIVATE KEY-----",
            // An address under a key that names no secret, alone and in compacted JSON.
            "robot@example.com",
            "{\"type\":\"robot\",\"client_email\":\"robot@example.com\"}",
        ] {
            assert_eq!(r.redact(kept), kept);
        }
    }

    /// A tag with attributes is not markup only. Each quoted attribute value of at least
    /// [`MIN_REDACT_BYTES`] is hidden on its own (and so in its line), and an attribute that names
    /// a secret with a shorter value keeps its whole line. Taken as markup only, a line between `<`
    /// and `>` would hide nothing. Controls: tags without attributes, short attribute values that
    /// name no secret, and the same tags with other values are kept.
    #[test]
    fn an_attribute_value_is_hidden_and_a_bare_tag_is_kept() {
        let xml = SecretValue::new(
            "<servers>\n  <server id=\"main\" password=\"attr-pa55w0rd-01\"/>\n  <user \
             username=\"admin\" password='s3cret-pass-01'/>\n  <add key=\"ApiKey\" \
             value=\"attr-api-key-0123\"/>\n  <server id=\"x\" pass=\"short\"/>\n</servers>\n",
        );
        let r = Redactor::new([("XML", &xml)]);
        for (text, hidden) in [
            ("attr-pa55w0rd-01", "[redacted:XML]"),
            (
                "<server password=\"attr-pa55w0rd-01\"/>",
                "<server password=\"[redacted:XML]\"/>",
            ),
            ("s3cret-pass-01", "[redacted:XML]"),
            ("attr-api-key-0123", "[redacted:XML]"),
            ("  <server id=\"x\" pass=\"short\"/>", "  [redacted:XML]"),
        ] {
            assert_eq!(r.redact(text), hidden, "{text}");
        }
        for kept in [
            "<servers>",
            "  <server>",
            "</servers>",
            "<server id=\"main\">",
            "<user username=\"admin\"/>",
            "<add key=\"ApiKey\"/>",
            "<server id=\"x\" pass=\"other\"/>",
        ] {
            assert_eq!(r.redact(kept), kept);
        }
    }

    /// Spec 082 / H61: the bare value of each line shape is hidden printed on its own: a
    /// single-quoted value with a trailing comma, one with a trailing `# comment`, YAML's `''` and
    /// `\n` escapes, the credential after `Authorization: Bearer`, a JSON list item and a YAML one.
    /// A value part is a pattern of its own only for a key that names a secret (or a `value` right
    /// after a `name` that does) or a value shaped like one: a common long value of a plain key,
    /// printed on its own in another step's output, is kept, and its line as written is hidden
    /// whole. Controls both ways: a secret-named key's long value, a secret-shaped value under a
    /// plain key and a `value` after a secret's `name`, printed on their own, are hidden. The
    /// common names of a secret that hold none of the first words (`MYSQLPWD`, `DB_PW`,
    /// `APP_CREDS`, `NONCE_SALT`, `WALLET_SEED`, `WALLET_MNEMONIC`, `private`, `APP_DSN`) name one
    /// too, so their values, shaped like no secret, are hidden on their own. `MYSQLPWD` ends with
    /// `pwd` only, where `DB_PWD` also starts with `pw`.
    #[test]
    fn a_lines_bare_value_is_hidden_and_a_common_value_is_kept() {
        let config = SecretValue::new(concat!(
            "token: 'sq-token-0123456789',\n",
            "api_key: cm-key-0123456789 # the main one\n",
            "secret: 'it''s-a-secret-0123'\n",
            "password: \"two\\nlines-pass-0123\"\n",
            "Authorization: Bearer br-0123456789abcdef\n",
            "[\n",
            "  \"li-token-0123456789\",\n",
            "]\n",
            "- yl-token-0123456789\n",
            "namespace: production\n",
            "region = us-east-1\n",
            "server: https://api.example.com:6443\n",
            "\"type\": \"service_account\",\n",
            "client_id: plain-9f8e7d6c5b4a3210\n",
            "- name: DB_PASSWORD\n",
            "  value: paired-value-0123\n",
            "MYSQLPWD=Summer2024!\n",
            "DB_PW=Autumn2023?\n",
            "APP_CREDS=Winter-2022-x\n",
            "NONCE_SALT=Spring-2021#\n",
            "WALLET_SEED=garden-lamp-2020\n",
            "WALLET_MNEMONIC=abandon ability able about\n",
            "private: hush-hush-0042\n",
            "APP_DSN=https://reader0042@db.example.com/7\n",
        ));
        let r = Redactor::new([("CONFIG", &config)]);
        let mut wrong = Vec::new();
        for bare in [
            "sq-token-0123456789",
            "cm-key-0123456789",
            "it's-a-secret-0123",
            "lines-pass-0123",
            "br-0123456789abcdef",
            "li-token-0123456789",
            "yl-token-0123456789",
            // Controls: a secret-shaped value under a plain key, a `value` after a secret's `name`.
            "plain-9f8e7d6c5b4a3210",
            "paired-value-0123",
            // `pwd`, `pw`, `cred`, `salt`, `seed`, `mnemonic`, `private` and `dsn`.
            "Summer2024!",
            "Autumn2023?",
            "Winter-2022-x",
            "Spring-2021#",
            "garden-lamp-2020",
            "abandon ability able about",
            "hush-hush-0042",
            "https://reader0042@db.example.com/7",
        ] {
            if r.redact(bare) != "[redacted:CONFIG]" {
                wrong.push(format!("kept: {bare}"));
            }
        }
        for kept in [
            "production",
            "us-east-1",
            "https://api.example.com:6443",
            "service_account",
        ] {
            if r.redact(kept) != kept {
                wrong.push(format!("hidden: {kept} -> {}", r.redact(kept)));
            }
        }
        // The lines as written stay hidden: whole, or by their value.
        for (line, hidden) in [
            ("namespace: production", "[redacted:CONFIG]"),
            ("region = us-east-1", "[redacted:CONFIG]"),
            ("  \"type\": \"service_account\",", "  [redacted:CONFIG]"),
            (
                "token: 'sq-token-0123456789',",
                "token: '[redacted:CONFIG]',",
            ),
            (
                "Authorization: Bearer br-0123456789abcdef",
                "Authorization: [redacted:CONFIG]",
            ),
        ] {
            if r.redact(line) != hidden {
                wrong.push(format!("{line} -> {}", r.redact(line)));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A key that names a secret (password, pass, pin, secret, token, key, auth, credential, pwd,
    /// pw, cred, salt, seed, mnemonic, private, dsn) whose value is under [`MIN_REDACT_BYTES`]
    /// keeps its whole line as a pattern: `password: hunter2` printed as it is stays hidden.
    /// Controls: the short value alone is kept (under the minimum), and so are a key that names no
    /// secret, a flag (`always-auth=true`) and a key with no value.
    #[test]
    fn a_short_value_of_a_secret_named_key_keeps_its_line() {
        let config = SecretValue::new(
            "user: admin\npassword: hunter2\n\"pin\": 1234,\nDB_PASS=abc123\napiKey = k3y-01\n\
             <password>hunter2</password>\nalways-auth=true\nkind: Config\ntoken:\n",
        );
        let r = Redactor::new([("CONFIG", &config)]);
        for (text, hidden) in [
            ("password: hunter2", "[redacted:CONFIG]"),
            ("  password: hunter2", "  [redacted:CONFIG]"),
            ("\"pin\": 1234,", "[redacted:CONFIG]"),
            ("DB_PASS=abc123", "[redacted:CONFIG]"),
            ("apiKey = k3y-01", "[redacted:CONFIG]"),
            ("<password>hunter2</password>", "[redacted:CONFIG]"),
        ] {
            assert_eq!(r.redact(text), hidden, "{text}");
        }
        for kept in [
            "hunter2",
            "user: admin",
            "always-auth=true",
            "kind: Config",
            "token:",
            "password: other1",
        ] {
            assert_eq!(r.redact(kept), kept);
        }
    }

    #[test]
    fn nothing_to_hide_passes_text_through() {
        let r = Redactor::new([]);
        assert!(r.is_empty());
        assert_eq!(r.redact("hello"), "hello");
    }

    /// Spec 082: two redactors together hide what each hides, as one of both would, and where a
    /// value of one overlaps a value of the other the whole of both goes (control: with an empty
    /// other, the same as one redactor; the plain words around are kept).
    #[test]
    fn two_redactors_hide_both_and_every_overlap() {
        let outer = SecretValue::new("abcdefgh-ijklmnop");
        let inner = SecretValue::new("ijklmnop-qrstuvwx");
        let wide = Redactor::new([("OUTER", &outer)]);
        let narrow = Redactor::new([("INNER", &inner)]);
        let text = "a abcdefgh-ijklmnop-qrstuvwx b abcdefgh-ijklmnop c ijklmnop-qrstuvwx d";
        let out = wide.redact_with(&narrow, text);
        assert_eq!(
            out,
            "a [redacted:OUTER] b [redacted:OUTER] c [redacted:INNER] d"
        );
        assert_eq!(
            narrow.redact_with(&wide, text),
            out,
            "the order does not matter"
        );
        let empty = Redactor::new([]);
        let r = redactor();
        let line = "token=npm_s3cr3t-T0KEN/with+chars plain";
        assert_eq!(r.redact_with(&empty, line), r.redact(line));
        assert_eq!(empty.redact_with(&r, line), r.redact(line));
        assert_eq!(empty.redact_with(&empty, line), line);
    }

    /// A redactor past its budget says what it counted when it stopped, and, asked whose values
    /// they are, says so: a workspace's filter names the part that passed. Controls: the bound is
    /// still named, and a deadline names the part too.
    #[test]
    fn an_unbuilt_redactor_says_whose_values_and_what_it_counted() {
        let past = Unbuilt::Budget {
            bytes: 70_000,
            patterns: 300,
            budget: Budget {
                bytes: 65_536,
                patterns: 1 << 20,
            },
        };
        assert_eq!(
            past.to_string(),
            "the secret values pass the filter's budget (65536 bytes of patterns, or 1048576 \
             patterns; 70000 bytes in 300 patterns counted)"
        );
        assert_eq!(
            past.of("the workspace"),
            "the secret values of the workspace pass the filter's budget (65536 bytes of \
             patterns, or 1048576 patterns; 70000 bytes in 300 patterns counted)"
        );
        assert_eq!(
            Unbuilt::Deadline(std::time::Duration::from_secs(25)).of("the workspace"),
            "the secret values of the workspace were not read and built into a filter within 25 s",
            "control"
        );
    }

    /// Each limit of the budget holds at its exact bound: patterns of exactly `bytes` bytes, and
    /// exactly `patterns` of them, build; one byte or one pattern fewer in the budget does not.
    /// Control: the value is hidden within it.
    #[test]
    fn a_budget_holds_at_its_exact_bound() {
        let value = SecretValue::new("exact-bound-value-7x2q");
        let Ok((patterns, _)) = super::patterns([("V", &value)], [], [], Budget::DEFAULT) else {
            panic!("within the default budget");
        };
        let (bytes, count) = (
            patterns.iter().map(String::len).sum::<usize>(),
            patterns.len(),
        );
        let at = |bytes, patterns| {
            Redactor::within([("V", &value)], [], [], Budget { bytes, patterns })
                .unbuilt()
                .cloned()
        };
        assert_eq!(at(bytes, count), None, "at both bounds");
        assert!(
            matches!(at(bytes - 1, count), Some(Unbuilt::Budget { .. })),
            "one byte fewer"
        );
        assert!(
            matches!(at(bytes, count - 1), Some(Unbuilt::Budget { .. })),
            "one pattern fewer"
        );
        assert_eq!(
            Redactor::within(
                [("V", &value)],
                [],
                [],
                Budget {
                    bytes,
                    patterns: count
                }
            )
            .redact("x exact-bound-value-7x2q y"),
            "x [redacted:V] y",
            "control"
        );
    }

    /// A matcher is built when there is room for its patterns beside the builds going in the
    /// process, flows' and builds' alike. A build waits while another takes the room, and goes once
    /// it ends. Without the gate every build would go at once. Controls: it builds once there is
    /// room, a build larger than the room goes when none other does, and one under the small
    /// builds' bound goes beside any. The gates here are small, so the builds are quick (the
    /// process's: [`IN_FLIGHT_BYTES`], [`SMALL_BUILD_BYTES`]).
    #[test]
    fn a_build_waits_for_room_beside_the_builds_going() {
        let gate = Gate::new(64, 1, 64);
        let value = SecretValue::new("room-test-secret-9q4z");
        let taken = gate.enter(64, None, None);
        let (sent, built) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(|| {
                let redactor =
                    Redactor::within_room(&gate, None, [("BIG", &value)], [], [], Budget::DEFAULT);
                sent.send(redactor.unbuilt().is_none()).ok();
            });
            assert!(
                built
                    .recv_timeout(std::time::Duration::from_millis(500))
                    .is_err(),
                "it builds while another build takes the room"
            );
            drop(taken);
            assert_eq!(
                built.recv_timeout(std::time::Duration::from_secs(60)).ok(),
                Some(true),
                "control: it builds once there is room"
            );
        });
        let alone = Gate::new(1, 1, 1);
        assert!(
            Redactor::within_room(&alone, None, [("BIG", &value)], [], [], Budget::DEFAULT)
                .unbuilt()
                .is_none(),
            "control: larger than the room, it goes when none other does"
        );
        let busy = Gate::new(64, SMALL_BUILD_BYTES, 64);
        let _taken = busy.enter(64, None, None);
        assert!(
            Redactor::within_room(&busy, None, [("SMALL", &value)], [], [], Budget::DEFAULT)
                .unbuilt()
                .is_none(),
            "control: a small build goes beside any"
        );
    }

    /// One owner's builds take at most its share of the room, so another owner's build goes while
    /// the first owner's next one waits; and a build that may wait only so long gives up past it
    /// and withholds, saying it was not built in time. Without shares, one owner's builds could
    /// take all the room, and every other owner's would wait behind them with no end. Controls: the
    /// other owner's build goes at once, the first owner's goes once its own room is freed, and a
    /// build of no owner has no share.
    #[test]
    fn one_owners_builds_take_at_most_its_share_of_the_room() {
        let gate = Gate::new(4096, 1, 2048);
        let value = SecretValue::new("share-test-secret-4k7w");
        let first = gate.enter(1024, Some("ws_a"), None);
        let second = gate.enter(1024, Some("ws_a"), None);
        let wait = std::time::Duration::from_millis(300);
        let refused = Redactor::within_room(
            &gate,
            Some(&Room::waiting("ws_a", wait)),
            [("A", &value)],
            [],
            [],
            Budget::DEFAULT,
        );
        let other = Redactor::within_room(
            &gate,
            Some(&Room::waiting("ws_b", wait)),
            [("B", &value)],
            [],
            [],
            Budget::DEFAULT,
        );
        assert_eq!(
            (refused.unbuilt(), other.unbuilt()),
            (Some(&Unbuilt::Deadline(wait)), None),
            "(the first owner's third build, another owner's build)"
        );
        drop((first, second));
        assert!(
            Redactor::within_room(
                &gate,
                Some(&Room::waiting("ws_a", wait)),
                [("A", &value)],
                [],
                [],
                Budget::DEFAULT,
            )
            .unbuilt()
            .is_none(),
            "control: it goes once its own room is freed"
        );
        let _taken = (
            gate.enter(1024, Some("ws_a"), None),
            gate.enter(1024, Some("ws_a"), None),
        );
        assert!(
            gate.enter(1024, None, Some(std::time::Instant::now()))
                .is_some(),
            "control: a build of no owner has no share"
        );
    }

    /// Two owners whose builds fill the room, each with more waiting, do not hold a third owner's
    /// build back longer than one of theirs takes: it goes when the first of theirs ends, before
    /// every build they have waiting, since a build of an owner with nothing going goes first.
    /// Otherwise the waiters would race for each room freed, and those of an owner with many would
    /// win most. Control: the flooding owners' builds all go once there is room.
    #[test]
    fn an_owner_with_nothing_going_goes_before_owners_that_fill_the_room() {
        use std::sync::{PoisonError, RwLock, mpsc};
        use std::time::{Duration, Instant};
        let gate = Gate::new(4096, 1, 2048);
        let release = RwLock::new(());
        let held = release.write().unwrap_or_else(PoisonError::into_inner);
        let mut going = vec![
            gate.enter(1024, Some("ws_a"), None),
            gate.enter(1024, Some("ws_a"), None),
            gate.enter(1024, Some("ws_b"), None),
            gate.enter(1024, Some("ws_b"), None),
        ];
        // Until `n` builds wait at the gate, however loaded the machine (a fixed sleep let the
        // third owner's build ask before all of theirs were in line, or after the room freed).
        let in_line = |gate: &Gate, n: usize| {
            let deadline = Instant::now() + Duration::from_mins(1);
            let waiting = || {
                gate.used
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .waiting
                    .len()
            };
            while waiting() < n && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            // A stall fails here, saying so, not at an assertion about the order.
            let waited = waiting();
            assert!(
                waited >= n,
                "only {waited} of {n} builds waited at the gate within a minute"
            );
        };
        let (sent, got) = mpsc::channel();
        std::thread::scope(|s| {
            for owner in ["ws_a", "ws_b"].repeat(4) {
                let (gate, release, sent) = (&gate, &release, sent.clone());
                s.spawn(move || {
                    let until = Instant::now() + Duration::from_mins(2);
                    let permit = gate.enter(1024, Some(owner), Some(until));
                    sent.send((owner, permit.is_some())).ok();
                    drop(release.read().unwrap_or_else(PoisonError::into_inner));
                    drop(permit);
                });
            }
            in_line(&gate, 8);
            {
                let (gate, sent) = (&gate, sent.clone());
                s.spawn(move || {
                    let until = Instant::now() + Duration::from_mins(1);
                    let permit = gate.enter(1024, Some("ws_c"), Some(until));
                    sent.send(("ws_c", permit.is_some())).ok();
                });
            }
            in_line(&gate, 9);
            // One of `ws_a`'s builds ends.
            drop(going.remove(0));
            let first = got.recv_timeout(Duration::from_mins(1));
            assert_eq!(
                first,
                Ok(("ws_c", true)),
                "the first build to go once one of the flooding owners' ends"
            );
            drop(held);
            drop(going);
            let flooding: Vec<bool> = (0..8)
                .filter_map(|_| got.recv_timeout(Duration::from_mins(1)).ok())
                .map(|(_, went)| went)
                .collect();
            assert_eq!(
                flooding,
                vec![true; 8],
                "control: the flooding owners' builds all go once there is room"
            );
        });
    }

    /// Owners whose one build fills their share take turns with a third owner's: when one of theirs
    /// ends, the third's goes before their builds waiting, since its owner's went longest ago
    /// (never), and when the other's ends, the first owner's oldest waiter goes, its owner's turn
    /// being older than the other's. Otherwise an owner whose one build ended would have nothing
    /// going, so its older waiters would go first, as often as it asked. Control: every build goes
    /// once there is room.
    #[test]
    fn owners_whose_one_build_fills_their_share_take_turns_with_a_third() {
        use std::sync::{PoisonError, RwLock, mpsc};
        use std::time::{Duration, Instant};
        let gate = Gate::new(2048, 1, 1024);
        let release = RwLock::new(());
        let held = release.write().unwrap_or_else(PoisonError::into_inner);
        let mut a_going = gate.enter(1024, Some("ws_a"), None);
        let mut b_going = gate.enter(1024, Some("ws_b"), None);
        let waiting = |gate: &Gate| {
            gate.used
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .waiting
                .len()
        };
        let (sent, got) = mpsc::channel();
        std::thread::scope(|s| {
            let ask = |owner: &'static str, n: usize, wait: Duration| {
                let (gate, release, sent) = (&gate, &release, sent.clone());
                let before = waiting(gate);
                s.spawn(move || {
                    let permit = gate.enter(1024, Some(owner), Some(Instant::now() + wait));
                    sent.send((owner, n, permit.is_some())).ok();
                    drop(release.read().unwrap_or_else(PoisonError::into_inner));
                    drop(permit);
                });
                // Each is in line before the next asks, however loaded the machine: the
                // tickets go in this order.
                let deadline = Instant::now() + Duration::from_mins(1);
                while waiting(gate) == before && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(1));
                }
                assert!(
                    waiting(gate) > before,
                    "{owner}'s build {n} did not wait at the gate within a minute"
                );
            };
            for owner in ["ws_a", "ws_b"] {
                for n in 0..3 {
                    ask(owner, n, Duration::from_mins(2));
                }
            }
            ask("ws_c", 0, Duration::from_mins(2));
            // `ws_a`'s build ends.
            drop(a_going.take());
            let first = got.recv_timeout(Duration::from_mins(1));
            // `ws_b`'s build ends.
            drop(b_going.take());
            let second = got.recv_timeout(Duration::from_mins(1));
            assert_eq!(
                (first, second),
                (Ok(("ws_c", 0, true)), Ok(("ws_a", 0, true))),
                "(the first to go once ws_a's build ends, the next once ws_b's ends)"
            );
            drop(held);
            let rest: Vec<bool> = (0..5)
                .filter_map(|_| got.recv_timeout(Duration::from_mins(2)).ok())
                .map(|(_, _, went)| went)
                .collect();
            assert_eq!(rest, vec![true; 5], "control: every build goes");
        });
    }

    /// Owners that build one at a time keep their turn while they have nothing going or waiting, so
    /// a waiting owner goes before any of them goes twice. X, Y and Z each have a build going and V
    /// a small one, then V asks for room that only frees when two of theirs have ended. Each of
    /// X's, Y's and Z's builds ends in turn and its owner asks again at once, twice over: each goes
    /// once before V (their builds went before V's), then V goes. Otherwise an owner with nothing
    /// going or waiting would come back at turn 0, and go before V as often as it asked.
    #[test]
    fn owners_that_build_one_at_a_time_keep_their_turn_while_idle() {
        use std::collections::BTreeMap;
        use std::sync::{PoisonError, mpsc};
        use std::time::{Duration, Instant};

        use super::Permit;
        let gate = Gate::new(4096, 1, 2048);
        let used = || gate.used.lock().unwrap_or_else(PoisonError::into_inner);
        // The owners whose builds went since `before`, in the order they went.
        let went = |before: &BTreeMap<String, u64>| {
            let mut went: Vec<(u64, String)> = used()
                .last
                .iter()
                .filter(|(owner, turn)| before.get(*owner) != Some(*turn))
                .map(|(owner, turn)| (*turn, owner.clone()))
                .collect();
            went.sort();
            went.into_iter().map(|(_, owner)| owner).collect::<Vec<_>>()
        };
        // Waits until the build after ticket `ticket` has asked and no waiting build can go.
        let settle = |ticket: u64| {
            let deadline = Instant::now() + Duration::from_mins(1);
            while Instant::now() < deadline {
                {
                    let used = used();
                    if used.next > ticket
                        && used
                            .next_in_line(&gate)
                            .is_none_or(|t| !used.in_room(used.waiting[&t].bytes, &gate))
                    {
                        return;
                    }
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let owners = ["ws_x", "ws_y", "ws_z"];
        let mut going: Vec<Option<Permit<'_>>> = owners
            .iter()
            .map(|owner| gate.enter(1300, Some(owner), None))
            .collect();
        let small = gate.enter(100, Some("ws_v"), None);
        let (sent, got) = mpsc::channel();
        let order = std::thread::scope(|s| {
            // `owner` asks for `bytes`; its permit comes back over `got` once it goes.
            let ask = |n: usize, owner: &'static str, bytes: usize| {
                let (gate, sent) = (&gate, sent.clone());
                let ticket = used().next;
                s.spawn(move || {
                    let until = Instant::now() + Duration::from_mins(2);
                    sent.send((n, gate.enter(bytes, Some(owner), Some(until))))
                        .ok();
                });
                settle(ticket);
            };
            let mut held: Vec<Option<Permit<'_>>> = (0..4).map(|_| None).collect();
            let mut answered = 0;
            let mut order = Vec::new();
            let before = used().last.clone();
            ask(3, "ws_v", 1500);
            order.extend(went(&before));
            for round in 0..2 {
                for (n, owner) in owners.into_iter().enumerate() {
                    let before = used().last.clone();
                    // The owner's build going ends: the first one, then the one it asked again for.
                    if round == 0 {
                        drop(going[n].take());
                    } else {
                        while held[n].is_none() {
                            match got.recv_timeout(Duration::from_mins(1)) {
                                Ok((m, permit)) => {
                                    held[m] = permit;
                                    answered += 1;
                                }
                                Err(_) => break,
                            }
                        }
                        drop(held[n].take());
                    }
                    ask(n, owner, 1300);
                    order.extend(went(&before));
                }
            }
            drop(held);
            drop(going);
            drop(small);
            // The builds still waiting go once the room is free: seven asked in all.
            while answered < 7 && got.recv_timeout(Duration::from_mins(2)).is_ok() {
                answered += 1;
            }
            order
        });
        assert_eq!(
            order,
            ["ws_x", "ws_y", "ws_z", "ws_v", "ws_x"],
            "the builds that went, in order, as X's, Y's and Z's builds ended twice over"
        );
    }

    /// The turns a gate keeps for owners with nothing going or waiting stay bounded: past
    /// `OWNERS_KEPT` turns, the turn of the idle owner whose builds went longest ago is forgotten,
    /// one for each owner let in; an owner with a build going keeps its turn, however long ago it
    /// went.
    #[test]
    fn the_turns_kept_stay_bounded_with_many_idle_owners() {
        use std::sync::PoisonError;

        use super::OWNERS_KEPT;
        let gate = Gate::new(4096, 1, 2048);
        let busy = gate.enter(1, Some("ws_busy"), None);
        for n in 0..OWNERS_KEPT + 100 {
            drop(gate.enter(1, Some(&format!("ws_{n}")), None));
        }
        let used = gate.used.lock().unwrap_or_else(PoisonError::into_inner);
        let latest = format!("ws_{}", OWNERS_KEPT + 99);
        assert_eq!(
            (
                used.last.len(),
                used.last.contains_key("ws_busy"),
                used.last.contains_key("ws_0"),
                used.last.contains_key("ws_100"),
                used.last.contains_key("ws_101"),
                used.last.contains_key(&latest),
            ),
            (OWNERS_KEPT, true, false, false, true, true),
            "(turns kept, the owner with a build going, the first idle ones, the next, the latest)"
        );
        drop(used);
        drop(busy);
    }

    /// Values whose patterns nest (`a`×8 … `a`×200) give, against a long run of `a`, a match of
    /// each at each byte, and keeping each match before joining them would hold some 94 million for
    /// 1,448 such values against a line of 64 KiB (3 GB). They are joined as they are found: one
    /// stretch is kept. Controls: the same text as the matches joined afterwards would give, and
    /// each stretch labelled by the match that starts first, the longer at one start, also across
    /// two redactors (`Z`, not `X`: `X`'s stretch runs further, but by `Y`).
    #[test]
    fn nested_values_are_joined_as_they_are_found() {
        let nested: Vec<(String, SecretValue)> = (8..=200)
            .map(|n| (format!("A{n}"), SecretValue::new("a".repeat(n))))
            .collect();
        let redactor = Redactor::new(nested.iter().map(|(name, value)| (name.as_str(), value)));
        let text = "a".repeat(4096);
        let mut found = Vec::new();
        let mut left = super::MATCHES;
        assert!(redactor.matches(&text, &mut found, &mut left));
        assert_eq!(found.len(), 1, "stretches kept while matching");
        assert_eq!(redactor.redact(&text), "[redacted:A200]", "control");

        let (x, y, z) = (
            SecretValue::new("abcdefgh"),
            SecretValue::new("fghijklmnop"),
            SecretValue::new("abcdefghij"),
        );
        let one = Redactor::new([("X", &x), ("Y", &y)]);
        let other = Redactor::new([("Z", &z)]);
        let line = "<abcdefghijklmnop>";
        assert_eq!(one.redact_with(&other, line), "<[redacted:Z]>", "control");
        assert_eq!(other.redact_with(&one, line), "<[redacted:Z]>", "control");
        assert_eq!(one.redact(line), "<[redacted:X]>", "control");
    }

    /// A long run of `a` against nested values (`a`×8 … `a`×200) meets a match of each at each
    /// byte, some 12.6 million for 64 KiB; past [`super::MATCHES`] the text is withheld, saying so,
    /// and matching stops there, whichever way it is filtered (alone, with another redactor, cut,
    /// streamed). Otherwise every match would be looked through, on the thread that filters the
    /// line. Controls: a run of 4 KiB, under the bound, is still hidden, and so is a text of a
    /// thousand secrets.
    #[test]
    fn a_text_that_meets_too_many_matches_is_withheld() {
        let nested: Vec<(String, SecretValue)> = (8..=200)
            .map(|n| (format!("A{n}"), SecretValue::new("a".repeat(n))))
            .collect();
        let redactor = Redactor::new(nested.iter().map(|(name, value)| (name.as_str(), value)));
        let none = Redactor::new(std::iter::empty::<(&str, &SecretValue)>());
        let text = "a".repeat(64 << 10);
        let withheld = super::too_many();
        let mut stream = redactor.stream();
        let streamed = stream.push(&text) + &stream.finish();
        assert_eq!(
            [
                redactor.redact(&text),
                none.redact_with(&redactor, &text),
                redactor.filter_cut(&none, &text, 1 << 20),
                redactor.filter_cut(&none, &text, 12),
                streamed,
            ],
            [
                withheld.clone(),
                withheld.clone(),
                withheld.clone(),
                withheld[..12].to_owned(),
                withheld,
            ],
            "(alone, with another, cut past the text, cut at 12 bytes, streamed)"
        );
        assert_eq!(
            redactor.redact(&"a".repeat(4096)),
            "[redacted:A200]",
            "control"
        );
        let many = "aaaaaaaa ".repeat(1000);
        assert_eq!(
            redactor.redact(&many),
            "[redacted:A8] ".repeat(1000),
            "control"
        );
    }

    /// The lines of one page share one count of matches. Lines of 5,000 `a` against nested values
    /// (`a`×8 … `a`×200) meet some 945,000 matches each, under [`super::MATCHES`] alone, so each is
    /// hidden on its own; on one count the second runs it out, and is withheld, alone or cut. With
    /// a count per line, a page of them would be looked through in full. Control: a count each,
    /// every line is hidden.
    #[test]
    fn the_lines_of_one_page_share_one_count_of_matches() {
        let nested: Vec<(String, SecretValue)> = (8..=200)
            .map(|n| (format!("A{n}"), SecretValue::new("a".repeat(n))))
            .collect();
        let redactor = Redactor::new(nested.iter().map(|(name, value)| (name.as_str(), value)));
        let none = Redactor::new(std::iter::empty::<(&str, &SecretValue)>());
        let line = "a".repeat(5000);
        let mut alone = super::MATCHES;
        let mut cut = super::MATCHES;
        let page = (
            redactor.redact_within(&line, &mut alone),
            redactor.redact_within(&line, &mut alone),
            redactor.filter_cut_within(&none, &line, 1 << 20, &mut cut),
            redactor.filter_cut_within(&none, &line, 1 << 20, &mut cut),
        );
        let hidden = Some("[redacted:A200]".to_owned());
        assert_eq!(
            page,
            (hidden.clone(), None, hidden.clone(), None),
            "(alone: first, second; cut: first, second)"
        );
        let each = |_| {
            let mut fresh = super::MATCHES;
            redactor.redact_within(&line, &mut fresh)
        };
        assert_eq!(
            (0..2).map(each).collect::<Vec<_>>(),
            vec![hidden.clone(), hidden],
            "control"
        );
    }

    /// A redactor says the heap bytes it holds, its matcher's and its labels', which caches weigh
    /// it by; more values, more bytes. One that was not built, or of no value, holds none.
    #[test]
    fn a_redactor_says_the_memory_it_holds() {
        let small = SecretValue::new("s3cr3t-value-0001");
        let one = Redactor::new([("ONE", &small)]);
        let values: Vec<(String, SecretValue)> = (0..200)
            .map(|n| {
                let value = format!("value-{n:04}-{}", "x".repeat(64));
                (format!("V{n}"), SecretValue::new(value))
            })
            .collect();
        let many = Redactor::new(values.iter().map(|(name, value)| (name.as_str(), value)));
        let matcher = |r: &Redactor| r.matcher.as_ref().map_or(0, AhoCorasick::memory_usage);
        assert!(
            one.memory() > matcher(&one) && many.memory() > matcher(&many),
            "the matcher and the labels: {} and {}",
            one.memory(),
            many.memory()
        );
        assert!(many.memory() > one.memory(), "more values, more bytes");
        let unbuilt = Redactor::withheld(Unbuilt::Deadline(std::time::Duration::from_secs(1)));
        let empty = Redactor::new(std::iter::empty::<(&str, &SecretValue)>());
        assert_eq!((unbuilt.memory(), empty.memory()), (0, 0));
    }

    /// Two values that overlap in the text inside one redactor are hidden whole, and a third, in
    /// another redactor, overlapping both leaves nothing either: not `before [redacted:FIRST]uvwx
    /// after`. The same streamed, cut anywhere. Controls: each value alone keeps its own label, and
    /// two values side by side (not overlapping) each keep theirs.
    #[test]
    fn overlapping_values_of_one_redactor_leave_nothing() {
        let first = SecretValue::new("abcdefgh-ijklmnop");
        let second = SecretValue::new("ijklmnop-qrstuvwx");
        let own = SecretValue::new("efgh-ijklmnop-qrst");
        let workspace = Redactor::new([("FIRST", &first), ("SECOND", &second)]);
        let resource = Redactor::new([("OWN", &own)]);
        let line = "before abcdefgh-ijklmnop-qrstuvwx after";
        let hidden = "before [redacted:FIRST] after";
        assert_eq!(workspace.redact(line), hidden);
        assert_eq!(resource.redact_with(&workspace, line), hidden);
        assert_eq!(workspace.redact_with(&resource, line), hidden);
        for cut in 0..=line.len() {
            let mut stream = workspace.stream();
            let mut out = stream.push(&line[..cut]);
            out.push_str(&stream.push(&line[cut..]));
            out.push_str(&stream.finish());
            assert_eq!(out, hidden, "cut at {cut}");
        }
        assert_eq!(
            workspace.redact("x ijklmnop-qrstuvwx y"),
            "x [redacted:SECOND] y"
        );
        assert_eq!(
            workspace.redact("abcdefgh-ijklmnopijklmnop-qrstuvwx"),
            "[redacted:FIRST][redacted:SECOND]"
        );
    }

    /// A thousand distinct values, each with its encodings, build into one redactor that hides the
    /// first and the last. No wall-clock bound: a loaded build PC would make one fail for nothing.
    #[test]
    fn a_thousand_values_build_and_hide() {
        let values: Vec<(String, SecretValue)> = (0..1_000)
            .map(|i| {
                (
                    format!("V{i}"),
                    SecretValue::new(format!("value-{i:04}-xyzzy")),
                )
            })
            .collect();
        let r = Redactor::new(values.iter().map(|(n, v)| (n.as_str(), v)));
        assert_eq!(
            r.redact("x value-0999-xyzzy y value-0000-xyzzy z"),
            "x [redacted:V999] y [redacted:V0] z"
        );
    }

    /// A-H09-12: a secret split across chunks at every possible place is still hidden, and the
    /// output is the same as redacting the whole text at once.
    #[test]
    fn streams_split_anywhere_are_redacted() {
        let r = redactor();
        let text = "start npm_s3cr3t-T0KEN/with+chars middle correct horse battery é end";
        let whole = r.redact(text);
        for a in 0..=text.len() {
            if !text.is_char_boundary(a) {
                continue;
            }
            for b in a..=text.len() {
                if !text.is_char_boundary(b) {
                    continue;
                }
                let mut s = r.stream();
                let mut out = s.push(&text[..a]);
                out.push_str(&s.push(&text[a..b]));
                out.push_str(&s.push(&text[b..]));
                out.push_str(&s.finish());
                assert_eq!(out, whole, "split at {a}, {b}");
            }
        }
        // Byte-by-byte too.
        let mut s = r.stream();
        let mut out = String::new();
        for c in text.chars() {
            out.push_str(&s.push(&c.to_string()));
        }
        out.push_str(&s.finish());
        assert_eq!(out, whole);
    }

    /// Three values of [`crate::MAX_VALUE_BYTES`] that repeat a short text are built into a
    /// redactor within 30 s in release (about 80 times the 0.38 s they took on a loaded machine)
    /// and 120 s in a debug build (about 35 times its 3.4 s). Their wrapped base64 chunks repeat
    /// too, so the patterns stay few, and with 100 or fewer the builder would pick a DFA, whose
    /// build follows each state's failure chain for each byte that state has no transition on,
    /// without keeping what it found: a value with a period of `p` bytes has a chain `d / p` states
    /// long at depth `d`, so the build would grow with the square of the value: over 18 minutes in
    /// a debug build. The build runs on a thread of its own, so a slow one fails at the bound.
    /// Control: what it built hides each value.
    #[test]
    fn a_redactor_for_long_repeating_values_is_built_in_time() {
        let bound = std::time::Duration::from_secs(if cfg!(debug_assertions) { 120 } else { 30 });
        let (done, built) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let values: Vec<(String, SecretValue)> = (0..3)
                .map(|n| {
                    let value = format!("k{n:02}-").repeat(crate::MAX_VALUE_BYTES / 4);
                    (format!("LONG_{n}"), SecretValue::new(value))
                })
                .collect();
            let started = std::time::Instant::now();
            let r = Redactor::new(values.iter().map(|(name, value)| (name.as_str(), value)));
            let took = started.elapsed();
            let hidden = values
                .iter()
                .map(|(_, value)| r.redact(&format!("dump: {}", value.expose())))
                .collect::<Vec<_>>();
            let _ = done.send((took, hidden));
        });
        let Ok((took, hidden)) = built.recv_timeout(bound) else {
            panic!("the redactor was not built within {bound:?}");
        };
        assert_eq!(
            hidden,
            [
                "dump: [redacted:LONG_0]",
                "dump: [redacted:LONG_1]",
                "dump: [redacted:LONG_2]"
            ],
            "control (built in {took:?})"
        );
    }
}
