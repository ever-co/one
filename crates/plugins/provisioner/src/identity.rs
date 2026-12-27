//! Machine identity (spec 018 §2.1; PS §5.4, §7.3 P3/P6/P7; IA §3.3–§3.5): `:issue-identity`,
//! `:renew-identity`, `:rotate-identity`, `:revoke`, and the readiness that follows
//! (`machine.ready`, batch readiness). No secret is stored: the Tailscale key and the volume key go
//! to the machine and to OpenBao only, and `:issue-identity` is never replayed from storage.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use ever_one_platform_api::provisioner::{
    CertBundle, IdentityMaterial, IssueIdentityRequest, MachineEndpoints, MachineState,
    ReasonRequest, RenewIdentityRequest, RotateIdentityResponse, VolumeEncryption,
};
use ever_one_platform_api::server::{json, parse_body};
use ever_one_platform_api::{Code, Problem};
use ever_one_provisioner_api::labels::{hostname, short10};
use ever_one_provisioner_api::{MachineRef, NetworkMode};
use rand::RngCore as _;
use rcgen::{
    CertificateSigningRequestParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, SanType, SerialNumber,
};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use sqlx::Row as _;
use time::OffsetDateTime;

use crate::mstore::{self, MachineRow};
use crate::{Service, bao, jobs, tailscale};

type Svc = Arc<Service>;

/// The Instance CA (decision 2): signs the instance certificates the gateway and bao-edge trust.
pub(crate) struct InstanceCa {
    issuer: Issuer<'static, KeyPair>,
    /// The CA certificate (PEM): the `ca_chain` and the OpenBao role's trust anchor.
    pub(crate) ca_pem: String,
    days: i64,
}

impl std::fmt::Debug for InstanceCa {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstanceCa")
            .field("days", &self.days)
            .finish_non_exhaustive()
    }
}

/// A signed instance certificate.
#[derive(Debug, Clone)]
pub(crate) struct Signed {
    pub(crate) pem: String,
    pub(crate) serial: String,
    pub(crate) not_after: OffsetDateTime,
}

impl InstanceCa {
    /// From the CA certificate and key (PEM).
    ///
    /// # Errors
    /// Unreadable PEM, or a key that does not match.
    pub(crate) fn new(cert_pem: &str, key_pem: &str, days: u32) -> Result<Self, String> {
        let key = KeyPair::from_pem(key_pem).map_err(|e| format!("the Instance CA key: {e}"))?;
        let issuer = Issuer::from_ca_cert_pem(cert_pem, key)
            .map_err(|e| format!("the Instance CA certificate: {e}"))?;
        Ok(Self {
            issuer,
            ca_pem: cert_pem.to_owned(),
            days: i64::from(days.clamp(1, 7)),
        })
    }

    /// Signs `csr_pem` for `instance` (decision 2): the CSR's key is kept; its names are not —
    /// CN `ins_<id>`, the one SPIFFE URI SAN, client auth, `days` days.
    ///
    /// # Errors
    /// An unreadable or badly signed CSR.
    pub(crate) fn sign(&self, csr_pem: &str, instance: &str) -> Result<Signed, String> {
        let mut csr = CertificateSigningRequestParams::from_pem(csr_pem)
            .map_err(|_| "the CSR does not parse or its signature does not verify".to_owned())?;
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, format!("ins_{instance}"));
        csr.params.distinguished_name = dn;
        let san = ever_one_instance_proto::spiffe::instance_spiffe_id(instance);
        csr.params.subject_alt_names = vec![SanType::URI(
            rcgen::string::Ia5String::try_from(san.as_str())
                .map_err(|_| "the instance id is not a URI".to_owned())?,
        )];
        csr.params.is_ca = IsCa::NoCa;
        csr.params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        csr.params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        csr.params.use_authority_key_identifier_extension = true;
        let mut serial = [0u8; 16];
        rand::rng().fill_bytes(&mut serial);
        serial[0] &= 0x7f;
        serial[0] |= 0x01;
        csr.params.serial_number = Some(SerialNumber::from_slice(&serial));
        let now = OffsetDateTime::now_utc();
        let now = now.replace_nanosecond(0).unwrap_or(now);
        let not_after = now + time::Duration::days(self.days);
        csr.params.not_before = now - time::Duration::minutes(5);
        csr.params.not_after = not_after;
        let cert = csr
            .signed_by(&self.issuer)
            .map_err(|e| format!("signing: {e}"))?;
        Ok(Signed {
            pem: cert.pem(),
            serial: hex::encode(serial),
            not_after,
        })
    }
}

fn conflict(reason: &str, detail: impl Into<String>) -> Problem {
    Problem::new(Code::Conflict, detail).reason(reason)
}

fn unavailable(what: &str, error: &str) -> Problem {
    tracing::warn!(what, error, "provisioner: identity dependency");
    Problem::new(
        Code::ProviderUnavailable,
        format!("{what} did not answer; retry"),
    )
}

/// The three dependencies of identity issuance, or `501` (the operator's configuration).
fn parts(svc: &Service) -> Result<(&InstanceCa, &dyn bao::Bao, &dyn tailscale::Tailnet), Problem> {
    match (&svc.identity.ca, &svc.identity.bao, &svc.identity.tailnet) {
        (Some(ca), Some(b), Some(t)) => Ok((ca, b.as_ref(), t.as_ref())),
        _ => Err(Problem::new(
            Code::Unsupported,
            "identity issuance needs provisioner.instance_ca, provisioner.bao and provisioner.tailnet (spec 018 §2.1)",
        )),
    }
}

/// The instance's tailnet tags (PS §6.1).
pub(crate) fn tags(m: &MachineRow) -> Vec<String> {
    vec![
        "tag:agent-instance".to_owned(),
        format!("tag:ai-p-{}", short10(&m.tenant_id)),
    ]
}

async fn load(svc: &Service, caller: &str, id: &str) -> Result<MachineRow, Problem> {
    let mut conn = svc.pool.acquire().await.map_err(|e| Service::db(&e))?;
    mstore::machine(&mut conn, caller, id)
        .await
        .map_err(|e| Service::db(&e))?
        .ok_or_else(|| Problem::not_found(format!("no machine `{id}` for this caller")))
}

/// The binding checks of PS §5.4 step 3 (decision 1), in order.
pub(crate) fn check_binding(
    m: &MachineRow,
    req: &IssueIdentityRequest,
    key: &str,
) -> Result<(), Problem> {
    if m.state != MachineState::Running {
        return Err(conflict(
            "state",
            format!(
                "the machine is `{}`, not running",
                mstore::state_str(m.state)
            ),
        ));
    }
    if m.provider_server_id.as_deref() != Some(req.provider_server_id.as_str()) {
        return Err(conflict(
            "binding_mismatch",
            "the provider server id is not this machine's",
        ));
    }
    if m.backend == "hetzner"
        && let (Some(seen), Some(ours)) = (req.source_ip.as_deref(), m.ipv4.as_deref())
        && seen != ours
    {
        return Err(conflict(
            "binding_mismatch",
            "the enrollment came from another address than the machine's",
        ));
    }
    if m.image_version
        .as_deref()
        .is_some_and(|v| v != req.image_version)
    {
        return Err(conflict(
            "image_mismatch",
            "the runtime reports another image than the machine was created from",
        ));
    }
    let same_key = m.identity_idem_key.as_deref() == Some(key);
    if m.identity_issued && !req.reenroll && !(same_key && m.ready_at.is_none()) {
        return Err(conflict(
            "already_issued",
            "this machine's identity was issued; a re-enrollment says reenroll",
        ));
    }
    Ok(())
}

/// `POST /v1/machines/{id}:issue-identity` (decisions 1–5).
pub(crate) async fn issue(svc: &Svc, caller: &str, id: &str, key: &str, body: &Bytes) -> Response {
    match issue_inner(svc, caller, id, key, body).await {
        Ok(material) => json(StatusCode::OK, &material),
        Err(problem) => problem.into_response(),
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "PS §5.4 step 3, one check after another"
)]
async fn issue_inner(
    svc: &Svc,
    caller: &str,
    id: &str,
    key: &str,
    body: &Bytes,
) -> Result<IdentityMaterial, Problem> {
    let req: IssueIdentityRequest = parse_body(body)?;
    if req.csr.len() > 16 * 1024 || req.image_version.len() > 64 || req.boot_id.len() > 128 {
        return Err(Problem::invalid("the request is too large"));
    }
    let (ca, b, t) = parts(svc)?;
    let m = load(svc, caller, id).await?;
    check_binding(&m, &req, key)?;
    {
        // Not while a lifecycle job changes the machine (its provisioning may still be closing).
        let mut conn = svc.pool.acquire().await.map_err(|e| Service::db(&e))?;
        let busy: Option<String> = sqlx::query_scalar(
            "SELECT kind FROM p_provisioner.machine_jobs
              WHERE machine_id = $1 AND state = 'running' AND kind <> 'machine.provision' LIMIT 1",
        )
        .bind(&m.machine_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| Service::db(&e))?;
        if let Some(kind) = busy {
            return Err(conflict(
                "job_running",
                format!("a `{kind}` job is running on this machine; retry when it ends"),
            ));
        }
    }
    // A same-key retry (decision 3) re-issues only until the device joins.
    if m.identity_issued
        && !req.reenroll
        && t.device(&hostname(&m.instance_id))
            .await
            .map_err(|e| unavailable("Tailscale", &e))?
            .is_some()
    {
        return Err(conflict(
            "already_issued",
            "this machine's device joined the tailnet; a re-enrollment says reenroll",
        ));
    }
    let signed = ca
        .sign(&req.csr, &m.instance_id)
        .map_err(Problem::invalid)?;
    // Network calls first; no transaction is open while they run.
    b.ensure_role(&m.instance_id, &ca.ca_pem, None)
        .await
        .map_err(|e| unavailable("OpenBao", &e))?;
    b.ensure_volume_key(&m.instance_id)
        .await
        .map_err(|e| unavailable("OpenBao", &e))?;
    // Spec 019 decision 18: the archive recipient the runtime exports to (PS §8.4).
    b.ensure_archive_key(&m.instance_id)
        .await
        .map_err(|e| unavailable("OpenBao", &e))?;
    let tailscale_auth_key = t
        .auth_key(&tags(&m), &hostname(&m.instance_id))
        .await
        .map_err(|e| unavailable("Tailscale", &e))?;
    let mut conn = svc.pool.acquire().await.map_err(|e| Service::db(&e))?;
    let mut tx = sqlx::Connection::begin(&mut *conn)
        .await
        .map_err(|e| Service::db(&e))?;
    let done = sqlx::query(
        "UPDATE p_provisioner.machines
            SET identity_issued = true, identity_serial = $2, identity_expires_at = $3,
                identity_issued_at = now(), identity_idem_key = $4,
                ready_at = CASE WHEN $5 THEN NULL ELSE ready_at END, updated_at = now()
          WHERE machine_id = $1 AND caller = $6 AND state = 'running'
            AND (identity_issued = false OR (identity_idem_key = $4 AND ready_at IS NULL) OR $5)",
    )
    .bind(&m.machine_id)
    .bind(&signed.serial)
    .bind(signed.not_after)
    .bind(key)
    .bind(req.reenroll)
    .bind(caller)
    .execute(&mut *tx)
    .await
    .map_err(|e| Service::db(&e))?;
    if done.rows_affected() == 0 {
        return Err(conflict(
            "already_issued",
            "the machine changed while its identity was issued; retry",
        ));
    }
    // A re-issue replaces the earlier certificates of this machine.
    sqlx::query(
        "UPDATE p_provisioner.identity_certs SET revoked_at = now()
          WHERE machine_id = $1 AND revoked_at IS NULL",
    )
    .bind(&m.machine_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| Service::db(&e))?;
    insert_cert(&mut tx, &m, &signed, "issue").await?;
    mstore::event(
        &mut tx,
        "machine.identity_issued",
        &m,
        None,
        json!({ "serial": signed.serial, "expires_at": signed.not_after, "reenroll": req.reenroll }),
    )
    .await
    .map_err(|e| Service::db(&e))?;
    let entry = ever_one_audit::Entry::new(
        &ever_one_core::Principal::System,
        "provisioner.identity_issued",
    )
    .target(format!("{caller}/{}", m.machine_id))
    .data(
        json!({ "caller": caller, "machine_id": m.machine_id, "instance_id": m.instance_id,
                      "serial": signed.serial, "reenroll": req.reenroll, "boot_id": req.boot_id }),
    );
    ever_one_audit::record(&mut tx, &entry)
        .await
        .map_err(|_| Problem::internal())?;
    tx.commit().await.map_err(|e| Service::db(&e))?;
    drop(conn);
    watch_ready(svc.clone(), m.machine_id.clone());
    let s = &svc.settings.endpoints;
    Ok(IdentityMaterial {
        client_cert: signed.pem,
        ca_chain: ca.ca_pem.clone(),
        tailscale_auth_key,
        bao_role: format!("instance-{}", m.instance_id),
        volume: VolumeEncryption {
            encryption: if m.backend == "k8s" { "csi" } else { "luks" }.to_owned(),
            device_hint: (m.backend != "k8s").then(|| "/dev/sdb".to_owned()),
        },
        endpoints: MachineEndpoints {
            bao_edge: s.bao_edge.clone(),
            inference: s.inference.clone(),
            loki: s.loki.clone(),
        },
        telemetry: json!({}),
    })
}

async fn insert_cert(
    conn: &mut sqlx::PgConnection,
    m: &MachineRow,
    signed: &Signed,
    kind: &str,
) -> Result<(), Problem> {
    sqlx::query(
        "INSERT INTO p_provisioner.identity_certs (serial, machine_id, instance_id, caller, kind, not_after)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(&signed.serial)
    .bind(&m.machine_id)
    .bind(&m.instance_id)
    .bind(&m.caller)
    .bind(kind)
    .bind(signed.not_after)
    .execute(conn)
    .await
    .map(|_| ())
    .map_err(|e| Service::db(&e))
}

fn nonce_hash(nonce: &str) -> String {
    hex::encode(Sha256::digest(nonce.as_bytes()))
}

/// `POST /v1/machines/{id}:renew-identity` (decision 7).
#[allow(
    clippy::too_many_lines,
    reason = "the checks under the row lock, then the new certificate"
)]
pub(crate) async fn renew(svc: &Svc, caller: &str, id: &str, body: &Bytes) -> Response {
    let result = async {
        let req: RenewIdentityRequest = parse_body(body)?;
        if req.csr.len() > 16 * 1024 || req.current_serial.len() > 64 {
            return Err(Problem::invalid("the request is too large"));
        }
        let (ca, _, _) = parts(svc)?;
        let m = load(svc, caller, id).await?;
        let renewable = |state: MachineState, issued: bool| {
            if issued && state == MachineState::Running {
                Ok(())
            } else {
                Err(conflict(
                    "state",
                    "only a running machine holding an identity renews it",
                ))
            }
        };
        renewable(m.state, m.identity_issued)?;
        // Local work only: no network call while the transaction below holds the row.
        let signed = ca
            .sign(&req.csr, &m.instance_id)
            .map_err(Problem::invalid)?;
        let mut conn = svc.pool.acquire().await.map_err(|e| Service::db(&e))?;
        let mut tx = sqlx::Connection::begin(&mut *conn)
            .await
            .map_err(|e| Service::db(&e))?;
        // Under the machine row's lock: two renewals presenting one serial cannot both succeed.
        let locked: Option<(String, bool, Option<String>)> = sqlx::query_as(
            "SELECT state, identity_issued, rotate_nonce_hash FROM p_provisioner.machines
              WHERE machine_id = $1 AND caller = $2 FOR UPDATE",
        )
        .bind(&m.machine_id)
        .bind(caller)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| Service::db(&e))?;
        let Some((state, issued, pending)) = locked else {
            return Err(Problem::not_found(format!(
                "no machine `{id}` for this caller"
            )));
        };
        renewable(mstore::state_of(&state), issued)?;
        let live: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM p_provisioner.identity_certs
              WHERE serial = $1 AND machine_id = $2 AND revoked_at IS NULL AND not_after > now())",
        )
        .bind(&req.current_serial)
        .bind(&m.machine_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| Service::db(&e))?;
        if !live {
            return Err(conflict(
                "serial",
                "the current serial is not a live certificate of this machine",
            ));
        }
        if let Some(expected) = pending
            && req.rotate_nonce.as_deref().map(nonce_hash) != Some(expected)
        {
            return Err(conflict(
                "rotate_nonce",
                "a forced rotation is pending: the renewal must carry its nonce",
            ));
        }
        insert_cert(&mut tx, &m, &signed, "renew").await?;
        // The presented certificate (and any older one) is superseded: it cannot renew again.
        sqlx::query(
            "UPDATE p_provisioner.identity_certs SET revoked_at = now()
              WHERE machine_id = $1 AND revoked_at IS NULL AND serial <> $2",
        )
        .bind(&m.machine_id)
        .bind(&signed.serial)
        .execute(&mut *tx)
        .await
        .map_err(|e| Service::db(&e))?;
        sqlx::query(
            "UPDATE p_provisioner.machines SET identity_serial = $2, identity_expires_at = $3,
                    rotate_nonce_hash = NULL, updated_at = now() WHERE machine_id = $1",
        )
        .bind(&m.machine_id)
        .bind(&signed.serial)
        .bind(signed.not_after)
        .execute(&mut *tx)
        .await
        .map_err(|e| Service::db(&e))?;
        mstore::event(
            &mut tx,
            "machine.identity_renewed",
            &m,
            None,
            json!({ "serial": signed.serial, "expires_at": signed.not_after }),
        )
        .await
        .map_err(|e| Service::db(&e))?;
        tx.commit().await.map_err(|e| Service::db(&e))?;
        Ok(CertBundle {
            client_cert: signed.pem,
            ca_chain: ca.ca_pem.clone(),
        })
    }
    .await;
    match result {
        Ok(bundle) => json(StatusCode::OK, &bundle),
        Err(problem) => problem.into_response(),
    }
}

/// `POST /v1/machines/{id}:rotate-identity` (decision 7): a one-shot nonce, stored hashed.
pub(crate) async fn rotate(svc: &Svc, caller: &str, id: &str, body: &Bytes) -> Response {
    let result = async {
        let req: ReasonRequest = parse_body(if body.is_empty() { b"{\"reason\":\"rotation\"}" } else { body })?;
        let m = load(svc, caller, id).await?;
        if !m.identity_issued {
            return Err(conflict("state", "this machine holds no identity to rotate"));
        }
        let mut raw = [0u8; 24];
        rand::rng().fill_bytes(&mut raw);
        let nonce = hex::encode(raw);
        let mut conn = svc.pool.acquire().await.map_err(|e| Service::db(&e))?;
        let mut tx = sqlx::Connection::begin(&mut *conn).await.map_err(|e| Service::db(&e))?;
        sqlx::query("UPDATE p_provisioner.machines SET rotate_nonce_hash = $2, updated_at = now() WHERE machine_id = $1")
            .bind(&m.machine_id)
            .bind(nonce_hash(&nonce))
            .execute(&mut *tx)
            .await
            .map_err(|e| Service::db(&e))?;
        mstore::event(&mut tx, "machine.identity_rotation", &m, None, json!({ "reason": req.reason }))
            .await
            .map_err(|e| Service::db(&e))?;
        tx.commit().await.map_err(|e| Service::db(&e))?;
        Ok(RotateIdentityResponse { rotate_nonce: nonce })
    }
    .await;
    match result {
        Ok(r) => json(StatusCode::OK, &r),
        Err(problem) => problem.into_response(),
    }
}

/// `POST /v1/machines/{id}:revoke` (decision 7; IA §3.5): the identity-level kill switch.
pub(crate) async fn revoke(svc: &Svc, caller: &str, id: &str, body: &Bytes) -> Response {
    let result = async {
        let req: ReasonRequest = parse_body(body)?;
        let m = load(svc, caller, id).await?;
        if matches!(m.state, MachineState::Deleted | MachineState::Hibernated) {
            return Err(conflict("state", "this machine has no running identity"));
        }
        // The network first: isolation, then the device and the role.
        if let Some(provider_id) = &m.provider_server_id
            && let Ok(backend) = svc.backend_for(&m.target_id)
        {
            backend
                .isolate_network(
                    &MachineRef {
                        provider: jobs::kind_of(&m.backend),
                        provider_id: provider_id.clone(),
                        machine_id: m.machine_id.clone(),
                    },
                    NetworkMode::DenyAll,
                    ever_one_provisioner_api::IdempotencyKey::or_digest(&format!("{}.revoke", m.machine_id)),
                )
                .await
                .map_err(|e| e.problem(&m.backend, &m.target_id))?;
        }
        let mut conn = svc.pool.acquire().await.map_err(|e| Service::db(&e))?;
        // No new identity from here on (issuance needs `running`), then the device and the role.
        // A cleanup failure answers `503`: the revoke is retried.
        mstore::set_state(&mut conn, &m.machine_id, MachineState::Quarantined)
            .await
            .map_err(|e| Service::db(&e))?;
        if let Err(error) = forget(svc, &m).await {
            return Err(unavailable("the identity cleanup", &error));
        }
        let mut tx = sqlx::Connection::begin(&mut *conn).await.map_err(|e| Service::db(&e))?;
        sqlx::query("UPDATE p_provisioner.identity_certs SET revoked_at = now() WHERE machine_id = $1 AND revoked_at IS NULL")
            .bind(&m.machine_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| Service::db(&e))?;
        mstore::set_state(&mut tx, &m.machine_id, MachineState::Quarantined)
            .await
            .map_err(|e| Service::db(&e))?;
        let pjob = crate::mint("pjob");
        mstore::insert_job(
            &mut tx,
            &mstore::JobRow {
                pjob_id: pjob.clone(),
                caller: m.caller.clone(),
                tenant_id: m.tenant_id.clone(),
                kind: "machine.revoke".to_owned(),
                machine_id: Some(m.machine_id.clone()),
                state: "succeeded".to_owned(),
                steps: json!([{ "step": "revoke", "state": "done" }]),
                last_error: None,
            },
        )
        .await
        .map_err(|e| Service::db(&e))?;
        mstore::finish_job(&mut tx, &pjob, "succeeded", None)
            .await
            .map_err(|e| Service::db(&e))?;
        mstore::event(&mut tx, "machine.quarantined", &m, Some(&pjob), json!({ "reason": req.reason, "by": "revoke" }))
            .await
            .map_err(|e| Service::db(&e))?;
        tx.commit().await.map_err(|e| Service::db(&e))?;
        Ok(ever_one_platform_api::provisioner::JobAccepted {
            pjob_id: pjob,
            machine_id: m.machine_id.clone(),
            new_machine_id: None,
        })
    }
    .await;
    match result {
        Ok(accepted) => json(StatusCode::ACCEPTED, &accepted),
        Err(problem) => problem.into_response(),
    }
}

/// Deletes the machine's tailnet devices (the one recorded at `machine.ready`, and one that joined
/// under the instance's hostname since: an instance id is one caller's, decision 25) and its
/// OpenBao role (revoke, hibernate).
///
/// # Errors
/// What could not be deleted (the caller retries; nothing is half-forgotten silently).
pub(crate) async fn forget(svc: &Service, m: &MachineRow) -> Result<(), String> {
    let mut errors = Vec::new();
    if let Some(t) = &svc.identity.tailnet {
        let mut ids: Vec<String> = m.tailnet_device_id.iter().cloned().collect();
        match t.device(&hostname(&m.instance_id)).await {
            Ok(Some(d)) if !ids.contains(&d.id) => ids.push(d.id),
            Ok(_) => {}
            Err(error) => errors.push(format!("finding the tailnet device: {error}")),
        }
        for id in ids {
            if let Err(error) = t.delete_device(&id).await {
                errors.push(format!("deleting the tailnet device: {error}"));
            }
        }
    }
    if let Some(b) = &svc.identity.bao
        && let Err(error) = b.delete_role(&m.instance_id).await
    {
        errors.push(format!("deleting the OpenBao role: {error}"));
    }
    if errors.is_empty() {
        Ok(())
    } else {
        let error = errors.join("; ");
        tracing::warn!(machine = %m.machine_id, error, "provisioner: forgetting the identity");
        Err(error)
    }
}

/// Waits (≤ `ready_timeout_s`) for the device to join, then [`mark_ready`].
pub(crate) fn watch_ready(svc: Svc, machine_id: String) {
    tokio::spawn(async move {
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(svc.settings.ready_timeout_s);
        loop {
            if check_ready(&svc, &machine_id).await || tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(svc.settings.driver.poll()).await;
        }
    });
}

/// Whether the machine is (now) ready: identity issued and its device online with its tags.
pub(crate) async fn check_ready(svc: &Svc, machine_id: &str) -> bool {
    let Some(t) = svc.identity.tailnet.clone() else {
        return false;
    };
    let m = {
        let Ok(mut conn) = svc.pool.acquire().await else {
            return false;
        };
        match mstore::machine_any(&mut conn, machine_id).await {
            Ok(Some(m)) => m,
            _ => return true,
        }
    };
    if m.ready_at.is_some() || m.state != MachineState::Running || !m.identity_issued {
        return m.ready_at.is_some() || m.state != MachineState::Running;
    }
    let device = match t.device(&hostname(&m.instance_id)).await {
        Ok(Some(d)) if d.online => d,
        _ => return false,
    };
    let wanted = tags(&m);
    if device.tags.len() != wanted.len() || !wanted.iter().all(|w| device.tags.contains(w)) {
        tracing::warn!(machine = %m.machine_id, tags = ?device.tags, "provisioner: the device carries other tags than the instance's");
        return false;
    }
    mark_ready(svc, &m, &device).await;
    true
}

/// `machine.ready` (decision 6): records the device, binds the OpenBao role to its address, and
/// reports the batch's readiness.
pub(crate) async fn mark_ready(svc: &Svc, m: &MachineRow, device: &tailscale::Device) {
    if let (Some(b), Some(ca), Some(ip)) = (&svc.identity.bao, &svc.identity.ca, &device.ip)
        && let Err(error) = b
            .ensure_role(&m.instance_id, &ca.ca_pem, Some(&format!("{ip}/32")))
            .await
    {
        tracing::warn!(machine = %m.machine_id, error, "provisioner: binding the OpenBao role to the tailnet address");
    }
    let Ok(mut conn) = svc.pool.acquire().await else {
        return;
    };
    let Ok(mut tx) = sqlx::Connection::begin(&mut *conn).await else {
        return;
    };
    let fresh = sqlx::query(
        "UPDATE p_provisioner.machines SET ready_at = now(), tailnet_device_id = $2, tailnet_ip = $3,
                tailnet_tags = $4, updated_at = now()
          WHERE machine_id = $1 AND ready_at IS NULL
            AND NOT EXISTS (SELECT 1 FROM p_provisioner.machines o
                             WHERE o.tailnet_device_id = $2 AND o.machine_id <> $1 AND o.state <> 'deleted')
          RETURNING machine_id",
    )
    .bind(&m.machine_id)
    .bind(&device.id)
    .bind(&device.ip)
    .bind(&device.tags)
    .fetch_optional(&mut *tx)
    .await;
    if !matches!(fresh, Ok(Some(_))) {
        return;
    }
    let ok = mstore::event(
        &mut tx,
        "machine.ready",
        m,
        None,
        json!({ "tailnet": { "device_id": device.id, "ip": device.ip, "tags": device.tags } }),
    )
    .await
    .is_ok();
    if ok && let Some(batch) = &m.batch_id {
        let _ = mstore::event(
            &mut tx,
            "batch.member_ready",
            m,
            None,
            json!({ "instance_id": m.instance_id, "machine_id": m.machine_id }),
        )
        .await;
        let _ = batch_progress(&mut tx, m, batch).await;
    }
    if let Err(error) = tx.commit().await {
        tracing::error!(%error, "provisioner: machine.ready");
    }
}

/// PS §7.10's batch outcome, once every member is ready or failed: `batch.ready`,
/// `batch.partial` or `batch.failed` (emitted once).
pub(crate) async fn batch_progress(
    conn: &mut sqlx::PgConnection,
    m: &MachineRow,
    batch: &str,
) -> sqlx::Result<()> {
    let row = sqlx::query(
        "SELECT count(*) FILTER (WHERE ready_at IS NOT NULL) AS ready,
                count(*) FILTER (WHERE ready_at IS NULL AND state IN ('failed', 'deleted')) AS failed,
                count(*) AS members
           FROM p_provisioner.machines WHERE batch_id = $1",
    )
    .bind(batch)
    .fetch_one(&mut *conn)
    .await?;
    let (ready, failed, members): (i64, i64, i64) = (
        row.try_get("ready")?,
        row.try_get("failed")?,
        row.try_get("members")?,
    );
    if ready + failed < members {
        return Ok(());
    }
    let kind = match (ready, failed) {
        (_, 0) => "batch.ready",
        (0, _) => "batch.failed",
        _ => "batch.partial",
    };
    let first = sqlx::query(
        "UPDATE p_provisioner.batches SET concluded_at = now() WHERE batch_id = $1 AND concluded_at IS NULL RETURNING batch_id",
    )
    .bind(batch)
    .fetch_optional(&mut *conn)
    .await?;
    if first.is_some() {
        mstore::event(
            conn,
            kind,
            m,
            None,
            json!({ "batch_id": batch, "ready": ready, "failed": failed }),
        )
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair};

    use super::InstanceCa;

    fn ca() -> InstanceCa {
        let mut params = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, "test instance CA");
        params.distinguished_name = dn;
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::DigitalSignature,
        ];
        let key = KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        InstanceCa::new(&cert.pem(), &key.serialize_pem(), 7).unwrap()
    }

    fn csr(cn: &str, san: &str) -> String {
        let key = KeyPair::generate().unwrap();
        let mut p = CertificateParams::new(vec![]).unwrap();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, cn);
        p.distinguished_name = dn;
        p.subject_alt_names = vec![rcgen::SanType::URI(
            rcgen::string::Ia5String::try_from(san).unwrap(),
        )];
        p.serialize_request(&key).unwrap().pem().unwrap()
    }

    /// A1-1: the certificate names only the bound instance, whatever the CSR asked, for ≤ 7 days.
    #[test]
    fn the_certificate_names_only_the_bound_instance() {
        let ca = ca();
        // The CSR asks for another instance: ours is what is signed.
        let signed = ca
            .sign(
                &csr("ins_other", "spiffe://one.ever.co/instance/other"),
                "ins-1",
            )
            .unwrap();
        let der = rustls_pemfile(&signed.pem);
        let (_, cert) = x509_parser::parse_x509_certificate(&der).unwrap();
        let sans: Vec<String> = cert
            .subject_alternative_name()
            .unwrap()
            .unwrap()
            .value
            .general_names
            .iter()
            .filter_map(|n| match n {
                x509_parser::extensions::GeneralName::URI(u) => Some((*u).to_owned()),
                _ => None,
            })
            .collect();
        assert_eq!(sans, vec!["spiffe://one.ever.co/instance/ins-1"]);
        let life = cert.validity().not_after.timestamp() - cert.validity().not_before.timestamp();
        assert!(life <= 7 * 86_400 + 300, "{life}");
        assert_eq!(signed.serial.len(), 32);
        assert!(
            ca.sign(
                "-----BEGIN CERTIFICATE REQUEST-----\nAAAA\n-----END CERTIFICATE REQUEST-----\n",
                "ins-1"
            )
            .is_err()
        );
    }

    fn rustls_pemfile(pem: &str) -> Vec<u8> {
        use base64::Engine as _;
        let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        base64::engine::general_purpose::STANDARD
            .decode(body)
            .unwrap()
    }
}
