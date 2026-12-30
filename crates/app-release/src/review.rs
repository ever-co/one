//! Describe a candidate independently of whether it can run on this computer.
//! The baseline is the previous signed request. It is never a grant.
use super::{Authenticated, Details, Source, authenticate, supported};
use anyhow::{Context as _, Result, ensure};
use ever_app_spec::{
    AppPlace, Right, RightChange, compare_rights, hash_rights, resolve_document, rights_of,
};
use serde_json::{Value, json};

/// A verified local proposal. Its subject is available even when it needs unsupported services.
pub struct LocalReview {
    /// Immutable tag from the authenticated attachment.
    pub tag: String,
    /// Digest for the signed package, including the App document.
    pub digest: String,
    /// Descriptive metadata only. It cannot grant rights or change a receipt.
    pub report: Value,
    /// Exactly the result of the ordinary release gate, before local host checks.
    pub release: Result<Authenticated>,
}

const PLACE: AppPlace<'static> = AppPlace {
    target: Some("local"),
    environment: Some("development"),
};

fn document(app: &Details) -> Result<Value> {
    ever_one_app_document::read_bytes(&app.document)
        .value
        .context("missing authenticated document")
}

// Names of rights and scopes are needed for a decision. A publisher's free text,
// settings, service credentials and defaults are not part of this display.
fn fields(right: &Right) -> Value {
    json!({"kind":right.kind, "name":right.name, "values":right.values})
}

pub(super) fn changes(current: Option<&Details>, candidate: &Details) -> Result<Value> {
    let before = current
        .map(document)
        .transpose()?
        .map(|doc| rights_of(&doc, PLACE));
    let doc = document(candidate)?;
    let wanted = rights_of(&doc, PLACE);
    let lines = compare_rights(before.as_deref(), &wanted);
    let differences: Vec<_> = lines
        .iter()
        .map(|line| {
            json!({"change":line.change, "right":fields(&line.right),
               "before":line.before.iter().map(fields).collect::<Vec<_>>()})
        })
        .collect();
    let resolved = resolve_document(&doc, PLACE);
    let spec = &resolved.document["spec"];
    let needs: Vec<_> = spec["needs"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|n| {
            json!({
                "name":n["name"],"type":n["type"]
            })
        })
        .collect();
    let roles: Vec<_> = spec["access"]["roles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|role| role["name"].as_str())
        .collect();
    Ok(json!({
        "target":"local","environment":"development",
        "name":candidate.config.name,"tag":candidate.tag,"package":candidate.digest,"form":candidate.config.form.name(),
        "previous":current.map(|app|json!({"tag":app.tag,"package":app.digest,"form":app.config.form.name()})),
        "previousRightsHash":before.as_deref().map(hash_rights),
        "rightsHash":hash_rights(&wanted),
        "expandedRights":lines.iter().any(|line|matches!(line.change,RightChange::Added|RightChange::Wider)),
        "rights":differences, "needs":needs,"roles":roles,
        "migrations":candidate.config.migrations.as_ref().map(|m|m.files.as_slice()).unwrap_or_default()
    }))
}

/// Compare a candidate with a previously authenticated, locally supported release from
/// the same repository and publisher, or with the S1 defaults for a new installation.
/// Current local receipts cannot contain tools, migrations or nonempty needs. All such
/// items in the result are proposed additions, never rights already granted.
///
/// # Errors
/// Returns an error before a report is produced if the signature, repository, tag,
/// package checks or App identity do not agree.
pub fn review_local(
    source: &Source,
    tag: Option<&str>,
    bytes: &[u8],
    pem: &str,
    current: Option<&Details>,
) -> Result<LocalReview> {
    let (verified, tools) = authenticate(source, tag, bytes, pem)?;
    let app = verified.details();
    if let Some(old) = current {
        ensure!(
            old.config.name == app.config.name,
            "release changed the App name"
        );
    }
    let mut report = changes(current, app)?;
    report["attachment"] = json!(verified.envelope_digest());
    report["publisher"] = json!(verified.publisher_digest());
    report["tools"] = json!(tools);
    Ok(LocalReview {
        tag: app.tag.clone(),
        digest: app.digest.clone(),
        report,
        release: supported(verified, &tools),
    })
}
