//! End-to-end S1 checks keep places in the author's text.
use ever_one_app_document::{CapabilityReport, ComparisonOptions, read_for_target};
use serde_json::json;

const DOC: &[u8] = b"version: 2
kind: app
name: 'notes'
spec:
  appSpecVersion: 2
  runtime:
    form: worker
    worker:
      entry: dist/index.js
      compatibilityDate: '2026-01-01'
  needs:
    - name: private-notes
      type: keyValue
      consistency: strong
";

#[test]
fn the_comparison_names_the_place_and_alternative() -> Result<(), Box<dyn std::error::Error>> {
    let mut target: CapabilityReport = serde_json::from_value(json!({
        "kind":"local","target":"local","forms":["worker"],"privateNetwork":false,
        "needs":{"keyValue":{"available":true,"options":{"consistency":["eventual","strong"]}}}
    }))?;
    let options = || ComparisonOptions {
        environment: Some("development"),
        others: &[],
        settled: &[],
    };
    let (ok, result) = read_for_target(DOC, &target, options());
    assert!(ok.is_clean(), "{:?}", ok.issues);
    assert_eq!(result.and_then(|r| r.form).as_deref(), Some("worker"));
    let other = [target.clone()];
    target.kind = "edge-cloud".into();
    target.target = Some("edge".into());
    target.needs = None;
    let (failed, result) = read_for_target(
        DOC,
        &target,
        ComparisonOptions {
            others: &other,
            ..options()
        },
    );
    assert!(!failed.is_clean());
    assert_eq!(failed.issues[0].code.as_str(), "need_unavailable");
    assert_eq!(failed.issues[0].line, 12);
    assert_eq!(failed.issues[0].fits, ["local"]);
    assert_eq!(result.ok_or("no result")?.fits, ["local"]);
    for bad in [b"\xff".as_slice(), b"version: 2\nkind: app\n", b"["] {
        let (invalid, placement) = read_for_target(bad, &target, options());
        assert!(!invalid.is_clean());
        assert!(placement.is_none());
    }
    Ok(())
}
