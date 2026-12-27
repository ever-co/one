//! `Authorizer::authorize` on real Postgres, held to answers written out in `authorize_common`:
//! every kind of principal (a person by role, a custom role, support staff, a non-member, a deleted
//! member, team sessions, the assistant, the platform, nobody, keys with scopes or a restriction or
//! of another workspace, workflow runs), in a team with no sign-in rule, one that requires its own
//! sign-in method, one that requires a second factor and one that requires both, each asked about
//! the same tokens one at a time. Each answer's kind and words are compared, so the order the
//! checks run in is pinned too. Written against `authorize` only. Skips (with a message) when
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

use authorize_common::{PLUGIN_TOKENS, TOKENS, cases, pool, said};
use ever_one_core::Authorizer as _;
use ever_one_tenancy::TenancyAuthorizer;
use ever_one_tenancy::roles::Catalog;

#[tokio::test]
async fn authorize_answers_are_pinned() {
    let Some(pool) = pool().await else { return };
    let authorizer = TenancyAuthorizer::new(pool.clone(), Arc::new(Catalog::new(PLUGIN_TOKENS)));
    let cases = cases(&pool).await;
    let mut wrong = Vec::new();
    for case in &cases {
        for (token, want) in TOKENS.iter().zip(&case.want) {
            let got = said(
                &authorizer
                    .authorize(&case.principal, case.workspace, token)
                    .await,
            );
            if got != *want {
                wrong.push(format!(
                    "{}, asked `{token}`: {got:?}, not {want:?}",
                    case.who
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert_eq!(cases.len(), 30, "every case was asked");
}
