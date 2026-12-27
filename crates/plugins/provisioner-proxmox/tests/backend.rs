//! The Proxmox backend against the Proxmox VE API double (spec 015 A4-1…A4-4): clone → config → start →
//! guest-agent enrollment, the pool boundary, network modes, export-before-destroy, the pinned TLS.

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

use ever_one_plugin_provisioner_proxmox::{Factory, Retry, Settings};
use ever_one_provisioner_api::cloudinit::ENROLL_TOML_PATH;
use ever_one_provisioner_api::labels::{MachineLabels, hostname, key, volume_name};
use ever_one_provisioner_api::{
    BackendFactory, CreateMachine, DataVolume, DestroyReason, DestroyRequest, DestroyTarget,
    EgressAllowlist, EnrollmentDelivery, IdempotencyKey, ImageFormat, ImageSelector, Isolation,
    LabelSelector, MachineRef, MachineState, NetworkMode, OpOutcome, Placement, ProvisionError,
    Provisioner, ResizeTarget, RestoreRequest, SecretString, SizeClass, SnapshotKind,
    SnapshotRequest, StopMode, TargetConfig, VolumeRef, cloudinit,
};
use ever_one_provisioner_mocks::{PveConfig, PveMock};
use serde_json::json;

const INSTANCE: &str = "ins_01JBX9W3R8Q2V6T4M1N0P5K7AZ";

fn fast() -> Settings {
    Settings {
        enabled: true,
        retry: Retry {
            attempts: 3,
            base_ms: 1,
            cap_ms: 5,
        },
        task_poll_ms: 1,
        task_timeout_s: 60,
        delete_timeout_s: 60,
    }
}

fn target(mock: &PveMock, fingerprint: &str, env: &str) -> TargetConfig {
    TargetConfig {
        target_id: "proxmox-1".into(),
        config: json!({ "api_url": mock.base_url, "env": env, "agent_timeout_s": 60,
            "cost_model": { "kind": "rate_card", "rate_card": { "eur_per_vcpu_hour": "0.001", "eur_per_gb_ram_hour": "0.0002", "eur_per_gb_disk_month": "0.02" } } }),
        credentials: Some(
            json!({ "token_id": mock.token_id(), "token_secret": mock.token_secret(), "tls_fingerprint": fingerprint }),
        ),
    }
}

async fn backend(env: &str) -> (PveMock, Arc<dyn Provisioner>, TargetConfig) {
    let mock = PveMock::spawn(PveConfig::default()).await.unwrap();
    let t = target(&mock, &mock.fingerprint.clone(), env);
    let b = Factory::new(fast()).for_target(&t).unwrap();
    (mock, b, t)
}

fn key_(s: &str) -> IdempotencyKey {
    IdempotencyKey::new(s).unwrap()
}

fn request(image: &str) -> CreateMachine {
    let token = SecretString::new("etie_pve-token-not-a-secret".into());
    let enroll =
        cloudinit::enroll_toml("https://ops-instance.ever.co", INSTANCE, &token, "trial").unwrap();
    let m = MachineLabels {
        caller: "ever-ops".into(),
        env: "dev".into(),
        instance_id: INSTANCE.into(),
        machine_id: "mch_9".into(),
        target_id: "proxmox-1".into(),
        tenant_id: "tenant-1".into(),
        client_id: Some("client-1".into()),
        mode: "trial".into(),
        managed: true,
        isolation: "vm".into(),
        image_version: Some("2026.10".into()),
        caller_labels: BTreeMap::from([("engagement".into(), Some("eng-1".into()))]),
    };
    CreateMachine {
        machine_id: "mch_9".into(),
        instance_id: INSTANCE.into(),
        hostname: hostname(INSTANCE),
        size: SizeClass::Standard.default_size(),
        image: ever_one_provisioner_api::ImageRef {
            version: "2026.10".into(),
            provider_image: image.into(),
        },
        placement: Placement {
            target: "proxmox-1".into(),
            region: "homelab".into(),
            locations: vec!["pve".into()],
            spread_group: None,
        },
        isolation: Isolation::Vm,
        egress: EgressAllowlist {
            version: 1,
            hosts: vec![],
            ports: vec![443],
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

async fn stable(b: &Arc<dyn Provisioner>) -> String {
    b.resolve_image(&ImageSelector {
        family: "ever-agent-base".into(),
        version: None,
        channel: "stable".into(),
        format: ImageFormat::ProxmoxTemplate,
    })
    .await
    .unwrap()
    .provider_image
}

#[tokio::test]
async fn create_clones_configures_starts_and_enrolls_through_the_guest_agent() {
    let (mock, b, _) = backend("dev").await;
    let image = stable(&b).await;
    assert_eq!(image, "6901");
    let m = b
        .create(request(&image), key_("pjob_9.create_machine"))
        .await
        .unwrap();
    assert_eq!(
        m.r#ref.provider_id, "7000",
        "the first free VMID of the range"
    );
    assert_eq!(m.status.state, MachineState::Running);
    assert!(m.status.protection);
    let c = mock.config_of(7000).unwrap();
    assert_eq!((c["cores"].as_str(), c["memory"].as_str()), ("4", "8192"));
    assert_eq!(c["net0"], "virtio,bridge=evagnt0,firewall=1");
    assert_eq!(c["ipconfig0"], "ip=dhcp");
    assert!(
        c["smbios1"].starts_with("base64=1,serial="),
        "the enrollment binding (IA §3.1)"
    );
    let tags: Vec<&str> = c["tags"].split(';').collect();
    for t in [
        "ever-agent",
        "env-dev",
        "ins-m1n0p5k7az",
        "tgt-proxmox-1",
        "img-2026-10",
    ] {
        assert!(tags.contains(&t), "{t} in {tags:?}");
    }
    assert!(tags.iter().any(|t| t.starts_with("idem-")));
    assert!(c["description"].starts_with("ever-agent:{"));
    assert!(
        c["scsi1"].starts_with("ceph-vm:vm-7000-disk-1"),
        "the data disk: {}",
        c["scsi1"]
    );
    let (opts, rules) = mock.firewall_of(7000).unwrap();
    assert_eq!(
        (
            opts["enable"].clone(),
            opts["policy_in"].clone(),
            opts["policy_out"].clone()
        ),
        (json!(1), json!("DROP"), json!("DROP"))
    );
    assert_eq!(rules[0]["action"], "ever-agent");
    let files = mock.agent_files(7000);
    assert!(
        files[ENROLL_TOML_PATH].contains("token = \"etie_pve-token-not-a-secret\""),
        "PS §5.3 delivery"
    );
    // Idempotent: the idem tag finds the VM.
    let again = b
        .create(request(&image), key_("pjob_9.create_machine"))
        .await
        .unwrap();
    assert_eq!(again.r#ref.provider_id, "7000");
    assert_eq!(
        mock.vmids()
            .iter()
            .filter(|v| (7000..8000).contains(*v))
            .count(),
        1
    );
}

#[tokio::test]
async fn power_network_rejoin_and_destroy() {
    let (mock, b, _) = backend("prod").await;
    let image = stable(&b).await;
    let m = b
        .create(request(&image), key_("pjob_10.create"))
        .await
        .unwrap()
        .r#ref;
    let h = b
        .stop(
            &m,
            StopMode::Graceful {
                timeout: Duration::from_secs(90),
            },
            key_("pjob_10.stop"),
        )
        .await
        .unwrap();
    assert_eq!(
        b.wait(&h, Duration::from_mins(1)).await.unwrap(),
        OpOutcome::Succeeded
    );
    assert_eq!(b.status(&m).await.unwrap().state, MachineState::Off);
    let h = b.start(&m, key_("pjob_10.start")).await.unwrap();
    b.wait(&h, Duration::from_mins(1)).await.unwrap();
    b.isolate_network(&m, NetworkMode::DenyAll, key_("pjob_10.deny"))
        .await
        .unwrap();
    assert!(
        mock.firewall_of(7000).unwrap().1.is_empty(),
        "deny-all: no group, DROP both ways"
    );
    b.isolate_network(
        &m,
        NetworkMode::Allowlisted(EgressAllowlist {
            version: 2,
            hosts: vec![],
            ports: vec![443],
            signature: vec![],
        }),
        key_("pjob_10.allow"),
    )
    .await
    .unwrap();
    assert_eq!(mock.firewall_of(7000).unwrap().1.len(), 1);
    let fresh = SecretString::new("etie_rejoin".into());
    let toml =
        cloudinit::enroll_toml("https://ops-instance.ever.co", INSTANCE, &fresh, "trial").unwrap();
    b.deliver_enrollment(
        &m,
        EnrollmentDelivery {
            instance_id: INSTANCE.into(),
            token: fresh,
            expires_at: time::OffsetDateTime::now_utc(),
            enroll_toml: toml,
        },
        key_("pjob_10.rejoin"),
    )
    .await
    .unwrap();
    assert!(mock.agent_files(7000)[ENROLL_TOML_PATH].contains("etie_rejoin"));
    let refused = b
        .destroy(
            DestroyRequest {
                target: DestroyTarget::Machine(m.clone()),
                reason: DestroyReason::Trial,
                approval_ids: vec!["a".into(), "b".into()],
                export_ref: None,
            },
            key_("pjob_10.d"),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.protected_reason(), Some("export_not_verified"));
    let r = b
        .destroy(
            DestroyRequest {
                target: DestroyTarget::Machine(m.clone()),
                reason: DestroyReason::ProvisionFailed,
                approval_ids: vec![],
                export_ref: None,
            },
            key_("pjob_10.d2"),
        )
        .await
        .unwrap();
    assert!(r.provider_confirmed_absent);
    assert!(mock.status_of(7000).is_none());
    assert_eq!(b.status(&m).await.unwrap().state, MachineState::Missing);
}

#[tokio::test]
async fn images_capacity_price_verify_and_labels() {
    let (_mock, b, t) = backend("dev").await;
    let sel = |v: Option<&str>, c: &str| ImageSelector {
        family: "ever-agent-base".into(),
        version: v.map(str::to_owned),
        channel: c.into(),
        format: ImageFormat::ProxmoxTemplate,
    };
    assert_eq!(
        b.resolve_image(&sel(None, "canary")).await.unwrap().version,
        "2026.11"
    );
    assert!(
        matches!(
            b.resolve_image(&sel(Some("2026.12"), "canary")).await,
            Err(ProvisionError::ImageNotFound(_))
        ),
        "runtime-pending never resolves"
    );
    let placement = Placement {
        target: "proxmox-1".into(),
        region: String::new(),
        locations: vec![],
        spread_group: None,
    };
    let c = b
        .capacity(&placement, &SizeClass::Heavy.default_size())
        .await
        .unwrap();
    assert_eq!(c.location_ok.len(), 3);
    assert_eq!((c.project_used, c.project_limit), (0, 6));
    let p = b
        .price(
            &SizeClass::Standard.default_size(),
            &placement,
            Isolation::Vm,
        )
        .await
        .unwrap();
    assert_eq!(
        p.eur_per_hour_running.to_string(),
        "0.0056",
        "4 × 0.001 + 8 × 0.0002"
    );
    let report = b.verify(&t).await.unwrap();
    let failed: Vec<&str> = report
        .checks
        .iter()
        .filter(|c| !c.ok)
        .map(|c| c.check.as_str())
        .collect();
    assert_eq!(
        failed,
        vec!["at10_no_host_network_reachability"],
        "every probe passes but AT-10, which is not run here"
    );
    assert!(!report.ok, "honest until AT-10 ran");
    assert!(
        report
            .checks
            .iter()
            .any(|c| c.check == "vm_outside_the_pool_is_refused" && c.ok)
    );
    let image = b
        .resolve_image(&sel(None, "stable"))
        .await
        .unwrap()
        .provider_image;
    b.create(request(&image), key_("pjob_11.create"))
        .await
        .unwrap();
    let found = b
        .find_by_labels(&LabelSelector(BTreeMap::from([(
            key("instance"),
            "01JBX9W3R8Q2V6T4M1N0P5K7AZ".into(),
        )])))
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].kind, "vm");
}

#[tokio::test]
async fn snapshots_resize_and_the_pinned_certificate() {
    let (mock, b, t) = backend("dev").await;
    let image = stable(&b).await;
    let m = b
        .create(request(&image), key_("pjob_12.create"))
        .await
        .unwrap()
        .r#ref;
    let snap = b
        .snapshot(
            &m,
            SnapshotRequest {
                kind: SnapshotKind::Forensic,
                description: "incident".into(),
                labels: BTreeMap::new(),
            },
            key_("pjob_12.s"),
        )
        .await
        .unwrap();
    assert!(snap.r#ref.provider_id.starts_with("7000@s-"));
    let back = b
        .restore(
            RestoreRequest::InPlace {
                machine: m.clone(),
                snapshot: snap.r#ref,
            },
            key_("pjob_12.r"),
        )
        .await
        .unwrap();
    assert_eq!(back.r#ref.provider_id, "7000");
    let disk = VolumeRef {
        provider_id: "7000:scsi1".into(),
        name: String::new(),
    };
    b.resize(
        ResizeTarget::Volume {
            volume: disk.clone(),
            size_gb: 120,
        },
        key_("pjob_12.v"),
    )
    .await
    .unwrap();
    assert!(mock.config_of(7000).unwrap()["scsi1"].contains("size=120G"));
    assert!(matches!(
        b.resize(
            ResizeTarget::Volume {
                volume: disk,
                size_gb: 10
            },
            key_("pjob_12.v2")
        )
        .await,
        Err(ProvisionError::InvalidRequest(_))
    ));
    // Another certificate than the pin: refused as a credential problem (502 target_unauthorized).
    let wrong = target(
        &mock,
        &"00:"
            .repeat(31)
            .chars()
            .chain("00".chars())
            .collect::<String>(),
        "dev",
    );
    let bad = Factory::new(fast()).for_target(&wrong).unwrap();
    assert!(matches!(
        bad.status(&m).await,
        Err(ProvisionError::Unauthorized)
    ));
    let no_pin = TargetConfig {
        credentials: Some(json!({ "token_id": "x", "token_secret": "y" })),
        ..t
    };
    assert!(
        Factory::new(fast()).for_target(&no_pin).is_err(),
        "a target without a fingerprint does not build"
    );
}

/// A VM cloned before a crash (no config, no firewall) is adopted and finished, not
/// duplicated; destroys refuse templates and unsafe disk slots; deny-all takes the NIC down.
#[tokio::test]
#[allow(clippy::too_many_lines, reason = "one scenario, step by step")]
async fn adopts_partial_clones_and_refuses_unsafe_destroys() {
    let (mock, b, _) = backend("dev").await;
    let image = stable(&b).await;
    let key = key_("pjob_r2.create_machine");
    let hash = ever_one_provisioner_api::labels::idem_label(&key);
    // Simulate a crash between clone and config: the VM exists with only the clone's idem marker.
    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .build()
        .unwrap();
    let auth = format!("PVEAPIToken={}={}", mock.token_id(), mock.token_secret());
    let r = client
        .post(format!("{}/nodes/node1/qemu/6901/clone", mock.base_url))
        .header("authorization", &auth)
        .json(
            &json!({ "newid": 7000, "name": hostname(INSTANCE), "pool": "ever-agents", "full": 1,
                       "description": format!("ever-agent-idem:{hash}") }),
        )
        .send()
        .await
        .unwrap();
    let upid = r.json::<serde_json::Value>().await.unwrap()["data"]
        .as_str()
        .unwrap()
        .to_owned();
    for _ in 0..20 {
        let status = client
            .get(format!("{}/nodes/node1/tasks/{upid}/status", mock.base_url))
            .header("authorization", &auth)
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap();
        if status["data"]["status"] == "stopped" {
            break;
        }
    }
    let m = b.create(request(&image), key).await.unwrap();
    assert_eq!(m.r#ref.provider_id, "7000", "adopted, not cloned again");
    assert_eq!(
        mock.vmids()
            .iter()
            .filter(|v| (7000..8000).contains(*v))
            .count(),
        1
    );
    let (opts, rules) = mock.firewall_of(7000).unwrap();
    assert_eq!(opts["enable"], json!(1), "the adopted VM got its firewall");
    assert_eq!(rules.len(), 1);
    assert_eq!(mock.config_of(7000).unwrap()["protection"], "1");
    let destroy = |target: DestroyTarget| DestroyRequest {
        target,
        reason: DestroyReason::ProvisionFailed,
        approval_ids: vec![],
        export_ref: None,
    };
    // Unsafe slots never reach a config delete list.
    for bad in ["7000:scsi0", "7000:scsi1,scsi0", "7000:protection"] {
        let e = b
            .destroy(
                destroy(DestroyTarget::Volume(VolumeRef {
                    provider_id: bad.into(),
                    name: String::new(),
                })),
                key_("pjob_r2.v"),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(e, ProvisionError::InvalidRequest(_)),
            "{bad}: {e:?}"
        );
    }
    // A template is never destroyed.
    let t = b
        .destroy(
            destroy(DestroyTarget::Machine(MachineRef {
                provider: ever_one_provisioner_api::ProviderKind::Proxmox,
                provider_id: "6901".into(),
                machine_id: "mch_9".into(),
            })),
            key_("pjob_r2.t"),
        )
        .await
        .unwrap_err();
    assert_eq!(t.protected_reason(), Some("delete_protection"));
    // DenyAll takes the NIC down; Allowlisted brings it back.
    b.isolate_network(&m.r#ref, NetworkMode::DenyAll, key_("pjob_r2.deny"))
        .await
        .unwrap();
    assert!(mock.config_of(7000).unwrap()["net0"].contains("link_down=1"));
    b.isolate_network(
        &m.r#ref,
        NetworkMode::Allowlisted(EgressAllowlist {
            version: 3,
            hosts: vec![],
            ports: vec![443],
            signature: vec![],
        }),
        key_("pjob_r2.allow"),
    )
    .await
    .unwrap();
    assert!(!mock.config_of(7000).unwrap()["net0"].contains("link_down"));
}
