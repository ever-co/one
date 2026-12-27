//! `TenancyAuthorizer::authorize_each` on real Postgres. Several tokens in one round of lookups
//! answer as the table in `authorize_common` says `authorize` answers each one: every kind of
//! principal, in a team with no sign-in rule, one that requires its own sign-in method, one that
//! requires a second factor and one that requires both, whatever the order of the tokens and
//! however often one is asked. What a batch runs (its pool acquires and statements) is counted in
//! `authorize_each_statements.rs`, alone in its own process. Skips (with a message) when
//! `DATABASE_URL` is not set.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    reason = "assertions in tests are the point; a skip message is for the human running them"
)]

mod authorize_common;

use std::sync::Arc;

use authorize_common::{Case, PLUGIN_TOKENS, TOKENS, cases, pool, said};
use ever_one_core::{Principal, WorkspaceId};
use ever_one_db::PgPool;
use ever_one_tenancy::TenancyAuthorizer;
use ever_one_tenancy::roles::Catalog;

/// The batch's answers as text, one per token (an answer for every token alike, repeated).
async fn each(
    authorizer: &TenancyAuthorizer,
    principal: &Principal,
    workspace: WorkspaceId,
    tokens: &[&str],
) -> Vec<String> {
    match authorizer
        .authorize_each(principal, workspace, tokens)
        .await
    {
        Ok(answers) => {
            assert_eq!(answers.len(), tokens.len(), "one answer per token");
            answers.into_iter().map(|a| said(&a)).collect()
        }
        Err(e) => vec![said(&Err(e)); tokens.len()],
    }
}

fn authorizer(pool: &PgPool) -> TenancyAuthorizer {
    TenancyAuthorizer::new(pool.clone(), Arc::new(Catalog::new(PLUGIN_TOKENS)))
}

#[tokio::test]
async fn authorize_each_answers_as_the_pinned_table() {
    let Some(pool) = pool().await else { return };
    let authorizer = authorizer(&pool);
    let cases = cases(&pool).await;
    let twice: Vec<&str> = TOKENS.iter().chain(&TOKENS).copied().collect();
    for Case {
        who,
        principal,
        workspace,
        want,
    } in &cases
    {
        assert_eq!(
            &each(&authorizer, principal, *workspace, &TOKENS).await,
            want,
            "{who}"
        );
        // In reverse: an answer does not depend on which token came first, so what a key holds
        // is kept from one token to the next, never an answer.
        let mut reversed = TOKENS;
        reversed.reverse();
        let mut back = each(&authorizer, principal, *workspace, &reversed).await;
        back.reverse();
        assert_eq!(&back, want, "{who}, reversed");
        // Twice over: a token asked again is answered alike.
        let doubled: Vec<String> = want.iter().chain(want).cloned().collect();
        assert_eq!(
            each(&authorizer, principal, *workspace, &twice).await,
            doubled,
            "{who}, twice"
        );
    }
    assert_eq!(cases.len(), 30, "every case was asked");
}
