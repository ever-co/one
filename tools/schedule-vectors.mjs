#!/usr/bin/env node
// Schedule vectors for crates/contracts/schedule (spec 082).
//
// Each line is a case: a cron expression, an IANA zone, an instant, and the next three times the
// schedule fires after it. The fires are found by brute force: every UTC minute from six hours
// before the instant is visited, its wall-clock time in the zone read from the platform's
// time-zone database, and the rules of the crate's documentation applied to the minutes as they
// pass. It shares no code with the crate: it is a second, independent reading of the same rules.
//
// What a field names and how the two day fields combine follow the reference grammar H19 decision 4
// (specs/040-jobs/spec.md) names, as that library's source reads: the day of week is 0-6; a day
// field is unrestricted when one of its items is `*` with no step or a step of 1, and `*/n` with n
// over 1 restricts it as a range does; when both day fields are restricted a day matching either
// fires, otherwise a day must match both. A change of the clock follows spec 082's Q-H61-8, not the
// reference library, whose own behaviour there differs.
//
//   node tools/schedule-vectors.mjs > crates/contracts/schedule/tests/vectors.jsonl
//
// The first line names the time-zone database the platform used. One case on its own:
//
//   node tools/schedule-vectors.mjs '30 2 * * *' America/New_York 2026-03-07T12:00:00Z [count]

const MIN = 60_000;
const HOUR = 60 * MIN;
const DAY = 24 * HOUR;

// ---- wall-clock time ------------------------------------------------------------------------

const formats = new Map();

/**
 * The zone's offset from UTC through a span (a UTC day, then a quarter hour of a day the clock
 * changes), when it holds for the whole span (the same at its first and its last minute); `null`
 * when the clock changes inside it. Only speeds the brute force up: a quarter hour with a change
 * is read minute by minute.
 */
const QUARTER = 15 * MIN;
const spans = new Map();

function spanOffset(zone, ms, size) {
  const n = Math.floor(ms / size);
  const k = `${zone}|${size}|${n}`;
  let offset = spans.get(k);
  if (offset === undefined) {
    const first = n * size;
    const last = first + size - MIN;
    const a = exactWall(zone, first) * MIN - first;
    const b = exactWall(zone, last) * MIN - last;
    offset = a === b ? a : null;
    spans.set(k, offset);
  }
  return offset;
}

/** The wall-clock time in `zone` at the instant `ms`, as minutes since 1970-01-01 00:00 on the wall. */
function wall(zone, ms) {
  let offset = spanOffset(zone, ms, DAY);
  if (offset === null) offset = spanOffset(zone, ms, QUARTER);
  return offset === null ? exactWall(zone, ms) : Math.floor((ms + offset) / MIN);
}

/** [`wall`] for one zone, remembering the day it is in: what the brute force calls each minute. */
function walker(zone) {
  let day = Number.NaN;
  let offset = null;
  return (ms) => {
    const d = Math.floor(ms / DAY);
    if (d !== day) {
      day = d;
      offset = spanOffset(zone, ms, DAY);
    }
    return offset === null ? wall(zone, ms) : Math.floor((ms + offset) / MIN);
  };
}

/** [`wall`] read from the platform's time-zone database for this very minute. */
function exactWall(zone, ms) {
  let f = formats.get(zone);
  if (!f) {
    f = new Intl.DateTimeFormat("en-US", {
      timeZone: zone,
      hourCycle: "h23",
      year: "numeric",
      month: "numeric",
      day: "numeric",
      hour: "numeric",
      minute: "numeric",
    });
    formats.set(zone, f);
  }
  const p = {};
  for (const { type, value } of f.formatToParts(ms)) p[type] = Number(value);
  return Date.UTC(p.year, p.month - 1, p.day, p.hour, p.minute) / MIN;
}

// ---- the grammar ----------------------------------------------------------------------------

const MONTHS = ["JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC"];
const DAYS = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];
const FIELDS = [
  { lo: 0, hi: 59, names: [] },
  { lo: 0, hi: 23, names: [] },
  { lo: 1, hi: 31, names: [] },
  { lo: 1, hi: 12, names: MONTHS },
  { lo: 0, hi: 6, names: DAYS },
];
const NICKNAMES = {
  "@yearly": "0 0 1 1 *",
  "@monthly": "0 0 1 * *",
  "@weekly": "0 0 * * 0",
  "@daily": "0 0 * * *",
  "@hourly": "0 * * * *",
};

function number(field, text) {
  const i = field.names.indexOf(text.toUpperCase());
  const n = i >= 0 ? field.lo + i : Number(text);
  if (!Number.isInteger(n) || n < field.lo || n > field.hi) throw new Error(`bad value ${text}`);
  return n;
}

function parse(text) {
  const fields = (NICKNAMES[text] ?? text).trim().split(/\s+/);
  if (fields.length !== 5) throw new Error(`not five fields: ${text}`);
  const sets = [];
  const single = [];
  const stars = [];
  fields.forEach((part, i) => {
    const field = FIELDS[i];
    const set = new Set();
    let one = true;
    let star = false;
    for (const item of part.split(",")) {
      const [range, stepText] = item.split("/");
      const step = stepText === undefined ? 1 : Number(stepText);
      if (!Number.isInteger(step) || step < 1) throw new Error(`bad step ${item}`);
      let a;
      let b;
      if (range === "*") [a, b] = [field.lo, field.hi];
      else if (range.includes("-")) [a, b] = range.split("-").map((v) => number(field, v));
      else a = b = number(field, range);
      if (a !== b || step !== 1) one = false;
      // `*` and `*/1` leave the field unrestricted; `*/n` restricts it as a range does.
      if (range === "*" && step === 1) star = true;
      for (let v = a; v <= b; v += step) set.add(v);
    }
    sets.push(set);
    single.push(one);
    stars.push(star);
  });
  return {
    sets,
    dayStar: stars[2],
    weekdayStar: stars[4],
    fixed: single[0] && single[1],
    days: new Map(),
  };
}

function matches(c, wallMinutes) {
  if (!c.sets[0].has(wallMinutes % 60) || !c.sets[1].has(Math.floor(wallMinutes / 60) % 24)) {
    return false;
  }
  // The day fields, once per wall-clock day.
  const day = Math.floor(wallMinutes / 1440);
  let ok = c.days.get(day);
  if (ok === undefined) {
    const d = new Date(day * DAY);
    const byDay = c.sets[2].has(d.getUTCDate());
    const byWeekday = c.sets[4].has(d.getUTCDay());
    ok =
      c.sets[3].has(d.getUTCMonth() + 1) &&
      (c.dayStar || c.weekdayStar ? byDay && byWeekday : byDay || byWeekday);
    c.days.set(day, ok);
  }
  return ok;
}

// ---- brute force ----------------------------------------------------------------------------

/**
 * The first `count` instants after `after` at which `c` fires in `zone`, visiting every minute.
 * An interval fires at every minute whose wall-clock time it names. A fixed schedule fires at a
 * minute whose wall-clock time it names when the clock shows that time for the first time, and
 * at the first minute after a skip that left out a time it names.
 */
function fires(c, zone, after, count, horizonDays) {
  const out = [];
  const clock = walker(zone);
  let t = Math.floor(after / MIN) * MIN - 6 * HOUR;
  let prev = clock(t - MIN);
  let latest = prev; // the latest wall-clock minute the clock has shown
  const end = after + horizonDays * DAY;
  for (; out.length < count && t <= end; t += MIN) {
    const cur = clock(t);
    let fire;
    if (c.fixed) {
      fire = cur > latest && matches(c, cur);
      for (let w = prev + 1; !fire && w < cur; w += 1) fire = w > latest && matches(c, w);
    } else {
      fire = matches(c, cur);
    }
    if (fire && t > after) out.push(iso(t));
    latest = Math.max(latest, cur);
    prev = cur;
  }
  return out;
}

const iso = (ms) => new Date(ms).toISOString().replace(".000Z", "Z");

/** The instants in [from, to) at which the zone's offset from UTC changes, to the minute. */
function changes(zone, from, to) {
  const offset = (ms) => wall(zone, ms) * MIN - ms;
  const out = [];
  for (let t = from; t < to; t += HOUR) {
    if (offset(t) === offset(t + HOUR)) continue;
    let m = t;
    while (offset(m) === offset(t)) m += MIN;
    out.push(m);
  }
  return out;
}

// ---- the cases ------------------------------------------------------------------------------

// A small deterministic generator, so the file is the same on every run.
let seed = 0x5eed_082c;
function random() {
  seed = (seed + 0x6d2b79f5) | 0;
  let x = Math.imul(seed ^ (seed >>> 15), 1 | seed);
  x = (x + Math.imul(x ^ (x >>> 7), 61 | x)) ^ x;
  return ((x ^ (x >>> 14)) >>> 0) / 4_294_967_296;
}
const pick = (list) => list[Math.floor(random() * list.length)];

const EXPRESSIONS = [
  // fixed
  "30 2 * * *",
  "30 1 * * *",
  "45 1 * * *",
  "15 2 * * *",
  "0 0 * * *",
  "30 23 * * *",
  "0 3 * * *",
  "15,45 2 * * *",
  "0 2,3 * * *",
  "0,30 1,2 * * *",
  "0 9 * * MON-FRI",
  "5 4 * * 0,6",
  "0 12 * * 0",
  "0 0 13 * FRI",
  "0 0 */2 * FRI",
  "15 3 1,15 * */3",
  "0 0 13 * 5,*",
  "30 2 1-7 * *",
  "@daily",
  "@weekly",
  // interval
  "*/15 * * * *",
  "*/30 * * * *",
  "*/45 * * * *",
  "0 * * * *",
  "0 */2 * * *",
  "0 1-23/2 * * *",
  "*/20 0-4 * * *",
  "10-50/20 1,2 * * *",
  "* 2 * * *",
  "0 9-17 * * *",
  "0,30 * * * SUN",
  "0 */6 */5 * SUN",
  "@hourly",
];

const AROUND = [
  -6 * HOUR,
  -3 * HOUR,
  -90 * MIN,
  -61 * MIN,
  -60 * MIN,
  -31 * MIN,
  -30 * MIN,
  -MIN,
  0,
  17_000,
  MIN,
  29 * MIN,
  30 * MIN,
  59 * MIN,
  HOUR,
  2 * HOUR,
];

const CHANGING = [
  ["America/New_York", 2026, 2028],
  ["Europe/Berlin", 2026, 2028],
  ["Europe/London", 2026, 2027],
  ["Australia/Sydney", 2026, 2028],
  ["Pacific/Auckland", 2026, 2027],
  ["America/Santiago", 2026, 2028],
  ["Australia/Lord_Howe", 2026, 2028],
  // Changed its clock until 2019, and no longer.
  ["America/Sao_Paulo", 2018, 2020],
];
const STEADY = ["UTC", "Asia/Kolkata", "America/Sao_Paulo"];

// ---- the full file (spec 040: 2,000 expressions in 12 zones) ----------------------------------

// Twelve zones: seven that change their clock now (both hemispheres, a 30-minute change, one that
// changes at midnight), Sao Paulo in the years it still changed, and four that never change.
const FULL_ZONES = [
  ["UTC"],
  ["America/New_York", 2026, 2028],
  ["America/Los_Angeles", 2026, 2028],
  ["America/Santiago", 2026, 2028],
  ["America/Sao_Paulo", 2018, 2020],
  ["Europe/London", 2026, 2028],
  ["Europe/Berlin", 2026, 2028],
  ["Asia/Kolkata"],
  ["Asia/Tokyo"],
  ["Australia/Sydney", 2026, 2028],
  ["Australia/Lord_Howe", 2026, 2028],
  ["Pacific/Auckland", 2026, 2028],
];

const MONTH_NAMES = [
  "jan",
  "FEB",
  "Mar",
  "apr",
  "MAY",
  "jun",
  "JUL",
  "aug",
  "SEP",
  "oct",
  "NOV",
  "dec",
];
const DAY_NAMES = ["sun", "MON", "Tue", "wed", "THU", "fri", "SAT"];
const int = (lo, hi) => lo + Math.floor(random() * (hi - lo + 1));

/** `lo`-`hi` with lo below hi, inside [min, max], at least `span` wide. */
function range(min, max, span = 1, name = String) {
  const lo = int(min, max - span);
  const hi = int(lo + span, max);
  return `${name(lo)}-${name(hi)}`;
}

/** A list of `n` distinct values of [min, max], in no particular order. */
function list(min, max, n, name = String) {
  const out = new Set();
  while (out.size < n) out.add(int(min, max));
  return [...out].map(name).join(",");
}

/** One field: a weighted pick among the shapes the grammar has. */
function field(shapes) {
  let r = random() * shapes.reduce((sum, [w]) => sum + w, 0);
  for (const [w, make] of shapes) {
    r -= w;
    if (r < 0) return make();
  }
  return shapes[shapes.length - 1][1]();
}

/**
 * A random expression the grammar accepts and that fires at least three times within 400 days in
 * every zone: months mostly `*`, a month list or range of at least four months, a day of month past
 * 28 only when every month is named.
 */
function expression() {
  if (random() < 0.03) return pick(Object.keys(NICKNAMES));
  const minute = field([
    [40, () => String(int(0, 59))],
    [15, () => list(0, 59, int(2, 3))],
    [20, () => `*/${pick([2, 3, 4, 5, 6, 10, 15, 20, 30, 45])}`],
    [10, () => range(0, 59, 5)],
    [10, () => `${range(0, 59, 10)}/${int(2, 15)}`],
    [5, () => "*"],
  ]);
  const hour = field([
    [30, () => String(int(0, 23))],
    [15, () => list(0, 23, int(2, 3))],
    [25, () => "*"],
    [10, () => `*/${pick([2, 3, 4, 6, 8, 12])}`],
    [15, () => range(0, 23, 1)],
    [5, () => `${range(0, 23, 3)}/${int(2, 5)}`],
  ]);
  const month = field([
    [80, () => "*"],
    [8, () => list(1, 12, int(4, 6))],
    [4, () => list(0, 11, 4, (m) => MONTH_NAMES[m])],
    [4, () => range(1, 12, 4)],
    [4, () => `*/${pick([2, 3])}`],
  ]);
  const top = month === "*" ? 31 : 28;
  const dom = field([
    [70, () => "*"],
    [12, () => String(int(1, top))],
    [5, () => list(1, top, int(2, 4))],
    [5, () => range(1, top, 3)],
    [5, () => `*/${pick([2, 3, 5, 7, 10])}`],
    [3, () => `${range(1, top, 6)}/${int(2, 4)}`],
  ]);
  const dow = field([
    [65, () => "*"],
    [10, () => String(int(0, 6))],
    [5, () => DAY_NAMES[int(0, 6)]],
    [8, () => range(0, 6, 1, (d) => DAY_NAMES[d])],
    [5, () => list(0, 6, int(2, 3))],
    [4, () => `*/${pick([2, 3])}`],
    [3, () => "1-5"],
  ]);
  return `${minute} ${hour} ${dom} ${month} ${dow}`;
}

/** The instants at which `zone`'s clock changes in its years, found once. */
const transitions = new Map();
function changesOf(zone, from, to) {
  if (!transitions.has(zone))
    transitions.set(zone, changes(zone, Date.UTC(from, 0, 1), Date.UTC(to, 0, 1)));
  return transitions.get(zone);
}

/** An instant to start from in `zone`: near one of its changes two times in three, else any minute of its years. */
function startIn([zone, from = 2026, to = 2027]) {
  const near = from !== undefined && random() < 2 / 3 ? changesOf(zone, from, to) : [];
  if (near.length > 0) return pick(near) + pick(AROUND);
  return Date.UTC(from, 0, 1) + Math.floor(random() * (to - from) * 365 * 24 * 60) * MIN;
}

/**
 * `node tools/schedule-vectors.mjs --full`: one line per expression, its cases in the twelve zones
 * as `[zone, after, [next, next, next]]`, instants in Unix seconds (the file stays small).
 */
function full(count) {
  seed = 0x5eed_0040;
  console.log(
    JSON.stringify({
      generator: "tools/schedule-vectors.mjs --full",
      tzdata: process.versions.tz,
      instants: "unix seconds",
    }),
  );
  const seen = new Set();
  let written = 0;
  while (written < count) {
    const cron = expression();
    if (seen.has(cron)) continue;
    seen.add(cron);
    const c = parse(cron);
    const cases = [];
    for (const zone of FULL_ZONES) {
      const after = startIn(zone);
      const next = fires(c, zone[0], after, 3, 400);
      if (next.length !== 3) break;
      cases.push([zone[0], Math.floor(after / 1000), next.map((t) => Date.parse(t) / 1000)]);
    }
    if (cases.length !== FULL_ZONES.length) continue;
    console.log(JSON.stringify({ cron, cases }));
    written += 1;
  }
}

if (process.argv[2] === "--full") {
  full(Number(process.argv[3] ?? 2000));
  process.exit(0);
}

const [cronArg, zoneArg, afterArg, countArg] = process.argv.slice(2);
if (cronArg !== undefined) {
  const next = fires(
    parse(cronArg),
    zoneArg ?? "UTC",
    Date.parse(afterArg),
    Number(countArg ?? 3),
    2000,
  );
  console.log(JSON.stringify(next));
  process.exit(0);
}

const cases = [];
for (const [zone, from, to] of CHANGING) {
  for (const change of changes(zone, Date.UTC(from, 0, 1), Date.UTC(to, 0, 1))) {
    for (let i = 0; i < 6; i += 1) cases.push([pick(EXPRESSIONS), zone, change + pick(AROUND)]);
  }
}
while (cases.length < 200) {
  const at = Date.UTC(2026, 0, 1) + Math.floor(random() * 365 * 24 * 60) * MIN;
  cases.push([pick(EXPRESSIONS), pick(STEADY), at]);
}

console.log(
  JSON.stringify({ generator: "tools/schedule-vectors.mjs", tzdata: process.versions.tz }),
);
for (const [cron, zone, after] of cases.slice(0, 200)) {
  const next = fires(parse(cron), zone, after, 3, 100);
  if (next.length !== 3) throw new Error(`fewer than three fires: ${cron} ${zone} ${iso(after)}`);
  console.log(JSON.stringify({ cron, zone, after: iso(after), next }));
}
