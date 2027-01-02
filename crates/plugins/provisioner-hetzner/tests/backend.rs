//! The Hetzner backend against the Hetzner Cloud API double (spec 015 A4-1…A4-3): every implemented
//! method, the PS §3.4 errors and retries, PS §1 labels, PS §5.1 user-data, export-before-destroy.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::many_single_char_names,
    reason = "tests"
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use ever_one_plugin_provisioner_hetzner::{Factory, Retry, Settings};
use ever_one_provisioner_api::labels::{MachineLabels, hostname, key, volume_name};
use ever_one_provisioner_api::{
    BackendFactory, CreateMachine, DataVolume, DestroyReason, DestroyRequest, DestroyTarget,
    EgressAllowlist, IdempotencyKey, ImageFormat, ImageSelector, Isolation, LabelSelector,
    MachineRef, MachineState, NetworkMode, OpOutcome, Placement, ProviderKind, ProvisionError,
    Provisioner, ResizeTarget, RestoreRequest, SecretString, SizeClass, SnapshotRef, StopMode,
    TargetConfig, VolumeRef, cloudinit,
};
use ever_one_provisioner_mocks::{Fault, HcloudConfig, HcloudMock};
use serde_json::{Value, json};

const INSTANCE: &str = "ins_01JBX9W3R8Q2V6T4M1N0P5K7AZ";

fn fast() -> Settings {
    Settings {
        enabled: true,
        retry: Retry {
            attempts: 3,
            base_ms: 1,
            cap_ms: 5,
        },
        action_poll_ms: 1,
        action_timeout_s: 5,
        delete_timeout_s: 5,
    }
}

fn target(mock: &HcloudMock, env: &str) -> TargetConfig {
    TargetConfig {
        target_id: "hetzner-eu".into(),
        config: json!({ "api_url": mock.base_url, "env": env, "locations": ["fsn1", "nbg1"], "token_env": "ONE_TEST_UNSET_HETZNER" }),
        credentials: Some(json!({ "token": mock.token() })),
    }
}

async fn backend(env: &str) -> (HcloudMock, Arc<dyn Provisioner>, TargetConfig) {
    let mock = HcloudMock::spawn(HcloudConfig::default()).await.unwrap();
    let t = target(&mock, env);
    let b = Factory::new(fast()).for_target(&t).unwrap();
    (mock, b, t)
}

fn machine_labels(machine_id: &str) -> MachineLabels {
    MachineLabels {
        caller: "ever-ops".into(),
        env: "dev".into(),
        instance_id: INSTANCE.into(),
        machine_id: machine_id.into(),
        target_id: "hetzner-eu".into(),
        tenant_id: "tenant-1".into(),
        client_id: Some("client-1".into()),
        mode: "production".into(),
        managed: true,
        isolation: "vm".into(),
        image_version: Some("2026.10".into()),
        caller_labels: BTreeMap::from([("engagement".into(), Some("eng-1".into()))]),
    }
}

fn request(image: &str, machine_id: &str) -> CreateMachine {
    let token = SecretString::new("etie_test-token-not-a-secret".into());
    let enroll = cloudinit::enroll_toml(
        "https://ops-instance.ever.co",
        INSTANCE,
        &token,
        "production",
    )
    .unwrap();
    let m = machine_labels(machine_id);
    CreateMachine {
        machine_id: machine_id.into(),
        instance_id: INSTANCE.into(),
        hostname: hostname(INSTANCE),
        size: SizeClass::Standard.default_size(),
        image: ever_one_provisioner_api::ImageRef {
            version: "2026.10".into(),
            provider_image: image.into(),
        },
        placement: Placement {
            target: "hetzner-eu".into(),
            region: "eu-central".into(),
            locations: vec!["fsn1".into(), "nbg1".into()],
            spread_group: Some("pg-tenant1-client1".into()),
        },
        isolation: Isolation::Vm,
        egress: EgressAllowlist {
            version: 1,
            hosts: vec![],
            ports: vec![443, 80],
            signature: vec![],
        },
        user_data: cloudinit::user_data(&hostname(INSTANCE), &enroll).unwrap(),
        enroll_toml: enroll,
        labels: m.labels("agent-instance", None),
        data_volume: Some(DataVolume {
            name: volume_name(INSTANCE),
            size_gb: 80,
            labels: m.labels("agent-volume", None),
        }),
        volumes: vec![],
        start: true,
    }
}

fn key_(s: &str) -> IdempotencyKey {
    IdempotencyKey::new(s).unwrap()
}

async fn stable_image(b: &Arc<dyn Provisioner>) -> String {
    b.resolve_image(&ImageSelector {
        family: "ever-agent-base".into(),
        version: None,
        channel: "stable".into(),
        format: ImageFormat::HetznerSnapshot,
    })
    .await
    .unwrap()
    .provider_image
}

#[tokio::test]
async fn create_is_ps_3_5_and_idempotent() {
    let (mock, b, _) = backend("dev").await;
    let image = stable_image(&b).await;
    let m = b
        .create(request(&image, "mch_1"), key_("pjob_1.create_machine"))
        .await
        .unwrap();
    assert_eq!(m.status.state, MachineState::Running);
    assert_eq!(m.r#ref.provider, ProviderKind::Hetzner);
    assert!(
        m.ipv4.is_some() && m.status.protection,
        "delete protection on (PS §3.2)"
    );
    let servers = mock.servers();
    assert_eq!(servers.len(), 1);
    let s = &servers[0];
    assert_eq!(s["name"], "ag-m1n0p5k7az");
    assert_eq!(s["labels"][key("role")], "agent-instance");
    assert_eq!(s["labels"][key("tenant")], "tenant-1");
    assert_eq!(s["labels"][key("idem")].as_str().unwrap().len(), 26);
    assert_eq!(s["protection"], json!({ "delete": true, "rebuild": true }));
    assert!(
        s["user_data"]
            .as_str()
            .unwrap()
            .contains("token = \"etie_test-token-not-a-secret\"")
    );
    assert_eq!(
        s["ssh_keys"],
        json!(["ever-agent-nologin"]),
        "the sentinel key: no root password (PS §3.5)"
    );
    let fws = mock.firewalls();
    let default = fws
        .iter()
        .find(|f| f["name"] == "ever-agent-default")
        .unwrap();
    assert_eq!(
        s["public_net"]["firewalls"],
        json!([{ "id": default["id"], "status": "applied" }])
    );
    assert!(
        default["rules"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["direction"] == "out"),
        "no inbound rule"
    );
    let vols = mock.volumes();
    assert_eq!(vols.len(), 1);
    assert_eq!(
        (
            vols[0]["name"].as_str(),
            vols[0]["size"].as_u64(),
            vols[0]["format"].clone()
        ),
        (Some("agv-m1n0p5k7az"), Some(80), Value::Null)
    );
    assert_eq!(vols[0]["server"], s["id"]);
    assert_eq!(vols[0]["protection"]["delete"], true);
    assert_eq!(mock.placement_groups()[0]["servers"], json!([s["id"]]));
    // The same key again: the idem label finds the server; nothing new is created.
    let again = b
        .create(request(&image, "mch_1"), key_("pjob_1.create_machine"))
        .await
        .unwrap();
    assert_eq!(again.r#ref.provider_id, m.r#ref.provider_id);
    assert_eq!(mock.servers().len(), 1);
    assert_eq!(mock.volumes().len(), 1);
}

#[tokio::test]
async fn power_wait_status_and_network_modes() {
    let (mock, b, _) = backend("dev").await;
    let image = stable_image(&b).await;
    let m = b
        .create(request(&image, "mch_2"), key_("pjob_2.create"))
        .await
        .unwrap()
        .r#ref;
    let h = b
        .stop(
            &m,
            StopMode::Graceful {
                timeout: Duration::from_secs(90),
            },
            key_("pjob_2.stop"),
        )
        .await
        .unwrap();
    assert_eq!(
        b.wait(&h, Duration::from_mins(1)).await.unwrap(),
        OpOutcome::Succeeded
    );
    assert_eq!(b.status(&m).await.unwrap().state, MachineState::Off);
    let h = b
        .stop(&m, StopMode::Force, key_("pjob_2.stop2"))
        .await
        .unwrap();
    assert_eq!(h.provider_op_id, "noop", "already off");
    let h = b.start(&m, key_("pjob_2.start")).await.unwrap();
    b.wait(&h, Duration::from_mins(1)).await.unwrap();
    assert_eq!(b.status(&m).await.unwrap().state, MachineState::Running);
    b.isolate_network(&m, NetworkMode::DenyAll, key_("pjob_2.deny"))
        .await
        .unwrap();
    let deny = mock
        .firewalls()
        .into_iter()
        .find(|f| f["name"] == "ever-agent-denyall")
        .unwrap();
    assert_eq!(
        mock.servers()[0]["public_net"]["firewalls"],
        json!([{ "id": deny["id"], "status": "applied" }])
    );
    assert!(
        !deny["rules"].as_array().unwrap().is_empty(),
        "an empty Hetzner firewall would allow all outbound"
    );
    b.isolate_network(&m, NetworkMode::Quarantine, key_("pjob_2.q"))
        .await
        .unwrap();
    b.isolate_network(
        &m,
        NetworkMode::Allowlisted(EgressAllowlist {
            version: 2,
            hosts: vec![],
            ports: vec![443],
            signature: vec![],
        }),
        key_("pjob_2.allow"),
    )
    .await
    .unwrap();
    let default = mock
        .firewalls()
        .into_iter()
        .find(|f| f["name"] == "ever-agent-default")
        .unwrap();
    assert_eq!(
        mock.servers()[0]["public_net"]["firewalls"],
        json!([{ "id": default["id"], "status": "applied" }])
    );
    let gone = MachineRef {
        provider: ProviderKind::Hetzner,
        provider_id: "999999".into(),
        machine_id: "mch_x".into(),
    };
    assert_eq!(b.status(&gone).await.unwrap().state, MachineState::Missing);
}

#[tokio::test]
async fn destroy_follows_export_before_destroy_and_confirms_absence() {
    let (mock, b, _) = backend("prod").await;
    let image = stable_image(&b).await;
    let m = b
        .create(request(&image, "mch_3"), key_("pjob_3.create"))
        .await
        .unwrap()
        .r#ref;
    let before = mock.requests().len();
    let refused = b
        .destroy(
            DestroyRequest {
                target: DestroyTarget::Machine(m.clone()),
                reason: DestroyReason::Offboarding,
                approval_ids: vec!["a".into(), "b".into()],
                export_ref: None,
            },
            key_("pjob_3.destroy"),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.protected_reason(), Some("export_not_verified"));
    let one = b
        .destroy(
            DestroyRequest {
                target: DestroyTarget::Machine(m.clone()),
                reason: DestroyReason::Offboarding,
                approval_ids: vec!["a".into()],
                export_ref: Some("exp_1".into()),
            },
            key_("pjob_3.destroy2"),
        )
        .await
        .unwrap_err();
    assert_eq!(one.protected_reason(), Some("second_approval_required"));
    assert_eq!(
        mock.requests().len(),
        before,
        "a refused destroy calls nothing"
    );
    // A machine that never held a workspace goes without an export (PS §7.8 destroy_now).
    let r = b
        .destroy(
            DestroyRequest {
                target: DestroyTarget::Machine(m.clone()),
                reason: DestroyReason::ProvisionFailed,
                approval_ids: vec![],
                export_ref: None,
            },
            key_("pjob_3.destroy3"),
        )
        .await
        .unwrap();
    assert!(r.provider_confirmed_absent);
    assert_eq!(mock.servers(), Vec::<serde_json::Value>::new());
    let vol = mock.volumes()[0]["id"].as_u64().unwrap().to_string();
    let r = b
        .destroy(
            DestroyRequest {
                target: DestroyTarget::Volume(VolumeRef {
                    provider_id: vol,
                    name: String::new(),
                }),
                reason: DestroyReason::ProvisionFailed,
                approval_ids: vec![],
                export_ref: None,
            },
            key_("pjob_3.vol"),
        )
        .await
        .unwrap();
    assert!(r.provider_confirmed_absent && mock.volumes().is_empty());
    let again = b
        .destroy(
            DestroyRequest {
                target: DestroyTarget::Machine(m),
                reason: DestroyReason::ProvisionFailed,
                approval_ids: vec![],
                export_ref: None,
            },
            key_("pjob_3.destroy4"),
        )
        .await
        .unwrap();
    assert!(again.provider_confirmed_absent, "already absent is Ok");
}

#[tokio::test]
async fn images_resolve_by_channel_and_never_pending() {
    let (_mock, b, _) = backend("dev").await;
    let sel = |version: Option<&str>, channel: &str| ImageSelector {
        family: "ever-agent-base".into(),
        version: version.map(str::to_owned),
        channel: channel.into(),
        format: ImageFormat::HetznerSnapshot,
    };
    assert_eq!(
        b.resolve_image(&sel(None, "stable")).await.unwrap().version,
        "2026.10"
    );
    assert_eq!(
        b.resolve_image(&sel(None, "canary")).await.unwrap().version,
        "2026.11",
        "the newest canary with a runtime"
    );
    assert!(
        matches!(
            b.resolve_image(&sel(Some("2026.12"), "canary")).await,
            Err(ProvisionError::ImageNotFound(_))
        ),
        "runtime=pending never resolves"
    );
    let wrong = ImageSelector {
        format: ImageFormat::Oci,
        ..sel(None, "stable")
    };
    assert!(matches!(
        b.resolve_image(&wrong).await,
        Err(ProvisionError::InvalidRequest(_))
    ));
}

#[tokio::test]
async fn capacity_price_verify_and_find_by_labels() {
    let (_mock, b, t) = backend("dev").await;
    let placement = Placement {
        target: "hetzner-eu".into(),
        region: String::new(),
        locations: vec!["fsn1".into(), "ash".into()],
        spread_group: None,
    };
    let c = b
        .capacity(&placement, &SizeClass::Heavy.default_size())
        .await
        .unwrap();
    assert_eq!(c.location_ok, vec!["fsn1"], "ccx23 is not offered in ash");
    assert!(c.size_available);
    assert_eq!((c.project_used, c.project_limit), (0, 50));
    let p = b
        .price(
            &SizeClass::Standard.default_size(),
            &placement,
            Isolation::Vm,
        )
        .await
        .unwrap();
    assert_eq!(p.eur_per_hour_running.to_string(), "0.0242");
    assert_eq!(
        p.eur_per_hour_stopped, p.eur_per_hour_running,
        "A5: a stopped server is billed in full"
    );
    assert_eq!(p.eur_per_month_ipv4.to_string(), "0.5000");
    let report = b.verify(&t).await.unwrap();
    assert!(report.ok, "{report:?}");
    assert_eq!(report.isolation_modes, vec![Isolation::Vm]);
    assert!(
        report
            .checks
            .iter()
            .any(|c| c.check == "token_read_write" && c.ok)
    );
    let image = stable_image(&b).await;
    b.create(request(&image, "mch_4"), key_("pjob_4.create"))
        .await
        .unwrap();
    let found = b
        .find_by_labels(&LabelSelector(BTreeMap::from([(
            key("instance"),
            "01JBX9W3R8Q2V6T4M1N0P5K7AZ".into(),
        )])))
        .await
        .unwrap();
    let kinds: Vec<&str> = found.iter().map(|r| r.kind.as_str()).collect();
    assert_eq!(kinds, vec!["server", "volume"]);
}

#[tokio::test]
async fn errors_retry_fall_back_and_map() {
    let (mock, b, _) = backend("dev").await;
    let image = stable_image(&b).await;
    mock.inject(Fault::on("/datacenters", 429, "rate_limit_exceeded", 1).retry_after(0));
    mock.inject(Fault::on("/v1/servers", 412, "resource_unavailable", 1).method("POST"));
    let m = b
        .create(request(&image, "mch_5"), key_("pjob_5.create"))
        .await
        .unwrap();
    assert_eq!(
        m.status.location, "nbg1",
        "capacity in fsn1 failed: the next location of the residency"
    );
    assert_eq!(
        mock.volumes().len(),
        1,
        "the first location's volume was dropped"
    );
    mock.inject(Fault::on("/v1/servers", 403, "resource_limit_exceeded", 1).method("POST"));
    let mut r = request(&image, "mch_6");
    r.hostname = "ag-other00001".into();
    r.data_volume.as_mut().unwrap().name = "agv-other00001".into();
    assert!(matches!(
        b.create(r, key_("pjob_6.create")).await,
        Err(ProvisionError::QuotaExceeded { .. })
    ));
    mock.inject(Fault::on("/v1/locations", 503, "unavailable", 5));
    let empty = Placement {
        target: String::new(),
        region: String::new(),
        locations: vec![],
        spread_group: None,
    };
    assert!(
        b.capacity(&empty, &SizeClass::Small.default_size())
            .await
            .is_ok(),
        "capacity does not read /locations"
    );
}

#[tokio::test]
async fn resize_snapshot_restore_and_missing_token() {
    let (mock, b, t) = backend("dev").await;
    let image = stable_image(&b).await;
    let m = b
        .create(request(&image, "mch_7"), key_("pjob_7.create"))
        .await
        .unwrap()
        .r#ref;
    let busy = b
        .resize(
            ResizeTarget::Machine {
                machine: m.clone(),
                size: SizeClass::Heavy.default_size(),
            },
            key_("pjob_7.r"),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(busy, ProvisionError::Conflict(_)),
        "resize needs the server off"
    );
    let vol = mock.volumes()[0]["id"].as_u64().unwrap().to_string();
    let v = VolumeRef {
        provider_id: vol,
        name: String::new(),
    };
    assert!(matches!(
        b.resize(
            ResizeTarget::Volume {
                volume: v.clone(),
                size_gb: 40
            },
            key_("pjob_7.v")
        )
        .await,
        Err(ProvisionError::InvalidRequest(_))
    ));
    let h = b
        .resize(
            ResizeTarget::Volume {
                volume: v,
                size_gb: 100,
            },
            key_("pjob_7.v2"),
        )
        .await
        .unwrap();
    b.wait(&h, Duration::from_mins(1)).await.unwrap();
    assert_eq!(mock.volumes()[0]["size"], 100);
    let snap = b
        .snapshot(
            &m,
            ever_one_provisioner_api::SnapshotRequest {
                kind: ever_one_provisioner_api::SnapshotKind::Forensic,
                description: "incident".into(),
                labels: BTreeMap::new(),
            },
            key_("pjob_7.s"),
        )
        .await
        .unwrap();
    assert!(
        mock.images()
            .iter()
            .any(
                |i| i["id"].as_u64().unwrap().to_string() == snap.r#ref.provider_id
                    && i["labels"][key("role")] == "agent-forensic"
            )
    );
    let inplace = RestoreRequest::InPlace {
        machine: m,
        snapshot: SnapshotRef {
            provider_id: snap.r#ref.provider_id,
        },
    };
    assert!(matches!(
        b.restore(inplace, key_("pjob_7.x")).await,
        Err(ProvisionError::Unsupported(_))
    ));
    let no_token = TargetConfig {
        credentials: None,
        ..t
    };
    let b2 = Factory::new(fast()).for_target(&no_token).unwrap();
    assert!(!b2.verify(&no_token).await.unwrap().ok);
    assert!(matches!(
        b2.capacity(
            &Placement {
                target: String::new(),
                region: String::new(),
                locations: vec!["fsn1".into()],
                spread_group: None
            },
            &SizeClass::Small.default_size()
        )
        .await,
        Err(ProvisionError::Unauthorized)
    ));
}

/// Firewalls made by hand are reconciled (an empty Hetzner firewall allows all outbound),
/// adopted servers get their protection, and destroy refuses what this provisioner did not create.
#[tokio::test]
#[allow(clippy::too_many_lines, reason = "one scenario, step by step")]
async fn reconcile_adopts_and_refuses_foreign_resources() {
    let (mock, b, _) = backend("dev").await;
    let client = reqwest::Client::new();
    let post = |path: String, body: Value| {
        client
            .post(format!("{}{path}", mock.base_url))
            .bearer_auth(mock.token())
            .json(&body)
            .send()
    };
    // An operator followed an old text: `ever-agent-denyall` with no rules, applied to nothing.
    post(
        "/firewalls".into(),
        json!({ "name": "ever-agent-denyall", "rules": [] }),
    )
    .await
    .unwrap();
    let image = stable_image(&b).await;
    let m = b
        .create(request(&image, "mch_r1"), key_("pjob_r1.create"))
        .await
        .unwrap()
        .r#ref;
    b.isolate_network(&m, NetworkMode::DenyAll, key_("pjob_r1.deny"))
        .await
        .unwrap();
    let deny = mock
        .firewalls()
        .into_iter()
        .find(|f| f["name"] == "ever-agent-denyall")
        .unwrap();
    assert!(
        !deny["rules"].as_array().unwrap().is_empty(),
        "reconciled to the deny-all rule"
    );
    assert_eq!(deny["applied_to"].as_array().unwrap().len(), 1);
    // Adopt: an earlier attempt left the server without protection; the retry restores it.
    let id = m.provider_id.parse::<u64>().unwrap();
    post(
        format!("/servers/{id}/actions/change_protection"),
        json!({ "delete": false, "rebuild": false }),
    )
    .await
    .unwrap();
    b.create(request(&image, "mch_r1"), key_("pjob_r1.create"))
        .await
        .unwrap();
    assert_eq!(
        mock.servers()[0]["protection"],
        json!({ "delete": true, "rebuild": true })
    );
    // The same key for another machine is a caller bug.
    let mismatch = b
        .create(request(&image, "mch_other"), key_("pjob_r1.create"))
        .await
        .unwrap_err();
    assert!(
        matches!(mismatch, ProvisionError::IdempotencyMismatch(_)),
        "{mismatch:?}"
    );
    // A server this provisioner did not create is never destroyed, not even as ProvisionFailed.
    let foreign = post(
        "/servers".into(),
        json!({ "name": "someone-else", "server_type": "cx22", "image": "ubuntu-26.04" }),
    )
    .await
    .unwrap()
    .json::<Value>()
    .await
    .unwrap();
    let fid = foreign["server"]["id"].as_u64().unwrap().to_string();
    let destroy = |target: DestroyTarget| DestroyRequest {
        target,
        reason: DestroyReason::ProvisionFailed,
        approval_ids: vec![],
        export_ref: None,
    };
    let r = b
        .destroy(
            destroy(DestroyTarget::Machine(MachineRef {
                provider: ProviderKind::Hetzner,
                provider_id: fid,
                machine_id: "mch_r1".into(),
            })),
            key_("pjob_r1.foreign"),
        )
        .await
        .unwrap_err();
    assert_eq!(r.protected_reason(), Some("delete_protection"));
    // Another machine's server is refused too, and so is the base image.
    let other = b
        .destroy(
            destroy(DestroyTarget::Machine(MachineRef {
                provider: ProviderKind::Hetzner,
                provider_id: m.provider_id.clone(),
                machine_id: "mch_someone".into(),
            })),
            key_("pjob_r1.other"),
        )
        .await
        .unwrap_err();
    assert_eq!(other.protected_reason(), Some("delete_protection"));
    let img = b
        .destroy(
            destroy(DestroyTarget::Snapshot(SnapshotRef {
                provider_id: image.clone(),
            })),
            key_("pjob_r1.img"),
        )
        .await
        .unwrap_err();
    assert_eq!(img.protected_reason(), Some("delete_protection"));
    assert_eq!(mock.servers().len(), 2, "nothing was deleted");
    // find_by_labels never returns the project's other resources.
    let all = b.find_by_labels(&LabelSelector::default()).await.unwrap();
    assert!(
        all.iter()
            .all(|r| r.labels.get(&key("managed-by")).map(String::as_str)
                == Some("ever-one-provisioner"))
    );
}

/// Machines of one tenant and client share a spread placement group, and the provisioner creates
/// them concurrently: two creates that both find no group race to create it, and the loser must
/// not fail with `uniqueness_error`. Every create succeeds, and they all land in the one group.
#[tokio::test]
async fn concurrent_creates_share_one_placement_group() {
    let (mock, b, _) = backend("dev").await;
    let image = stable_image(&b).await;
    let creates: Vec<_> = (1..=5)
        .map(|n| {
            let b = Arc::clone(&b);
            let mut req = request(&image, &format!("mch_race{n}"));
            let instance = format!("{INSTANCE}r{n}");
            req.instance_id.clone_from(&instance);
            req.hostname = hostname(&instance);
            if let Some(volume) = req.data_volume.as_mut() {
                volume.name = volume_name(&instance);
            }
            tokio::spawn(async move {
                b.create(req, key_(&format!("pjob_race{n}.create_machine")))
                    .await
            })
        })
        .collect();
    for create in creates {
        let result = create.await.unwrap();
        assert!(result.is_ok(), "{result:?}");
    }
    let groups = mock.placement_groups();
    assert_eq!(groups.len(), 1, "{groups:?}");
}
