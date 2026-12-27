//! `collaboration` — who else is here, and where their cursor is (spec 001 D7; spec 005;
//! rule R61).
//!
//! `GET /rt/presence?room=<page>` upgrades to a WebSocket for a page of the caller's active team
//! (`/projects/acme`, `/deployments`, …). The server keeps each member's **latest** cursor only
//! and sends the room's snapshot at most 20 times a second, so a burst of moves costs one frame.
//! Presence lives in memory and is never written anywhere; it ends when the socket closes.
//! Console sessions keep their own lossless presence on the relay.
//!
//! Frames from the browser: `{"cursor": {"x": 0.42, "y": 0.13}}` (document-relative, 0–1) or
//! `{"cursor": null}`. Frames to it: `{"you": 7, "members": [{"id", "account", "name",
//! "avatar_url", "color", "cursor"}], "more": 0}` — `you` is this socket's member id.
//!
//! Limits, so one person or team cannot exhaust the server: [`MAX_SOCKETS_PER_ACCOUNT`],
//! [`MAX_ROOMS_PER_WORKSPACE`] and [`MAX_SOCKETS_PER_ROOM`] (over them the handshake answers 429);
//! a socket that keeps sending well beyond [`CURSOR_PER_SECOND`] cursor frames is closed (below
//! that, every frame updates the latest position and the ticker coalesces them). Each room has its own lock and serialises its snapshot once per tick. Every
//! [`RECHECK`] the socket re-checks the session and team membership (a removed member or a
//! signed-out session leaves); a socket silent for [`IDLE`] (no pong to our pings) is closed.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use ever_one_core::{AccountId, Principal, WorkspaceId};
use ever_one_db::PgPool;
use ever_one_http_api::{HttpSurface, PublicUrl, SignedIn};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginId, PluginManifest, PluginResult, Registrar,
    Registration,
};
use ever_one_tenancy::TenancyAuthorizer;
use futures_util::{SinkExt as _, StreamExt as _};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::broadcast;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("collaboration"),
    name: "Presence",
    version: "0.1.0",
    description: "Who else is on a page, with live cursors (in memory, never stored).",
    capabilities: &[Capability::PluginRoute, Capability::DbReadCore],
    permissions: &[],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

/// Snapshots per second at most, per room.
const TICK: Duration = Duration::from_millis(50);
/// Members per room shown (the rest are counted).
const MAX_MEMBERS: usize = 50;
/// Presence sockets one account may hold at once (tabs, windows, devices).
pub const MAX_SOCKETS_PER_ACCOUNT: usize = 16;
/// Rooms (pages with someone on them) per team at once.
pub const MAX_ROOMS_PER_WORKSPACE: usize = 256;
/// Sockets in one room.
pub const MAX_SOCKETS_PER_ROOM: usize = 200;
/// Cursor frames per second a socket may send (a short burst of the same size is allowed).
pub const CURSOR_PER_SECOND: f64 = 30.0;
/// Dropped frames in one [`FLOOD_WINDOW`] that close the socket.
const FLOOD_LIMIT: u32 = 1_000;
const FLOOD_WINDOW: Duration = Duration::from_secs(10);
/// How often the server pings.
const PING_EVERY: Duration = Duration::from_secs(30);
/// Silence (no frame, no pong) that closes a socket.
pub const IDLE: Duration = Duration::from_secs(90);
/// How often a socket re-checks its session and membership.
pub const RECHECK: Duration = Duration::from_secs(60);

/// One person's presence in a room.
#[derive(Debug, Clone)]
struct Member {
    account: AccountId,
    name: String,
    avatar_url: Option<String>,
    color: &'static str,
    cursor: Option<(f64, f64)>,
}

/// A serialised snapshot: the members array (shared by every recipient) and the overflow count.
struct Frame {
    members: String,
    more: usize,
}

#[derive(Default)]
struct RoomState {
    members: HashMap<u64, Member>,
    dirty: bool,
    closed: bool,
}

struct Room {
    state: Mutex<RoomState>,
    tx: broadcast::Sender<Arc<Frame>>,
}

impl Room {
    fn lock(&self) -> std::sync::MutexGuard<'_, RoomState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Every room, and the counts the limits are checked against. Held only for map updates.
#[derive(Default)]
struct Registry {
    rooms: HashMap<String, Arc<Room>>,
    sockets: HashMap<AccountId, usize>,
    rooms_of: HashMap<WorkspaceId, usize>,
}

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    public_url: String,
    registry: Arc<Mutex<Registry>>,
    next: Arc<std::sync::atomic::AtomicU64>,
}

impl Deps {
    fn registry(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.registry.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A stable colour per account, from a 17-colour palette.
#[must_use]
pub fn color_of(account: &str) -> &'static str {
    const PALETTE: [&str; 17] = [
        "#ef4444", "#f97316", "#f59e0b", "#eab308", "#84cc16", "#22c55e", "#10b981", "#14b8a6",
        "#06b6d4", "#0ea5e9", "#3b82f6", "#6366f1", "#8b5cf6", "#a855f7", "#d946ef", "#ec4899",
        "#f43f5e",
    ];
    let h = account
        .bytes()
        .fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(u32::from(b)));
    PALETTE[usize::try_from(h).unwrap_or(0) % PALETTE.len()]
}

/// A room key from a page path: `[a-z0-9/_-]`, at most 128 bytes, no `..`.
#[must_use]
pub fn valid_room(page: &str) -> bool {
    !page.is_empty()
        && page.len() <= 128
        && page.starts_with('/')
        && !page.contains("..")
        && page.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'/' | b'_' | b'-' | b':')
        })
}

/// A cursor frame from the browser, clamped to the document: `None` for a malformed frame,
/// `Some(None)` when the cursor left the page.
#[allow(
    clippy::option_option,
    reason = "malformed, gone and a position are three answers"
)]
fn parse_cursor(text: &str) -> Option<Option<(f64, f64)>> {
    if text.len() > 256 {
        return None;
    }
    let v: Value = serde_json::from_str(text).ok()?;
    let cursor = v.get("cursor")?;
    if cursor.is_null() {
        return Some(None);
    }
    let x = cursor.get("x")?.as_f64()?;
    let y = cursor.get("y")?.as_f64()?;
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    Some(Some((x.clamp(0.0, 1.0), y.clamp(0.0, 1.0))))
}

/// The room's snapshot, serialised once for every recipient.
fn frame(members: &HashMap<u64, Member>) -> Frame {
    let mut list: Vec<(&u64, &Member)> = members.iter().collect();
    list.sort_by_key(|(id, _)| **id);
    let shown: Vec<Value> = list
        .iter()
        .take(MAX_MEMBERS)
        .map(|(id, m)| {
            json!({
                "id": id,
                "account": m.account.to_string(),
                "name": m.name,
                "avatar_url": m.avatar_url,
                "color": m.color,
                "cursor": m.cursor.map(|(x, y)| json!({ "x": x, "y": y })),
            })
        })
        .collect();
    Frame {
        members: Value::Array(shown).to_string(),
        more: list.len().saturating_sub(MAX_MEMBERS),
    }
}

/// One recipient's message: the shared array wrapped with its own id (no re-serialisation).
fn message_for(frame: &Frame, you: u64) -> String {
    let mut out = String::with_capacity(frame.members.len() + 40);
    let _ = write!(
        out,
        "{{\"you\":{you},\"members\":{},\"more\":{}}}",
        frame.members, frame.more
    );
    out
}

/// A cursor-frame token bucket.
struct Throttle {
    tokens: f64,
    at: Instant,
    dropped: u32,
    window: Instant,
}

impl Throttle {
    fn new(now: Instant) -> Self {
        Self {
            tokens: CURSOR_PER_SECOND,
            at: now,
            dropped: 0,
            window: now,
        }
    }

    /// Whether a frame arriving `now` is applied; `Err` when the socket floods.
    fn admit(&mut self, now: Instant) -> Result<bool, ()> {
        let elapsed = now.saturating_duration_since(self.at).as_secs_f64();
        self.tokens = (self.tokens + elapsed * CURSOR_PER_SECOND).min(CURSOR_PER_SECOND);
        self.at = now;
        if now.saturating_duration_since(self.window) >= FLOOD_WINDOW {
            self.window = now;
            self.dropped = 0;
        }
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            return Ok(true);
        }
        self.dropped += 1;
        if self.dropped > FLOOD_LIMIT {
            Err(())
        } else {
            Ok(false)
        }
    }
}

/// A place in a room. Dropping it (socket closed, or the upgrade never happened) leaves the room
/// and gives back the account's and team's counts.
struct Seat {
    deps: Deps,
    key: String,
    workspace: WorkspaceId,
    account: AccountId,
    id: u64,
    room: Arc<Room>,
}

impl Drop for Seat {
    fn drop(&mut self) {
        let mut registry = self.deps.registry();
        if let Some(n) = registry.sockets.get_mut(&self.account) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                registry.sockets.remove(&self.account);
            }
        }
        let empty = {
            let mut state = self.room.lock();
            state.members.remove(&self.id);
            state.dirty = true;
            if state.members.is_empty() {
                state.closed = true;
            }
            state.closed
        };
        if empty
            && registry
                .rooms
                .get(&self.key)
                .is_some_and(|r| Arc::ptr_eq(r, &self.room))
        {
            registry.rooms.remove(&self.key);
            if let Some(n) = registry.rooms_of.get_mut(&self.workspace) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    registry.rooms_of.remove(&self.workspace);
                }
            }
        }
    }
}

/// Takes a seat in `key`, within the limits; starts the room's ticker if it is new.
fn sit(
    deps: &Deps,
    key: &str,
    workspace: WorkspaceId,
    member: Member,
) -> Result<(Seat, broadcast::Receiver<Arc<Frame>>), &'static str> {
    let account = member.account;
    let mut registry = deps.registry();
    if registry.sockets.get(&account).copied().unwrap_or(0) >= MAX_SOCKETS_PER_ACCOUNT {
        return Err("too many open presence connections");
    }
    let (room, fresh) = if let Some(room) = registry.rooms.get(key).cloned() {
        (room, false)
    } else {
        if registry.rooms_of.get(&workspace).copied().unwrap_or(0) >= MAX_ROOMS_PER_WORKSPACE {
            return Err("too many pages with presence in this team");
        }
        let room = Arc::new(Room {
            state: Mutex::new(RoomState::default()),
            tx: broadcast::channel(8).0,
        });
        registry.rooms.insert(key.to_owned(), Arc::clone(&room));
        *registry.rooms_of.entry(workspace).or_default() += 1;
        (room, true)
    };
    let id = deps.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    {
        let mut state = room.lock();
        if state.members.len() >= MAX_SOCKETS_PER_ROOM {
            return Err("this page has too many people on it");
        }
        state.members.insert(id, member);
        state.dirty = true;
    }
    *registry.sockets.entry(account).or_default() += 1;
    drop(registry);
    let rx = room.tx.subscribe();
    if fresh {
        tokio::spawn(ticker(Arc::clone(&room)));
    }
    Ok((
        Seat {
            deps: deps.clone(),
            key: key.to_owned(),
            workspace,
            account,
            id,
            room,
        },
        rx,
    ))
}

/// Sends a room's snapshot when something changed, at most every [`TICK`]; ends with the room.
async fn ticker(room: Arc<Room>) {
    let mut interval = tokio::time::interval(TICK);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let snapshot = {
            let mut state = room.lock();
            if state.closed {
                return;
            }
            if !state.dirty {
                continue;
            }
            state.dirty = false;
            frame(&state.members)
        };
        let _ = room.tx.send(Arc::new(snapshot));
    }
}

#[derive(Debug, Deserialize)]
struct Params {
    room: String,
}

async fn join(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Query(params): Query<Params>,
    headers: axum::http::HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !valid_room(&params.room) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    // Cross-site WebSocket hijacking: a browser socket must come from our own origin.
    if let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok())
        && !same_origin(origin, &deps.public_url)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(workspace) = ever_one_tenancy::active_workspace(&deps.pool, &signed_in.principal).await
    else {
        return StatusCode::FORBIDDEN.into_response();
    };
    // Any member of the team may be present (viewers too, R25), under the team's SSO rule.
    match deps
        .tenancy
        .effective_permissions(&signed_in.principal, workspace)
        .await
    {
        Ok(Some(_)) => {}
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::FORBIDDEN.into_response(),
    }
    let (name, avatar_url) = identity(&deps, signed_in.account).await;
    let me = Member {
        account: signed_in.account,
        color: color_of(&signed_in.account.to_string()),
        name,
        avatar_url,
        cursor: None,
    };
    let key = format!("{workspace}:{}", params.room);
    let (seat, updates) = match sit(&deps, &key, workspace, me) {
        Ok(taken) => taken,
        Err(why) => return (StatusCode::TOO_MANY_REQUESTS, why).into_response(),
    };
    let principal = signed_in.principal;
    ws.max_message_size(1024)
        .on_upgrade(move |socket| run(seat, updates, principal, socket))
}

fn same_origin(origin: &str, public_url: &str) -> bool {
    let norm = |u: &str| {
        let u = u.trim_end_matches('/');
        match u.find("://") {
            Some(i) => {
                let rest = &u[i + 3..];
                let host = rest.split('/').next().unwrap_or(rest);
                format!("{}://{}", &u[..i], host).to_ascii_lowercase()
            }
            None => u.to_ascii_lowercase(),
        }
    };
    norm(origin) == norm(public_url)
}

async fn identity(deps: &Deps, account: AccountId) -> (String, Option<String>) {
    let Ok(mut conn) = deps.pool.acquire().await else {
        return ("someone".into(), None);
    };
    match ever_one_auth::accounts::get(&mut conn, account).await {
        Ok(Some(a)) => (
            if a.name.is_empty() { a.email } else { a.name },
            a.avatar_url,
        ),
        _ => ("someone".into(), None),
    }
}

/// Whether the socket's principal may still be here: a live session (browser sockets) and
/// membership of the team under its SSO rule.
async fn still_allowed(deps: &Deps, principal: &Principal, workspace: WorkspaceId) -> bool {
    if let Some(session) = principal.session() {
        let live = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM one_sessions
                             WHERE id = $1 AND revoked_at IS NULL AND expires_at > now())",
        )
        .bind(session.to_string())
        .fetch_one(&deps.pool)
        .await;
        // A database blip is not a reason to drop everyone; the next check decides.
        if matches!(live, Ok(false)) {
            return false;
        }
    }
    !matches!(
        deps.tenancy
            .effective_permissions(principal, workspace)
            .await,
        Ok(None) | Err(ever_one_core::OneError::Forbidden(_))
    )
}

async fn run(
    seat: Seat,
    mut updates: broadcast::Receiver<Arc<Frame>>,
    principal: Principal,
    socket: WebSocket,
) {
    let id = seat.id;
    let (mut tx, mut rx) = socket.split();
    let mut throttle = Throttle::new(Instant::now());
    let mut last_seen = Instant::now();
    let mut ping = tokio::time::interval(PING_EVERY);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut recheck = tokio::time::interval_at(tokio::time::Instant::now() + RECHECK, RECHECK);
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            update = updates.recv() => match update {
                Ok(frame) => {
                    if tx.send(Message::Text(message_for(&frame, id).into())).await.is_err() {
                        break;
                    }
                }
                // Behind: the next snapshot carries everything (latest wins).
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            },
            frame = rx.next() => {
                let now = Instant::now();
                match frame {
                    Some(Ok(Message::Text(text))) => {
                        last_seen = now;
                        // Over the rate the frame still lands (the ticker coalesces, and the
                        // resting position must not be lost); only a sustained flood closes.
                        if throttle.admit(now).is_err() {
                            break;
                        }
                        if let Some(cursor) = parse_cursor(&text) {
                            let mut state = seat.room.lock();
                            if let Some(m) = state.members.get_mut(&id)
                                && m.cursor != cursor
                            {
                                m.cursor = cursor;
                                state.dirty = true;
                            }
                        }
                    }
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                    Some(Ok(_)) => last_seen = now,
                }
            },
            _ = ping.tick() => {
                if last_seen.elapsed() > IDLE
                    || tx.send(Message::Ping(Vec::new().into())).await.is_err()
                {
                    break;
                }
            },
            _ = recheck.tick() => {
                if !still_allowed(&seat.deps, &principal, seat.workspace).await {
                    let _ = tx.send(Message::Close(None)).await;
                    break;
                }
            },
        }
    }
    drop(seat);
}

/// The plugin.
#[derive(Default)]
pub struct CollaborationPlugin {
    deps: OnceLock<Deps>,
}

impl CollaborationPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for CollaborationPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// Names and avatars of the people present (spec 010).
    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[ever_one_plugin_api::CoreAccess::Directory]
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let _ = self.deps.set(Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            public_url: r.get::<PublicUrl>().map(|u| u.0).unwrap_or_default(),
            registry: Arc::default(),
            next: Arc::default(),
        });
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

impl HttpSurface for CollaborationPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        Router::new()
    }

    fn root_router(&self) -> Option<Router> {
        let deps = self.deps.get().cloned()?;
        Some(
            Router::new()
                .route("/rt/presence", get(join))
                .with_state(deps),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    #[test]
    fn rooms_cursors_and_colours() {
        assert!(super::valid_room("/projects/acme"));
        assert!(!super::valid_room("projects"));
        assert!(!super::valid_room("/../x"));
        assert!(!super::valid_room("/Projects"));
        assert_eq!(
            super::parse_cursor(r#"{"cursor":{"x":2,"y":-1}}"#),
            Some(Some((1.0, 0.0)))
        );
        assert_eq!(super::parse_cursor(r#"{"cursor":null}"#), Some(None));
        assert_eq!(super::parse_cursor("nope"), None);
        assert_eq!(super::color_of("a"), super::color_of("a"));
    }

    #[test]
    fn cursor_frames_are_throttled_and_a_flood_closes() {
        let start = Instant::now();
        let mut t = super::Throttle::new(start);
        let admitted = (0..100).filter(|_| t.admit(start) == Ok(true)).count();
        assert_eq!(admitted, 30, "a burst of the per-second rate");
        let later = start + Duration::from_secs(1);
        assert_eq!(t.admit(later), Ok(true), "refilled after a second");
        let mut flooded = false;
        for _ in 0..2_000 {
            if t.admit(later).is_err() {
                flooded = true;
                break;
            }
        }
        assert!(flooded);
    }

    #[test]
    fn one_serialisation_serves_every_recipient() {
        let frame = super::Frame {
            members: "[{\"id\":1}]".into(),
            more: 0,
        };
        let v: serde_json::Value = serde_json::from_str(&super::message_for(&frame, 1)).unwrap();
        assert_eq!(v["you"], 1);
        assert_eq!(v["members"][0]["id"], 1);
    }
}
