//! Named volumes take what the `volume` resource they stand for says (spec 034 / H13 decisions 2
//! and 4).
//!
//! A release fills each named volume's `volume_id`: the resource's own id for a `volume`
//! resource's volume, the named resource's id for a consumer's reference. A reference also takes
//! that volume's settings (size, class, access, per-replica, encryption, IO limits), so the target
//! and its placement rules see the volume as it is, under the consumer's own name for it. An app's
//! inline volume (no `resource`, from before H13) is left as it is. A reference to a volume that
//! is not live in the environment is refused: it would otherwise name other data. So is one to a
//! volume placed on another target than the consumer (decision 4): its data lives
//! there only, and the consumer's target would make a new, empty volume of the same name.

use std::collections::BTreeMap;

use ever_one_core::OneError;
use ever_one_deploy_api::workload::{VolumeKind, Workload};
use ever_one_resources_api::kinds::{EnvCtx, NoReferences, ResourceKinds};
use ever_one_resources_api::schema::Problem;
use serde_json::Value;

/// The kind whose resources are volumes.
pub(crate) const VOLUME_KIND: &str = "volume";

/// The live `volume` resources of an environment, by name: their id, spec and placement.
pub(crate) type Volumes = BTreeMap<String, (String, Value, Option<Value>)>;

/// Why a consumer placed on `target` cannot mount its volume `name`, the `volume` resource
/// `resource` placed as `placement`; `None` when it can. A volume's data lives on the target it
/// is placed on (decision 4, A-H13-11); one not placed yet lives nowhere yet.
pub(crate) fn elsewhere(
    name: &str,
    resource: &str,
    placement: Option<&Value>,
    target: &str,
) -> Option<String> {
    let lives = placement?.get("target")?.as_str()?;
    (lives != target).then(|| {
        format!(
            "volume `{name}` is the volume `{resource}`, whose data lives on target `{lives}`: a \
             consumer runs where its volume lives, so place it on `{lives}`, not `{target}`"
        )
    })
}

/// Fills `workload`'s named volumes (see the module); the problems of references that do not
/// resolve, and of those to a volume on another target than `placed_on`, the consumer's.
pub(crate) fn resolve(
    workload: &mut Workload,
    own: (&str, &str),
    placed_on: Option<&str>,
    volumes: &Volumes,
    kinds: &ResourceKinds,
    cx: &EnvCtx<'_>,
) -> Vec<Problem> {
    let (own_id, own_kind) = own;
    let mut problems = Vec::new();
    for (i, volume) in workload.volumes.iter_mut().enumerate() {
        if volume.kind != VolumeKind::Named {
            continue;
        }
        let Some(name) = volume.resource.clone() else {
            if own_kind == VOLUME_KIND {
                volume.volume_id = Some(own_id.to_owned());
            }
            continue;
        };
        let Some((id, spec, placement)) = volumes.get(&name) else {
            problems.push(Problem::new(
                format!("/volumes/{i}/resource"),
                format!("there is no volume `{name}` in this environment"),
            ));
            continue;
        };
        if let Some(why) =
            placed_on.and_then(|on| elsewhere(&volume.name, &name, placement.as_ref(), on))
        {
            problems.push(Problem::new(format!("/volumes/{i}/resource"), why));
            continue;
        }
        let at = EnvCtx {
            resource: &name,
            // Another resource's place: not this one's namespace (spec 035 / H14).
            cluster_namespace: None,
            ..*cx
        };
        match kinds.compile(VOLUME_KIND, spec, &at, &NoReferences) {
            Some(Ok(compiled)) if !compiled.volumes.is_empty() => {
                volume.take_settings(id, &compiled.volumes[0]);
            }
            // A volume whose own spec does not compile now still names its data.
            _ => volume.volume_id = Some(id.clone()),
        }
    }
    problems
}

/// [`resolve`], with the references that do not resolve as the release's refusal.
///
/// # Errors
/// `spec-does-not-compile`, naming each reference.
pub(crate) fn resolve_or_refuse(
    workload: &mut Workload,
    own: (&str, &str),
    placed_on: Option<&str>,
    volumes: &Volumes,
    kinds: &ResourceKinds,
    cx: &EnvCtx<'_>,
) -> Result<(), OneError> {
    let problems = resolve(workload, own, placed_on, volumes, kinds, cx);
    if problems.is_empty() {
        return Ok(());
    }
    Err(OneError::invalid(format!(
        "spec-does-not-compile: {}",
        problems
            .iter()
            .map(|p| format!("{}: {}", p.pointer, p.message))
            .collect::<Vec<_>>()
            .join("; ")
    )))
}

#[cfg(test)]
mod tests {
    use ever_one_core::WorkspaceId;
    use ever_one_deploy_api::volume_target::VolumeAccess;
    use ever_one_deploy_api::workload::WorkloadVolume;
    use ever_one_resources_api::model::EnvironmentKind;
    use serde_json::json;

    use super::*;

    fn kinds() -> ResourceKinds {
        let kinds = ResourceKinds::new();
        crate::kinds::register_baseline(&kinds).unwrap();
        kinds
    }

    fn cx() -> EnvCtx<'static> {
        EnvCtx {
            workspace: WorkspaceId::new(),
            project_id: "prj_1",
            environment: "production",
            environment_kind: EnvironmentKind::Production,
            resource: "web",
            cluster_namespace: None,
        }
    }

    #[test]
    fn references_take_the_volume_id_and_settings_and_inline_volumes_stay() {
        let mut workload = Workload::empty();
        workload
            .volumes
            .push(WorkloadVolume::named("data", Some("db-data".into()), None));
        workload
            .volumes
            .push(WorkloadVolume::named("cache", None, Some(64)));
        let volumes: Volumes = [(
            "db-data".to_owned(),
            ("res_vol".to_owned(), json!({ "size_mib": 4096 }), None),
        )]
        .into();
        let problems = resolve(
            &mut workload,
            ("res_web", "app"),
            Some("tgt_a"),
            &volumes,
            &kinds(),
            &cx(),
        );
        assert_eq!(problems, Vec::new());
        assert_eq!(workload.volumes[0].volume_id.as_deref(), Some("res_vol"));
        assert_eq!(workload.volumes[0].size_mib, Some(4096));
        assert_eq!(
            workload.volumes[0].name, "data",
            "the consumer's name stays"
        );
        // Control: an app's inline volume is not anyone else's.
        assert_eq!(workload.volumes[1].volume_id, None);
        assert_eq!(
            workload.volumes[1].data_name("res_web").as_deref(),
            Some("ever-res_web-cache")
        );
    }

    #[test]
    fn a_volume_resource_names_its_own_data_and_a_missing_reference_is_refused() {
        let mut own = Workload::empty();
        own.volumes
            .push(WorkloadVolume::named("db-data", None, None));
        assert_eq!(
            resolve(
                &mut own,
                ("res_vol", VOLUME_KIND),
                Some("tgt_a"),
                &Volumes::new(),
                &kinds(),
                &cx()
            ),
            Vec::<ever_one_resources_api::schema::Problem>::new()
        );
        assert_eq!(
            own.volumes[0].data_name("res_vol").as_deref(),
            Some("ever-res_vol")
        );

        let mut consumer = Workload::empty();
        consumer
            .volumes
            .push(WorkloadVolume::named("data", Some("gone".into()), None));
        let problems = resolve(
            &mut consumer,
            ("res_web", "app"),
            None,
            &Volumes::new(),
            &kinds(),
            &cx(),
        );
        assert_eq!(problems[0].pointer, "/volumes/0/resource");
        assert_eq!(consumer.volumes[0].volume_id, None);
    }

    /// With the `volumes` plugin's kind registered, a reference takes the access mode too.
    #[test]
    fn the_real_kinds_settings_travel() {
        let kinds = ResourceKinds::new();
        kinds
            .register(
                ever_one_resources_api::KindRegistration::new(
                    VOLUME_KIND,
                    r#"{ "type": "object" }"#,
                    |_spec, cx, _refs| {
                        let mut v = WorkloadVolume::named(cx.resource, None, Some(1024));
                        v.access = Some(VolumeAccess::Exclusive);
                        let mut w = Workload::empty();
                        w.volumes.push(v);
                        Ok(w)
                    },
                )
                .data_bearing(),
            )
            .unwrap();
        let mut consumer = Workload::empty();
        consumer
            .volumes
            .push(WorkloadVolume::named("data", Some("db-data".into()), None));
        let volumes: Volumes = [(
            "db-data".to_owned(),
            ("res_vol".to_owned(), json!({}), None),
        )]
        .into();
        resolve(
            &mut consumer,
            ("res_web", "app"),
            None,
            &volumes,
            &kinds,
            &cx(),
        );
        assert_eq!(consumer.volumes[0].access, Some(VolumeAccess::Exclusive));
    }

    /// Decision 4 / A-H13-11: a consumer runs where its volume lives. A reference to
    /// a volume placed on another target is refused, naming both; the same target, a volume not
    /// placed yet, and a consumer not placed yet pass (the controls).
    #[test]
    fn a_consumer_runs_where_its_volume_lives() {
        let consumer = || {
            let mut w = Workload::empty();
            w.volumes
                .push(WorkloadVolume::named("data", Some("db-data".into()), None));
            w
        };
        let on = |target: Option<&str>| -> Volumes {
            [(
                "db-data".to_owned(),
                (
                    "res_vol".to_owned(),
                    json!({}),
                    target.map(|t| json!({ "target": t })),
                ),
            )]
            .into()
        };
        let mut w = consumer();
        let problems = resolve(
            &mut w,
            ("res_web", "app"),
            Some("tgt_b"),
            &on(Some("tgt_a")),
            &kinds(),
            &cx(),
        );
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].pointer, "/volumes/0/resource");
        assert!(
            problems[0].message.contains("lives on target `tgt_a`")
                && problems[0].message.contains("not `tgt_b`"),
            "{problems:?}"
        );
        assert_eq!(
            w.volumes[0].volume_id, None,
            "nothing is named on the wrong target"
        );
        for (placed_on, lives) in [
            (Some("tgt_a"), Some("tgt_a")),
            (Some("tgt_b"), None),
            (None, Some("tgt_a")),
        ] {
            let mut w = consumer();
            let problems = resolve(
                &mut w,
                ("res_web", "app"),
                placed_on,
                &on(lives),
                &kinds(),
                &cx(),
            );
            assert!(problems.is_empty(), "{placed_on:?} {lives:?}: {problems:?}");
            assert_eq!(w.volumes[0].volume_id.as_deref(), Some("res_vol"));
        }
    }
}
