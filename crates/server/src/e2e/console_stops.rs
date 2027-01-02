//! The stop of an ended console session's job (spec 012 §1.3): owed from the end until the runner
//! answers, and asked again by the reaper.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{Method, StatusCode};
use ever_one_core::OneError;
use ever_one_runner_api::{EndedReason, JobHandle, JobSpec, JobState, Runner, Runners};
use serde_json::json;
use sqlx::Row as _;

use super::{App, Client, app, unique};

/// What [`Stubborn`] does with an ask to stop a job.
#[derive(Clone, Copy)]
enum Answer {
    Refuse,
    Never,
    Stop,
}

/// A runner that keeps every ask to stop a job, and answers it as told.
#[derive(Clone)]
struct Stubborn {
    id: &'static str,
    answer: Arc<Mutex<Answer>>,
    asked: Arc<Mutex<Vec<String>>>,
}

impl Stubborn {
    /// The runner `id`, registered in `app`.
    fn register(app: &App, id: &'static str, answer: Answer) -> Self {
        let runner = Self {
            id,
            answer: Arc::new(Mutex::new(answer)),
            asked: Arc::default(),
        };
        app.assembled
            .composition
            .host
            .resources()
            .get::<Runners>()
            .unwrap()
            .register(Arc::new(runner.clone()));
        runner
    }

    fn now(&self, answer: Answer) {
        *self.answer.lock().unwrap() = answer;
    }

    /// How often it was asked to stop `job`.
    fn asks(&self, job: &str) -> usize {
        self.asked
            .lock()
            .unwrap()
            .iter()
            .filter(|j| *j == job)
            .count()
    }
}

#[async_trait::async_trait]
impl Runner for Stubborn {
    fn id(&self) -> &str {
        self.id
    }

    async fn start(&self, _spec: &JobSpec) -> Result<JobHandle, OneError> {
        Err(OneError::invalid("this runner only stops"))
    }

    async fn status(&self, job: &str) -> Result<JobHandle, OneError> {
        Ok(JobHandle::new(job, self.id, JobState::Running, None))
    }

    async fn end(&self, job: &str, _reason: EndedReason) -> Result<(), OneError> {
        self.asked.lock().unwrap().push(job.to_owned());
        let answer = *self.answer.lock().unwrap();
        match answer {
            Answer::Refuse => Err(OneError::Upstream {
                service: self.id.into(),
                message: "503 Service Unavailable".into(),
            }),
            Answer::Never => std::future::pending().await,
            Answer::Stop => Ok(()),
        }
    }
}

/// A session of `member` with a job at `runner`: its id and its job's. Running and fresh, so
/// no reaper ends it (another test's included).
async fn running(app: &App, member: &mut Client, runner: &str) -> (String, String) {
    let (_, me) = member.call(Method::GET, "/v1/auth/me", None).await;
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let (id, job) = (format!("stop-{tag}"), format!("job-stop-{tag}"));
    sqlx::query(
        "INSERT INTO p_console.sessions
             (id, workspace_id, project_id, project_slug, runner, job_id, state, token_hash,
              started_at, runner_seen_at, last_activity_at)
         VALUES ($1, $2, 'p', 'p', $3, $4, 'running', 'x', now(), now(), now())",
    )
    .bind(&id)
    .bind(me["workspace"]["id"].as_str().unwrap())
    .bind(runner)
    .bind(&job)
    .execute(app.inspect())
    .await
    .unwrap();
    (id, job)
}

/// The session's state, and whether a stop is owed.
async fn owed(app: &App, id: &str) -> (String, bool) {
    let row = sqlx::query(
        "SELECT state, stop_asked_at IS NOT NULL AS owed FROM p_console.sessions WHERE id = $1",
    )
    .bind(id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    (row.get("state"), row.get("owed"))
}

/// One pass of the reaper, with the stop `id` owes at the head of its line: a pass asks for a
/// bounded number, and every test shares the table.
async fn reap(app: &App, id: &str) {
    sqlx::query(
        "UPDATE p_console.sessions SET stop_asked_at = now() - interval '10 years'
          WHERE id = $1 AND stop_asked_at IS NOT NULL",
    )
    .bind(id)
    .execute(app.inspect())
    .await
    .unwrap();
    let outcome = app
        .jobs
        .handler("console.reap")
        .unwrap()
        .run(json!({}))
        .await;
    assert!(matches!(outcome, ever_one_plugin_api::JobOutcome::Done));
}

async fn forget(app: &App, id: &str) {
    sqlx::query("DELETE FROM p_console.sessions WHERE id = $1")
        .bind(id)
        .execute(app.inspect())
        .await
        .unwrap();
}

/// A refused stop stays owed, and the reaper asks again each pass until the runner answers,
/// then never again. The member's end is kept either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_the_runner_refuses_is_asked_again_until_it_answers() {
    let Some(app) = app().await else { return };
    let runner = Stubborn::register(&app, "e2e-stubborn", Answer::Refuse);
    let mut alice = app.sign_in(&unique("stubborn")).await;
    let (id, job) = running(&app, &mut alice, runner.id).await;

    let (status, _) = alice
        .call(Method::DELETE, &format!("/v1/console/sessions/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(runner.asks(&job), 1, "the member's end asks for the stop");
    assert_eq!(
        owed(&app, &id).await,
        ("ended".to_owned(), true),
        "the end is kept, and the refused stop is owed"
    );

    reap(&app, &id).await;
    assert_eq!(runner.asks(&job), 2, "the reaper asks again");
    assert!(owed(&app, &id).await.1, "still owed");

    runner.now(Answer::Stop);
    reap(&app, &id).await;
    assert_eq!(runner.asks(&job), 3, "and again, now answered");
    assert_eq!(
        owed(&app, &id).await,
        ("ended".to_owned(), false),
        "nothing is owed once the runner answered"
    );

    reap(&app, &id).await;
    assert_eq!(runner.asks(&job), 3, "an answered stop is not asked again");
    forget(&app, &id).await;
}

/// The stop is owed before it is asked: a request that goes away while its runner hangs (a
/// closed page, a restarted server) leaves it owed, not lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_whose_request_went_away_is_asked_again() {
    let Some(app) = app().await else { return };
    let runner = Stubborn::register(&app, "e2e-hanging", Answer::Never);
    let mut alice = app.sign_in(&unique("hanging")).await;
    let (id, job) = running(&app, &mut alice, runner.id).await;

    let path = format!("/v1/console/sessions/{id}");
    tokio::select! {
        (status, _) = alice.call(Method::DELETE, &path, None) => {
            panic!("answered {status} while the runner hangs");
        }
        () = async {
            while runner.asks(&job) == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        } => {}
    }
    assert_eq!(
        owed(&app, &id).await,
        ("ended".to_owned(), true),
        "the end is kept, and so is the stop nobody waits for"
    );

    runner.now(Answer::Stop);
    reap(&app, &id).await;
    assert_eq!(runner.asks(&job), 2, "the reaper asks again");
    assert!(!owed(&app, &id).await.1, "answered");
    forget(&app, &id).await;
}

/// A runner this process does not have (taken out of the configuration) cannot be asked: the
/// stop stays owed, at the back of the line, until the runner is there again. A session that
/// ends with an answer owes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_waits_for_a_runner_that_is_not_there() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("absent")).await;
    let (id, job) = running(&app, &mut alice, "e2e-absent").await;

    let path = format!("/v1/console/sessions/{id}");
    let (status, _) = alice.call(Method::DELETE, &path, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(owed(&app, &id).await, ("ended".to_owned(), true));

    reap(&app, &id).await;
    let back: bool = sqlx::query_scalar(
        "SELECT stop_asked_at > now() - interval '1 hour' FROM p_console.sessions
          WHERE id = $1",
    )
    .bind(&id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert!(back, "still owed, and behind the others");

    let runner = Stubborn::register(&app, "e2e-absent", Answer::Stop);
    reap(&app, &id).await;
    assert_eq!(runner.asks(&job), 1, "asked once it is there");
    assert!(!owed(&app, &id).await.1, "answered");

    let (answered, job) = running(&app, &mut alice, runner.id).await;
    let path = format!("/v1/console/sessions/{answered}");
    let (status, _) = alice.call(Method::DELETE, &path, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(runner.asks(&job), 1);
    assert_eq!(
        owed(&app, &answered).await,
        ("ended".to_owned(), false),
        "a stop answered at once is not owed"
    );
    forget(&app, &id).await;
    forget(&app, &answered).await;
}
