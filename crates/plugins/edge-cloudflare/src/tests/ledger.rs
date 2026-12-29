use super::fixture::{Case, Fixture, VERSION, package, plan};
use ever_one_core::Principal;
use ever_one_edge_cloud_api::{
    CustomerLedger, LedgerCall, LedgerStatement, ProviderError as Error, UploadPlan,
};
use serde_json::{Value, json};

pub(super) fn reply(case: Case, body: &[u8]) -> Value {
    let request: Value = serde_json::from_slice(body).unwrap();
    let mut row = json!({"now":400,"fence":3,"until":520});
    if request["params"].as_array().unwrap().len() == 12 {
        row = json!({"now":400,"fence":0,"until":0});
    }
    if request["sql"] == LedgerStatement::Confirm.sql() {
        row = json!({"now":400,"fence":3,"until":0});
    }
    let rows = match case {
        Case::LostLease => json!([]),
        Case::BadHashes => json!([row, row]),
        Case::ShortLease => json!([{"now":400,"until":400,"fence":4}]),
        Case::Stale => json!([{"now":400,"until":520,"fence":9_007_199_254_740_992_u64}]),
        Case::NoBinding => json!([{"now":400}]),
        _ => json!([row]),
    };
    let reply = json!({"success":case!=Case::BadBatch,"results":rows});
    if case == Case::UnexpectedBinding {
        json!([reply, reply])
    } else {
        json!([reply])
    }
}

fn call(p: &UploadPlan, statement: LedgerStatement) -> LedgerCall<'_> {
    let arity = match statement {
        LedgerStatement::Inspect => 12,
        LedgerStatement::Claim => 15,
        LedgerStatement::Renew | LedgerStatement::Confirm => 16,
        LedgerStatement::Settle => 17,
    };
    let mut args = vec!["x".into(); arity];
    args[1] = p.target.clone();
    args[2] = "project's sample".into();
    LedgerCall {
        actor: &Principal::System,
        workspace: p.workspace,
        provider: &p.provider,
        account: &p.account,
        connection: &p.connection,
        target: &p.target,
        statement,
        args,
    }
}

fn settings() -> UploadPlan {
    plan(&package(true, b"export default {}"))
}

#[tokio::test]
async fn ledger_uses_a_new_scoped_loan_and_bound_parameters_for_each_statement() {
    let p = settings();
    let f = Fixture::new(&p, Case::Ok).await;
    let ledger = f.ledger(&p, VERSION);
    let statements = [
        LedgerStatement::Inspect,
        LedgerStatement::Claim,
        LedgerStatement::Renew,
        LedgerStatement::Settle,
        LedgerStatement::Confirm,
    ];
    for op in statements {
        let reading = ledger.execute(call(&p, op)).await.unwrap().unwrap();
        assert_eq!(reading.now, 400);
        assert_eq!(
            reading.generation,
            if op == LedgerStatement::Inspect { 0 } else { 3 }
        );
    }
    let log = f.world.log.lock().unwrap();
    assert_eq!(log.borrowed, statements.len());
    assert_eq!(log.posts.len(), statements.len());
    for ((path, data), op) in log.posts.iter().zip(statements) {
        assert_eq!(path, &format!("d1/database/{VERSION}/query"));
        let doc: Value = serde_json::from_str(data).unwrap();
        assert_eq!(doc["sql"], op.sql());
        assert_eq!(doc["params"], json!(call(&p, op).args));
        assert!(!op.sql().contains("project's sample"));
    }
}

#[tokio::test]
async fn an_unrelated_installation_or_credential_cannot_reach_the_ledger() {
    let p = settings();
    let f = Fixture::new(&p, Case::Ok).await;
    let ledger = f.ledger(&p, VERSION);
    let request = || call(&p, LedgerStatement::Renew);
    for index in 0..7 {
        let mut q = request();
        match index {
            0 => q.target = "other",
            1 => q.workspace = ever_one_core::WorkspaceId::new(),
            2 => q.provider = "other",
            3 => q.connection = "other",
            4 => q.account = "other",
            5 => q.args[1] = "other".to_owned(),
            _ => q.args.clear(),
        }
        assert!(ledger.execute(q).await.is_err());
    }
    assert_eq!(f.world.log.lock().unwrap().borrowed, 0);
    assert!(
        f.ledger(&p, "wrong/database")
            .execute(request())
            .await
            .is_err()
    );
    assert!(f.world.log.lock().unwrap().posts.is_empty());
    let f = Fixture::new(&p, Case::WrongAccount).await;
    assert!(f.ledger(&p, VERSION).execute(request()).await.is_err());
    assert!(f.world.log.lock().unwrap().posts.is_empty());
}

#[tokio::test]
async fn no_row_is_a_refusal_and_an_ambiguous_result_never_retries() {
    let p = settings();
    for case in [
        Case::LostLease,
        Case::BadHashes,
        Case::BadBatch,
        Case::ShortLease,
        Case::NoBinding,
        Case::UnexpectedBinding,
        Case::Stale,
        Case::Redirect,
        Case::Denied,
        Case::RateLimit,
        Case::Unavailable,
    ] {
        let f = Fixture::new(&p, case).await;
        let result = f
            .ledger(&p, VERSION)
            .execute(call(&p, LedgerStatement::Claim))
            .await;
        assert_eq!(f.world.log.lock().unwrap().posts.len(), 1);
        match case {
            Case::LostLease => assert!(result.unwrap().is_none()),
            Case::RateLimit => assert!(matches!(result, Err(Error::RateLimited(_)))),
            Case::Denied => assert!(matches!(result, Err(Error::MissingRight("d1")))),
            _ => assert!(result.is_err()),
        }
    }
}
