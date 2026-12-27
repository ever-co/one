//! `ever-one loadtest` (spec 007): seeds a corpus through the platform's own paths, drives the
//! hot API routes and the real-time hub, and checks the p99 budgets (NFR-004).
//!
//! It boots the platform in-process (API and SSE fan-out on a loopback port; no worker, so no
//! scheduled jobs, mail or metering run) and measures the same code `serve` runs. It never writes
//! into the database it is pointed at: it creates a scratch database on the same server
//! (`one_loadtest_<id>`, which needs `CREATEDB`), runs there, and drops it. It also refuses unless
//! `ONE_PUBLIC_URL` is a loopback address. `--scale 1` is the reference corpus (1,000 teams, 10
//! projects each); CI runs `--scale 0.05` with the same budgets.
//!
//! Scenarios (each prints one JSON line; the exit code is 1 if any budget is missed):
//! - `reads`: `/v1/auth/me`, `/v1/projects`, `/v1/search`, `/v1/billing` and (with the resources
//!   plugin, spec 022 A-H01-16) a label-filtered `/v1/resources` list at 200 × scale req/s,
//!   p99 ≤ 50 ms;
//! - `writes`: project creation at 20 × scale req/s, p99 ≤ 150 ms;
//! - `fanout`: 5,000 × scale SSE subscribers; from a write's commit to each subscriber seeing
//!   it, p99 ≤ 250 ms;
//! - `presence`: 1,000 × scale sockets in 100 × scale rooms; from a cursor move to the room
//!   seeing it, p99 ≤ 100 ms.
//!
//! `--db-roles split|isolated` (spec 010) runs the same in a scratch database provisioned with
//! per-plugin database roles under a scratch prefix (bootstrap, then migrate as the migrator),
//! and adds a `connections` line: the peak connections each domain's pool held.

use std::collections::HashMap;
use std::io::Write as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use futures_util::{SinkExt as _, StreamExt as _};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::config::Config;

/// `collaboration`'s per-account socket cap (a plugin this tool must not depend on: the binary
/// also builds without it).
const PRESENCE_SOCKETS_PER_ACCOUNT: usize = 16;

/// What to run.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Options {
    /// Corpus and rate multiplier (1 = the reference load).
    pub(crate) scale: f64,
    /// Seconds each rate-driven scenario runs.
    pub(crate) seconds: u64,
    /// Per-plugin database roles to run with (spec 010); `None` or `off` is the default mode.
    pub(crate) db_roles: Option<ever_one_db::roles::RoleMode>,
}

/// One scenario's result.
#[derive(Debug, Serialize)]
pub(crate) struct Outcome {
    scenario: &'static str,
    samples: usize,
    errors: usize,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    budget_p99_ms: f64,
    pass: bool,
}

/// Percentile of sorted samples (nearest rank).
fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "a rank within a sample count"
    )]
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

fn outcome(scenario: &'static str, mut ms: Vec<f64>, errors: usize, budget: f64) -> Outcome {
    ms.sort_by(f64::total_cmp);
    let p99 = percentile(&ms, 99.0);
    Outcome {
        scenario,
        samples: ms.len(),
        errors,
        p50_ms: percentile(&ms, 50.0),
        p95_ms: percentile(&ms, 95.0),
        p99_ms: p99,
        budget_p99_ms: budget,
        // An error is a miss: a fast failure must not pass a latency budget.
        pass: !ms.is_empty() && errors == 0 && p99 <= budget,
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "scaled counts are small and positive"
)]
fn scaled(n: f64, scale: f64, min: usize) -> usize {
    ((n * scale).round() as usize).max(min)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// The fakes' own rule (`PublicUrl::is_loopback`), so loadtest runs only where the fakes it
/// switches on start: its own check took a user name in front of the host.
fn loopback(public_url: &str) -> bool {
    ever_one_http_api::PublicUrl(public_url.to_owned()).is_loopback()
}

/// A seeded person: the owner of one team.
#[derive(Clone)]
struct Person {
    cookie: String,
    workspace: String,
    /// The team's app project, with three labelled resources (spec 022), when the build has the
    /// resources plugin.
    app: Option<String>,
}

/// Fake providers, so the corpus needs no Git host, DNS or payment account.
fn with_fakes(plugins: &Value) -> Value {
    let mut merged = plugins.clone();
    if !merged.is_object() {
        merged = json!({});
    }
    for (id, cfg) in [
        ("vcs-fake", json!({ "enabled": true })),
        ("deploy-fake", json!({ "enabled": true })),
        ("dns-fake", json!({ "enabled": true })),
        ("payments-fake", json!({ "enabled": true })),
        ("model-fake", json!({ "enabled": true })),
    ] {
        if let Some(obj) = merged.as_object_mut() {
            obj.entry(id).or_insert(cfg);
        }
    }
    merged
}

/// Runs every scenario and prints the outcomes; `Ok(0)` when every budget held.
pub(crate) async fn run(mut config: Config, opts: Options) -> anyhow::Result<i32> {
    if !loopback(&config.public_url) {
        bail!(
            "loadtest writes a corpus: run it against a scratch database with a loopback \
             ONE_PUBLIC_URL (now {})",
            config.public_url
        );
    }
    if !(opts.scale > 0.0 && opts.scale <= 10.0) {
        bail!("--scale is in (0, 10]");
    }
    config.plugins = with_fakes(&config.plugins);
    if let Some(mode) = opts
        .db_roles
        .filter(|m| *m != ever_one_db::roles::RoleMode::Off)
    {
        // Roles belong to the whole cluster: a scratch prefix, dropped with the database.
        let scratch =
            crate::db_roles::RoleScratch::create(&config.database_url, "loadtest").await?;
        let config = scratch.config(&config, mode, config.db_roles.domains.clone());
        let outcome = match scratch.provision(&config).await {
            Ok(()) => measure(config, opts).await,
            Err(e) => Err(e),
        };
        scratch.drop_all().await;
        return outcome;
    }
    let scratch = Scratch::create(&config.database_url).await?;
    config.database_url.clone_from(&scratch.url);
    let outcome = measure(config, opts).await;
    scratch.drop_it().await;
    outcome
}

/// A database of its own on the same server, dropped when the run ends.
struct Scratch {
    admin: String,
    name: String,
    url: String,
}

impl Scratch {
    async fn create(admin: &str) -> anyhow::Result<Self> {
        let name = format!(
            "one_loadtest_{}",
            ulid::Ulid::new().to_string().to_lowercase()
        );
        let mut url = url::Url::parse(admin).context("DATABASE_URL is not a URL")?;
        url.set_path(&format!("/{name}"));
        let pool = ever_one_db::connect(admin, 1).await?;
        // A generated identifier (letters, digits, `_`): nothing to escape, so DDL may name it.
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&pool)
            .await
            .context("create a scratch database (the role needs CREATEDB)")?;
        pool.close().await;
        Ok(Self {
            admin: admin.to_owned(),
            name,
            url: url.to_string(),
        })
    }

    async fn drop_it(self) {
        if let Ok(pool) = ever_one_db::connect(&self.admin, 1).await {
            let dropped = sqlx::query(sqlx::AssertSqlSafe(format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                self.name
            )))
            .execute(&pool)
            .await;
            if let Err(e) = dropped {
                tracing::warn!(database = %self.name, error = %e, "loadtest: drop it by hand");
            }
        }
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "the scenarios in order, with the connection sampler beside them"
)]
async fn measure(config: Config, opts: Options) -> anyhow::Result<i32> {
    let assembled = crate::app::assemble(&config).await?;
    let cancel = CancellationToken::new();
    let fanout = tokio::spawn(crate::fanout::run(
        assembled.state.pool.clone(),
        assembled.state.hub.clone(),
        assembled.projection.clone(),
        cancel.clone(),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .context("bind a loopback port")?;
    let addr = listener.local_addr()?;
    let stop = cancel.clone();
    let server = tokio::spawn(
        axum::serve(listener, assembled.router.clone())
            .with_graceful_shutdown(async move { stop.cancelled().await })
            .into_future(),
    );
    let base = format!("http://{addr}");
    // With roles: the most connections each domain's pool held while the scenarios ran.
    let peaks = Arc::new(Mutex::new(std::collections::BTreeMap::<String, u32>::new()));
    let sampler = opts.db_roles.map(|_| {
        let mut pools = vec![("core".to_owned(), assembled.state.pool.clone())];
        pools.extend(
            assembled
                .state
                .domains
                .iter()
                .filter(|d| d.taken)
                .map(|d| (d.name.clone(), d.pool.clone())),
        );
        let (peaks, stop) = (peaks.clone(), cancel.clone());
        tokio::spawn(async move {
            while !stop.is_cancelled() {
                if let Ok(mut peaks) = peaks.lock() {
                    for (name, pool) in &pools {
                        let peak = peaks.entry(name.clone()).or_default();
                        *peak = (*peak).max(pool.size());
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
    });
    let http = reqwest::Client::builder()
        .pool_max_idle_per_host(1024)
        .timeout(Duration::from_secs(30))
        .build()?;

    let teams = scaled(1000.0, opts.scale, 4);
    let started = Instant::now();
    let people = seed(&assembled.state.pool, &http, &base, teams, opts.scale).await?;
    tracing::info!(
        teams,
        seconds = started.elapsed().as_secs(),
        "loadtest: corpus seeded"
    );

    let window = Duration::from_secs(opts.seconds.max(1));
    // Warm-up, unmeasured: connection pools, prepared statements and caches fill first.
    let _ = reads(&http, &base, &people, 50.0, Duration::from_secs(2)).await;
    let mut outcomes = vec![
        reads(&http, &base, &people, 200.0 * opts.scale, window).await,
        writes(&http, &base, &people, 20.0 * opts.scale, window).await,
        sse_fanout(&http, &base, &people, scaled(5000.0, opts.scale, 8)).await?,
    ];
    outcomes.push(
        presence(
            &base,
            &people,
            scaled(100.0, opts.scale, 2),
            scaled(1000.0, opts.scale, 8),
        )
        .await?,
    );
    cancel.cancel();
    if let Some(sampler) = sampler {
        let _ = sampler.await;
    }
    let mut stdout = std::io::stdout().lock();
    for o in &outcomes {
        writeln!(stdout, "{}", serde_json::to_string(o)?)?;
    }
    if let Some(mode) = opts.db_roles {
        let peaks = peaks.lock().map(|p| p.clone()).unwrap_or_default();
        writeln!(
            stdout,
            "{}",
            json!({
                "scenario": "connections",
                "db_roles": mode.as_str(),
                "domains": peaks.len(),
                "peak_total": peaks.values().map(|v| u64::from(*v)).sum::<u64>(),
                "peak": peaks,
            })
        )?;
    }
    drop(stdout);

    let _ = tokio::time::timeout(Duration::from_secs(10), server).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), fanout).await;
    let mut composition = assembled.composition;
    composition.host.stop().await;
    assembled.pools.close().await;
    Ok(i32::from(!outcomes.iter().all(|o| o.pass)))
}

/// One owner per team, each with ten projects (sessions minted directly: the sign-in flow is
/// e2e-tested elsewhere and would only measure the mail capture here).
async fn seed(
    pool: &sqlx::PgPool,
    http: &reqwest::Client,
    base: &str,
    teams: usize,
    scale: f64,
) -> anyhow::Result<Vec<Person>> {
    let run = ulid::Ulid::new().to_string().to_lowercase();
    let projects_each = if scale >= 0.5 { 10 } else { 3 };
    let gate = Arc::new(Semaphore::new(32));
    let mut tasks = Vec::with_capacity(teams);
    for t in 0..teams {
        let (pool, http, base, run, gate) = (
            pool.clone(),
            http.clone(),
            base.to_owned(),
            run.clone(),
            Arc::clone(&gate),
        );
        tasks.push(tokio::spawn(async move {
            let _permit = gate.acquire().await?;
            let mut tx = pool.begin().await?;
            let email = format!("lt-{run}-{t}@loadtest.localhost");
            let (account, _) =
                ever_one_auth::accounts::find_or_create_by_email(&mut tx, &email, None, None)
                    .await?;
            let session = ever_one_auth::sessions::create(
                &mut tx,
                account,
                None,
                ever_one_auth::sessions::Kind::account_wide("loadtest"),
                Some("ever-one loadtest"),
                None,
                time::OffsetDateTime::now_utc(),
            )
            .await?;
            tx.commit().await?;
            let cookie = format!("one_session={}; one_csrf=lt", session.token);
            let team: Value = http
                .post(format!("{base}/v1/teams"))
                .header("cookie", &cookie)
                .header("x-one-csrf", "lt")
                .json(&json!({ "name": format!("Load {t} {}", &run[20..]) }))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let workspace = team["id"].as_str().unwrap_or_default().to_owned();
            for p in 0..projects_each {
                http.post(format!("{base}/v1/projects"))
                    .header("cookie", &cookie)
                    .header("x-one-csrf", "lt")
                    .json(&json!({ "name": format!("lt-{t}-{p}"), "provider": "fake" }))
                    .send()
                    .await?
                    .error_for_status()?;
            }
            let app = seed_resources(&http, &base, &cookie, t).await?;
            anyhow::Ok(Person {
                cookie,
                workspace,
                app,
            })
        }));
    }
    let mut people = Vec::with_capacity(teams);
    for task in tasks {
        people.push(task.await.context("seed task")??);
    }
    Ok(people)
}

/// An app project with three resources, two of them labelled `team=web` (spec 022 A-H01-16: a
/// label-filtered list stays inside the reads budget on the seeded corpus).
#[cfg(feature = "plugin-resources")]
async fn seed_resources(
    http: &reqwest::Client,
    base: &str,
    cookie: &str,
    t: usize,
) -> anyhow::Result<Option<String>> {
    let project: Value = http
        .post(format!("{base}/v1/projects"))
        .header("cookie", cookie)
        .header("x-one-csrf", "lt")
        .json(&json!({ "name": format!("lt-{t}-app"), "kind": "app" }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let slug = project["slug"].as_str().unwrap_or_default().to_owned();
    for (name, team) in [("web", "web"), ("api", "web"), ("worker", "jobs")] {
        http.post(format!("{base}/v1/resources"))
            .header("cookie", cookie)
            .header("x-one-csrf", "lt")
            .json(
                &json!({ "project": slug, "environment": "production", "kind": "app",
                           "name": name, "spec": { "image": "ghcr.io/acme/shop:1.4" },
                           "labels": { "team": team } }),
            )
            .send()
            .await?
            .error_for_status()?;
    }
    Ok(Some(slug))
}

#[cfg(not(feature = "plugin-resources"))]
#[expect(
    clippy::unused_async,
    reason = "the same signature as with the resources plugin"
)]
async fn seed_resources(
    _http: &reqwest::Client,
    _base: &str,
    _cookie: &str,
    _t: usize,
) -> anyhow::Result<Option<String>> {
    Ok(None)
}

/// Fires requests at a fixed rate for `window` (an open loop: a slow server builds a queue, as
/// real traffic would) and returns latencies and failures.
async fn drive<F>(rate: f64, window: Duration, request: F) -> (Vec<f64>, usize)
where
    F: Fn(usize) -> reqwest::RequestBuilder + Send + Sync + 'static,
{
    let request = Arc::new(request);
    let samples = Arc::new(Mutex::new(Vec::new()));
    let errors = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let gate = Arc::new(Semaphore::new(512));
    let every = Duration::from_secs_f64(1.0 / rate.max(0.5));
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
    let end = Instant::now() + window;
    let mut tasks = Vec::new();
    let mut n = 0usize;
    while Instant::now() < end {
        tick.tick().await;
        let Ok(permit) = Arc::clone(&gate).acquire_owned().await else {
            break;
        };
        let (request, samples, errors) = (
            Arc::clone(&request),
            Arc::clone(&samples),
            Arc::clone(&errors),
        );
        let i = n;
        n += 1;
        tasks.push(tokio::spawn(async move {
            let _permit = permit;
            let t0 = Instant::now();
            let ok = request(i)
                .send()
                .await
                .is_ok_and(|r| r.status().is_success());
            let elapsed = ms(t0.elapsed());
            if ok {
                samples
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(elapsed);
            } else {
                errors.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }));
    }
    for t in tasks {
        let _ = t.await;
    }
    let samples = std::mem::take(&mut *samples.lock().unwrap_or_else(PoisonError::into_inner));
    (samples, errors.load(std::sync::atomic::Ordering::Relaxed))
}

async fn reads(
    http: &reqwest::Client,
    base: &str,
    people: &[Person],
    rate: f64,
    window: Duration,
) -> Outcome {
    let (http, base, people) = (http.clone(), base.to_owned(), people.to_vec());
    let (samples, errors) = drive(rate, window, move |i| {
        let who = &people[i % people.len()];
        let resources = who
            .app
            .as_ref()
            .map(|app| format!("/v1/resources?project={app}&labels=team=web"));
        let path = match (i % 5, resources) {
            (0, _) => "/v1/auth/me".to_owned(),
            (1, _) => "/v1/projects".to_owned(),
            (2, _) => "/v1/search?q=lt".to_owned(),
            (4, Some(list)) => list,
            _ => "/v1/billing".to_owned(),
        };
        http.get(format!("{base}{path}"))
            .header("cookie", &who.cookie)
    })
    .await;
    outcome("reads", samples, errors, 50.0)
}

async fn writes(
    http: &reqwest::Client,
    base: &str,
    people: &[Person],
    rate: f64,
    window: Duration,
) -> Outcome {
    let (http, base, people) = (http.clone(), base.to_owned(), people.to_vec());
    let run = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (samples, errors) = drive(rate, window, move |i| {
        let who = &people[i % people.len()];
        http.post(format!("{base}/v1/projects"))
            .header("cookie", &who.cookie)
            .header("x-one-csrf", "lt")
            .json(&json!({ "name": format!("w-{run}-{i}"), "provider": "fake" }))
    })
    .await;
    outcome("writes", samples, errors, 150.0)
}

/// The value of `"slug":"…"` in an SSE data line.
fn slug_in(line: &str) -> Option<&str> {
    let start = line.find("\"slug\":\"")? + 8;
    let rest = &line[start..];
    Some(&rest[..rest.find('"')?])
}

/// SSE subscribers spread over the teams; a project created in each of the first teams must reach
/// every subscriber of that team.
#[allow(
    clippy::too_many_lines,
    reason = "subscribe, publish, wait, measure: one scenario read top to bottom"
)]
async fn sse_fanout(
    http: &reqwest::Client,
    base: &str,
    people: &[Person],
    subscribers: usize,
) -> anyhow::Result<Outcome> {
    let received: Arc<Mutex<Vec<(String, Instant)>>> = Arc::default();
    let ready = Arc::new(tokio::sync::Barrier::new(subscribers + 1));
    let stop = CancellationToken::new();
    let mut readers = Vec::with_capacity(subscribers);
    for s in 0..subscribers {
        let who = people[s % people.len()].clone();
        let (http, base, received, ready, stop) = (
            http.clone(),
            base.to_owned(),
            Arc::clone(&received),
            Arc::clone(&ready),
            stop.clone(),
        );
        readers.push(tokio::spawn(async move {
            let response = http
                .get(format!("{base}/rt/sse?topics=projects:{}", who.workspace))
                .header("cookie", &who.cookie)
                .timeout(Duration::from_secs(600))
                .send()
                .await;
            ready.wait().await;
            let Ok(response) = response else { return };
            let mut stream = response.bytes_stream();
            let mut buffer = String::new();
            loop {
                tokio::select! {
                    () = stop.cancelled() => return,
                    chunk = stream.next() => {
                        let Some(Ok(chunk)) = chunk else { return };
                        let now = Instant::now();
                        buffer.push_str(&String::from_utf8_lossy(&chunk));
                        while let Some(end) = buffer.find('\n') {
                            let line: String = buffer.drain(..=end).collect();
                            if line.starts_with("data:")
                                && let Some(slug) = slug_in(&line)
                            {
                                received
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .push((slug.to_owned(), now));
                            }
                        }
                    }
                }
            }
        }));
    }
    ready.wait().await;
    // Let every stream attach before the first write.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let publishers = people.len().min(subscribers).min(50);
    let run = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut committed: HashMap<String, Instant> = HashMap::new();
    let mut errors = 0usize;
    for (i, who) in people.iter().take(publishers).enumerate() {
        let name = format!("f-{run}-{i}");
        let ok = http
            .post(format!("{base}/v1/projects"))
            .header("cookie", &who.cookie)
            .header("x-one-csrf", "lt")
            .json(&json!({ "name": name, "provider": "fake" }))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if ok {
            committed.insert(name, Instant::now());
        } else {
            errors += 1;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Every subscriber of a publishing team should see its event; wait for stragglers.
    let expected: usize = (0..subscribers)
        .filter(|s| s % people.len() < publishers)
        .count();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let seen = received
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(slug, _)| committed.contains_key(slug))
            .count();
        if seen >= expected || Instant::now() > deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    stop.cancel();
    for r in readers {
        let _ = r.await;
    }
    let received = std::mem::take(&mut *received.lock().unwrap_or_else(PoisonError::into_inner));
    let samples: Vec<f64> = received
        .iter()
        .filter_map(|(slug, at)| {
            committed
                .get(slug)
                .map(|c| ms(at.saturating_duration_since(*c)))
        })
        .collect();
    // A subscriber that never saw its team's event is a failure, not a missing sample.
    let missed = expected.saturating_sub(samples.len());
    Ok(outcome("fanout", samples, errors + missed, 250.0))
}

/// Rooms of sockets (one team each); in every room one socket moves its cursor and the others
/// time how long until their snapshot shows it.
async fn presence(
    base: &str,
    people: &[Person],
    rooms: usize,
    sockets: usize,
) -> anyhow::Result<Outcome> {
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

    let rooms = rooms.min(people.len());
    // At most the per-account cap per room (one owner per team).
    let per_room = (sockets / rooms).clamp(2, PRESENCE_SOCKETS_PER_ACCOUNT);
    let samples: Arc<Mutex<Vec<f64>>> = Arc::default();
    let errors = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ws_base = base.replace("http://", "ws://");
    let mut tasks = Vec::new();
    for (r, who) in people.iter().take(rooms).enumerate() {
        let sent: Arc<Mutex<HashMap<u64, Instant>>> = Arc::default();
        for s in 0..per_room {
            let mut request =
                format!("{ws_base}/rt/presence?room=/loadtest/{r}").into_client_request()?;
            request.headers_mut().insert("cookie", who.cookie.parse()?);
            let (sent, samples, errors) =
                (Arc::clone(&sent), Arc::clone(&samples), Arc::clone(&errors));
            tasks.push(tokio::spawn(async move {
                let Ok((socket, _)) = tokio_tungstenite::connect_async(request).await else {
                    errors.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return;
                };
                let (mut tx, mut rx) = socket.split();
                let end = Instant::now() + Duration::from_secs(5);
                let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
                let mut next_move = Instant::now() + Duration::from_millis(500);
                let mut stamp = 0u64;
                while Instant::now() < end {
                    // Socket 0 moves (5 times a second); the others watch.
                    let wait = next_move.saturating_duration_since(Instant::now());
                    tokio::select! {
                        () = tokio::time::sleep(wait), if s == 0 => {
                            stamp += 1;
                            #[allow(clippy::cast_precision_loss, reason = "a small counter")]
                            let x = stamp as f64 / 1000.0;
                            sent.lock().unwrap_or_else(PoisonError::into_inner).insert(stamp, Instant::now());
                            let frame = json!({ "cursor": { "x": x, "y": 0.5 } }).to_string();
                            if tx.send(Message::Text(frame.into())).await.is_err() {
                                return;
                            }
                            next_move = Instant::now() + Duration::from_millis(200);
                        }
                        frame = rx.next() => {
                            let Some(Ok(Message::Text(text))) = frame else {
                                if frame.is_none() { return; }
                                continue;
                            };
                            if s == 0 { continue; }
                            let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
                            let now = Instant::now();
                            for m in v["members"].as_array().into_iter().flatten() {
                                let Some(x) = m["cursor"]["x"].as_f64() else { continue };
                                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "the counter sent above")]
                                let stamp = (x * 1000.0).round() as u64;
                                if seen.insert(stamp)
                                    && let Some(at) = sent.lock().unwrap_or_else(PoisonError::into_inner).get(&stamp)
                                {
                                    samples.lock().unwrap_or_else(PoisonError::into_inner).push(ms(now.saturating_duration_since(*at)));
                                }
                            }
                        }
                    }
                }
            }));
        }
    }
    for t in tasks {
        let _ = t.await;
    }
    let samples = std::mem::take(&mut *samples.lock().unwrap_or_else(PoisonError::into_inner));
    Ok(outcome(
        "presence",
        samples,
        errors.load(std::sync::atomic::Ordering::Relaxed),
        100.0,
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn percentiles_and_budgets() {
        let o = super::outcome("t", (1..=100).map(f64::from).collect(), 0, 99.0);
        assert!((o.p50_ms - 50.0).abs() < f64::EPSILON);
        assert!((o.p99_ms - 99.0).abs() < f64::EPSILON);
        assert!(o.pass);
        assert!(
            !super::outcome("t", vec![1.0], 1, 99.0).pass,
            "an error misses"
        );
        assert!(
            !super::outcome("t", Vec::new(), 0, 99.0).pass,
            "no samples misses"
        );
        assert_eq!(super::scaled(1000.0, 0.05, 4), 50);
        assert_eq!(super::scaled(100.0, 0.01, 2), 2);
        // Loadtest runs only where the fakes it switches on start, so it refuses what they refuse,
        // a user name in front of the host among them.
        for url in [
            "http://localhost:8970",
            "http://127.0.0.1:8970",
            "http://[::1]:8970",
            "http://one.localhost:8970",
        ] {
            assert!(super::loopback(url), "{url}");
        }
        for url in [
            "https://one-app.ever.co",
            "http://admin@localhost:8970",
            "http://admin:secret@127.0.0.1:8970",
        ] {
            assert!(!super::loopback(url), "{url}: a fake would refuse it");
        }
        assert_eq!(
            super::slug_in(r#"data: {"id":"1","slug":"lt-1-2"}"#),
            Some("lt-1-2")
        );
    }
}
