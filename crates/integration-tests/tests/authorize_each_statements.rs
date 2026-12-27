//! What `TenancyAuthorizer::authorize_each` runs on real Postgres: a batch of 200 tokens takes as
//! many pool acquires, and runs as many statements, as a batch of one. Skips (with a message) when
//! `DATABASE_URL` is not set.
//!
//! The statements are counted by a `tracing` subscriber set for this thread only. This file holds
//! one test, so libtest runs nothing else in its process: beside another test running on another
//! thread (as in `authorize_each.rs`), the subscriber sees no statement at all, and the count reads
//! `[0, 0, 0]`. Keep it the only test here.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    reason = "assertions in tests are the point; a skip message is for the human running them"
)]

mod authorize_common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use authorize_common::{PLUGIN_TOKENS, TOKENS, cases, pool};
use ever_one_db::PgPool;
use ever_one_tenancy::TenancyAuthorizer;
use ever_one_tenancy::roles::Catalog;

fn authorizer(pool: &PgPool) -> TenancyAuthorizer {
    TenancyAuthorizer::new(pool.clone(), Arc::new(Catalog::new(PLUGIN_TOKENS)))
}

/// The statements sqlx runs on this thread: `sqlx-core`'s query logger sends one `sqlx::query`
/// event per statement, at a level its settings choose, so every level is counted.
struct Statements(Arc<AtomicUsize>);

impl tracing::Subscriber for Statements {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target() == "sqlx::query"
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if event.metadata().target() == "sqlx::query" {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

/// A batch looks up what its principal holds once, however many tokens it asks about. Counted as
/// pool acquires, one per lookup: a key's membership and role, the team's sign-in rule, its scopes
/// and its restriction are 4; a person's and a workflow run's are 2. A lookup read again for each
/// token would multiply a busy database into the `permissions` check's budget.
///
/// The statements are counted too: one acquire can carry several, so a statement run for each token
/// on a connection already held would leave the acquires as they are. A batch of 200 tokens runs as
/// many statements as a batch of one. The test runs on one thread (a current-thread runtime), alone
/// in its process (see the file's doc), where the counter is the subscriber; each principal asks
/// once before it is counted, so what a first use of a connection runs is not in the count.
#[tokio::test]
async fn a_batch_looks_up_what_its_principal_holds_once() {
    let Some(pool) = pool().await else { return };
    let cases = cases(&pool).await;
    let statements = Arc::new(AtomicUsize::new(0));
    let _counting = tracing::subscriber::set_default(Statements(statements.clone()));
    let acquired = Arc::new(AtomicUsize::new(0));
    let (opened, reused) = (acquired.clone(), acquired.clone());
    let counted = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .after_connect(move |_, _| {
            opened.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok::<(), sqlx::Error>(()) })
        })
        .before_acquire(move |_, _| {
            reused.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok::<bool, sqlx::Error>(true) })
        })
        .connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    let authorizer = authorizer(&counted);
    let many: Vec<&str> = TOKENS.iter().cycle().take(200).copied().collect();
    for (who, lookups) in [
        ("the owner", 2),
        ("a key with scopes", 4),
        ("a workflow run", 2),
    ] {
        let case = cases.iter().find(|c| c.who == who).unwrap();
        // The principal asks once before it is counted.
        let first = authorizer
            .authorize_each(&case.principal, case.workspace, &TOKENS)
            .await
            .unwrap();
        assert_eq!(first.len(), TOKENS.len(), "{who}");
        let mut ran = Vec::new();
        for tokens in [&["teams:read"][..], &TOKENS, &many] {
            let (before, run_before) = (
                acquired.load(Ordering::SeqCst),
                statements.load(Ordering::SeqCst),
            );
            let answers = authorizer
                .authorize_each(&case.principal, case.workspace, tokens)
                .await
                .unwrap();
            assert_eq!(answers.len(), tokens.len(), "{who}");
            assert_eq!(
                acquired.load(Ordering::SeqCst) - before,
                lookups,
                "{who}, {} tokens",
                tokens.len()
            );
            ran.push(statements.load(Ordering::SeqCst) - run_before);
        }
        assert!(
            ran[0] >= lookups,
            "{who}: the statements are counted: {ran:?}"
        );
        assert_eq!(
            ran,
            [ran[0]; 3],
            "{who}: the statements of 1, {} and 200 tokens",
            TOKENS.len()
        );
    }
}
