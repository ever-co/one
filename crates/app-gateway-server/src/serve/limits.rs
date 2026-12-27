//! Every limit and time of the server form, each with where it comes from. A test may shorten one through
//! [`Limits`]; the program uses the values here.
//!
//! The ones that S2 does not set are marked *chosen*: our own defaults.

use std::time::Duration;

use ever_one_app_gateway_core::RECHECK_S;

/// S2 section 2, step 10: what is open is asked again at least every [`RECHECK_S`] seconds. The shell asks
/// this much earlier, so that the question and its answer fit inside the 60 seconds within which a removed
/// person's connection ends (A-H67-24).
pub const RECHECK_MARGIN: Duration = Duration::from_secs(10);

/// How often something open is asked again (S2 section 2, step 10).
#[allow(clippy::cast_lossless, reason = "`From` is not usable in a constant")]
pub const RECHECK: Duration = Duration::from_secs(RECHECK_S as u64).saturating_sub(RECHECK_MARGIN);

/// Decision 11 and S2 section 2, step 10: after a new copy took over, what the old one still holds ends
/// within 15 minutes.
pub const DRAIN_MOST: Duration = Duration::from_mins(15);

/// S2 section 5, step 7: keys, the policy in the store and the report, every minute.
pub const TIMER_EVERY: Duration = Duration::from_secs(60);

/// S2 section 6: `gateway_unavailable` says `Retry-After: 5`. The start tries its first minute again after
/// as long, while the store is away.
pub const START_AGAIN: Duration = Duration::from_secs(5);

/// *Chosen* (TM-21, "limits on heads"): the most bytes of a request head. Beyond it the answer is 431.
pub const HEAD_MOST_BYTES: usize = 64 * 1024;

/// *Chosen* (TM-21): the most fields of a request head. Beyond it the answer is 431.
pub const HEAD_MOST_FIELDS: usize = 128;

/// *Chosen* (TM-21, "time limits"): a request head has to arrive within this, or the connection closes.
pub const HEAD_TIME_MOST: Duration = Duration::from_secs(20);

/// *Chosen* (TM-21, "giant headers"): the most bytes of the head of an app's answer. A larger one is
/// `app_unreachable`: nothing that could be read came back.
pub const ANSWER_HEAD_MOST_BYTES: usize = 64 * 1024;

/// *Chosen* (TM-21): the most fields of the head of an app's answer.
pub const ANSWER_HEAD_MOST_FIELDS: usize = 128;

/// *Chosen* (decision 57, `app_unreachable`): a connection to the app has to open within this.
pub const CONNECT_MOST: Duration = Duration::from_secs(5);

/// *Chosen* (decision 57, `app_too_slow`): the head of the app's answer has to arrive within this. It is the
/// limit of the edge in front, so the gateway is never the first to give up.
pub const ANSWER_TIME_MOST: Duration = Duration::from_secs(100);

/// *Chosen* (A-H67-31 wants 2,000 open sockets and streams and 500 requests a second): the most
/// connections at once on the front listener. Beyond it a new one waits in the system's queue.
pub const CONNECTIONS_MOST: usize = 20_000;

/// *Chosen* (A-H67-31, 500 requests a second): how long a connection to an app is kept for the next
/// request. Below the five seconds after which common app servers close an idle one, so the gateway seldom
/// sends on a connection that the app is closing.
pub const APP_IDLE_MOST: Duration = Duration::from_secs(4);

/// *Chosen* (A-H67-31): the most connections kept per app; more at once are opened and closed after use.
pub const APP_IDLE_CONNECTIONS_MOST: usize = 256;

/// *Chosen* (TM-21, a slow sender holds the app): the most time without a byte of a request body while
/// the app waits for one. The request then ends and its connection to the app is not kept. An answer that
/// streams has no such limit: an event stream may stay quiet for long (decision 16 asks about it).
pub const BODY_IDLE_MOST: Duration = Duration::from_secs(60);

/// How often a file store is copied where the program is told to keep copies (spec 088 decision 19:
/// daily, with the engine's own online copy). Chosen: once a day, counted from the newest copy, so that a
/// restart does not copy again.
pub const COPY_EVERY: Duration = Duration::from_hours(24);

/// How many copies stay; an older one goes when a new one is made. Chosen: a week of days.
pub const COPIES_KEPT: usize = 7;

/// How long one copy may take before it is given up (and tried again the next minute). Chosen: far above
/// what a store of this size takes, so only a disk that does not answer reaches it.
pub const COPY_MOST: Duration = Duration::from_mins(10);

/// The limits one program runs with.
#[derive(Debug, Clone)]
pub struct Limits {
    /// [`RECHECK`].
    pub recheck: Duration,
    /// [`DRAIN_MOST`].
    pub drain: Duration,
    /// [`TIMER_EVERY`].
    pub timer: Duration,
    /// [`START_AGAIN`].
    pub start_again: Duration,
    /// [`HEAD_MOST_BYTES`].
    pub head_bytes: usize,
    /// [`HEAD_MOST_FIELDS`].
    pub head_fields: usize,
    /// [`HEAD_TIME_MOST`].
    pub head_time: Duration,
    /// [`ANSWER_HEAD_MOST_BYTES`].
    pub answer_head_bytes: usize,
    /// [`ANSWER_HEAD_MOST_FIELDS`].
    pub answer_head_fields: usize,
    /// [`CONNECT_MOST`].
    pub connect: Duration,
    /// [`ANSWER_TIME_MOST`].
    pub answer_time: Duration,
    /// [`CONNECTIONS_MOST`].
    pub connections: usize,
    /// [`APP_IDLE_MOST`].
    pub app_idle: Duration,
    /// [`APP_IDLE_CONNECTIONS_MOST`].
    pub app_idle_connections: usize,
    /// [`BODY_IDLE_MOST`].
    pub body_idle: Duration,
    /// [`COPY_EVERY`].
    pub copy_every: Duration,
    /// [`COPIES_KEPT`].
    pub copies_kept: usize,
    /// [`COPY_MOST`].
    pub copy_time: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            recheck: RECHECK,
            drain: DRAIN_MOST,
            timer: TIMER_EVERY,
            start_again: START_AGAIN,
            head_bytes: HEAD_MOST_BYTES,
            head_fields: HEAD_MOST_FIELDS,
            head_time: HEAD_TIME_MOST,
            answer_head_bytes: ANSWER_HEAD_MOST_BYTES,
            answer_head_fields: ANSWER_HEAD_MOST_FIELDS,
            connect: CONNECT_MOST,
            answer_time: ANSWER_TIME_MOST,
            connections: CONNECTIONS_MOST,
            app_idle: APP_IDLE_MOST,
            app_idle_connections: APP_IDLE_CONNECTIONS_MOST,
            body_idle: BODY_IDLE_MOST,
            copy_every: COPY_EVERY,
            copies_kept: COPIES_KEPT,
            copy_time: COPY_MOST,
        }
    }
}
