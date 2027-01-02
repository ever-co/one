//! A database on a cluster runs through its engine's operator (spec 035 / H14 decision 11).
//!
//! On an attached cluster (a `kubernetes` target) a database whose driver renders operator
//! objects is refused at placement when the cluster does not run that operator (as its discovery
//! names it, `cloudnative-pg`), naming it: One never installs an operator on a cluster it does
//! not manage. A spec the cluster render refuses (a flavour the operator has no image of, a custom
//! image) is refused there too, by its pointer, on a cluster or a `GitOps` target. On a `GitOps`
//! target a database an operator runs is written as the operator's objects, its Secrets through the
//! target's secret store, except on a target that writes the fleet's
//! layout, whose databases join its shared cluster (`attach`). The
//! operator's version (decision 11 asks for 1.26 or later) waits for discovery to record versions
//! (H07).
//!
//! A database in `attach` mode (decision 12) joins the fleet's shared cluster, `pg`:
//! it is placed only on the platform's fleet target (a platform `GitOps` target that takes
//! placements only from staff, spec 028 decision 30) and only from the staff workspace that
//! attached it, and refused anywhere else with the reason.

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_database_engine_api::{DbSpec, Family, Mode};
use ever_one_deploy_api::workload_target::{TargetDirectory, TargetKind, TargetRow};
use ever_one_resources_api::schema::Problem;
use ever_one_resources_api::slots::{PlacementCheck, PlacementCheckRequest};

use crate::credentials::Place;

/// The check.
pub(crate) struct OperatorCheck {
    pub(crate) targets: TargetDirectory,
}

#[async_trait]
impl PlacementCheck for OperatorCheck {
    async fn check(&self, request: PlacementCheckRequest<'_>) -> Result<Vec<Problem>, OneError> {
        if request.kind != crate::kind::DATABASE.id {
            return Ok(Vec::new());
        }
        let Ok(spec) = serde_json::from_value::<DbSpec>(request.spec.clone()) else {
            return Ok(Vec::new());
        };
        let Some(driver) = crate::drivers().get(&spec.engine) else {
            return Ok(Vec::new());
        };
        if spec.mode == Mode::Attach {
            if let Some(refused) =
                attach_engine_refusal(&spec.engine, driver.cluster_operator(&spec.engine))
            {
                return Ok(vec![refused]);
            }
            let Some(target) = self.targets.resolve(&request.placement.target).await? else {
                return Ok(Vec::new());
            };
            return Ok(attach_refusals(
                &target,
                request.workspace,
                spec.attach_cluster.as_deref(),
            ));
        }
        let Some(target) = self.targets.resolve(&request.placement.target).await? else {
            return Ok(Vec::new());
        };
        if !matches!(target.kind, TargetKind::Kubernetes | TargetKind::Gitops) {
            return Ok(Vec::new());
        }
        // What the cluster render refuses, by its pointer. The names it renders do not matter
        // here, so the context is a stand-in's.
        let place = Place {
            workspace: request.workspace,
            project: "placement",
            environment: "check",
            resource: "check",
            cluster_namespace: None,
            backend: crate::credentials::backend_of(&spec),
        };
        let cx = ever_one_database_engine_api::DbCtx {
            family: Family::Kubernetes,
            ..crate::kind::context(&spec, place)
        };
        Ok(refusals(
            &target,
            &spec.engine,
            driver.cluster_operator(&spec.engine),
            driver.render_kubernetes(&spec, &cx).map(|_| ()),
        ))
    }
}

/// The cluster of the fleet's databases (spec 021's shared CNPG cluster, labelled
/// `ever.fleet-shared=true`): the one cluster the fleet target declares for `attach`.
const FLEET_SHARED_CLUSTER: &str = "pg";

/// Why a database of `engine` may not be in `attach` mode: the shared cluster is an operator's
/// (`CloudNativePG`), so attach is a logical database of an engine that runs through one.
fn attach_engine_refusal(engine: &str, operator: Option<&str>) -> Option<Problem> {
    operator.is_none().then(|| {
        Problem::new(
            "/mode",
            format!(
                "attach_refused: `attach` adds a logical database to the fleet's shared cluster `{FLEET_SHARED_CLUSTER}`, which an operator runs, and a `{engine}` database runs through none; use `dedicated`"
            ),
        )
    })
}

/// Why a database in `attach` mode may not be placed on `target` from `workspace`.
fn attach_refusals(
    target: &TargetRow,
    workspace: WorkspaceId,
    cluster: Option<&str>,
) -> Vec<Problem> {
    let refused =
        |pointer: &str, why: String| vec![Problem::new(pointer, format!("attach_refused: {why}"))];
    // The fleet target: a platform `GitOps` target that takes placements only from staff.
    if target.kind != TargetKind::Gitops || target.staff_scope().is_none() {
        return refused(
            "/placement/target",
            format!(
                "`attach` adds a database to the fleet's shared cluster `{FLEET_SHARED_CLUSTER}` through the platform's fleet target, and `{}` is not it; place a dedicated database here",
                target.name
            ),
        );
    }
    match target.staff_workspace() {
        None => {
            return refused(
                "/placement/target",
                format!(
                    "`{}` records no staff workspace, the only one whose databases join the fleet's shared cluster; attach the target again",
                    target.name
                ),
            );
        }
        Some(staff) if staff != workspace => {
            return refused(
                "/placement/target",
                format!(
                    "the fleet's shared cluster takes databases only from the staff workspace that attached `{}` (spec 035 decision 12)",
                    target.name
                ),
            );
        }
        Some(_) => {}
    }
    match cluster {
        Some(FLEET_SHARED_CLUSTER) => Vec::new(),
        other => refused(
            "/attach_cluster",
            format!(
                "`{}` declares one cluster to attach into, `{FLEET_SHARED_CLUSTER}`{}",
                target.name,
                other.map_or_default(|c| format!(", not `{c}`"))
            ),
        ),
    }
}

/// The refusals of a database of `engine` on `target`, given the operator its driver needs on a
/// cluster and what the cluster render answered.
fn refusals(
    target: &TargetRow,
    engine: &str,
    operator: Option<&str>,
    render: Result<(), Vec<ever_one_database_engine_api::Problem>>,
) -> Vec<Problem> {
    if !matches!(target.kind, TargetKind::Kubernetes | TargetKind::Gitops) {
        return Vec::new();
    }
    if target.kind == TargetKind::Kubernetes
        && let Some(operator) = operator
        && !target.capabilities.operators.iter().any(|o| o == operator)
    {
        return vec![Problem::new(
            "/placement/target",
            format!(
                "operator_missing: a `{engine}` database on a cluster runs through the `{operator}` operator, which `{}` does not run; install it there, or place the database on a node target",
                target.name
            ),
        )];
    }
    // What the render refuses (a flavour without an operator image) is the more precise cause.
    if let Err(problems) = render {
        return problems
            .into_iter()
            .map(|p| Problem::new(p.pointer, p.message))
            .collect();
    }
    // A `GitOps` target writes the operator's objects with their Secrets through its
    // store, except the fleet's, whose databases join its shared cluster.
    if target.fleet_layout()
        && let Some(operator) = operator
    {
        return vec![Problem::new(
            "/placement/target",
            format!(
                "operator_on_fleet: a `{engine}` database on a cluster runs through the `{operator}` operator, and `{}` writes the fleet's layout, whose databases join its shared cluster; use `mode: attach`, or place it on another `GitOps` target, an attached cluster or a node target",
                target.name
            ),
        )];
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use ever_one_core::WorkspaceId;
    use ever_one_database_engine_api::Problem as EngineProblem;
    use ever_one_deploy_api::workload_target::{
        STAFF_SCOPE_KEY, STAFF_WORKSPACE_KEY, TargetKind, TargetRow,
    };
    use serde_json::json;

    use super::{attach_engine_refusal, attach_refusals, refusals};

    fn cluster(kind: TargetKind, operators: &[&str]) -> TargetRow {
        let mut row = TargetRow::new("tgt_1", kind, "prod-cluster");
        row.capabilities.operators = operators.iter().map(|o| (*o).to_owned()).collect();
        row
    }

    /// On an attached cluster without the driver's operator a database is refused, naming the
    /// operator and the cluster; with it, it is placed; a render refusal (a flavour without an
    /// operator image) is the problem there: a `GitOps` target refuses a database an
    /// operator runs, naming the target, after what the render refuses; a node target and an
    /// engine without an operator are never refused here.
    #[test]
    fn a_cluster_without_the_operator_is_refused() {
        let ok = || Ok(());
        let missing = refusals(
            &cluster(TargetKind::Kubernetes, &["cert-manager"]),
            "postgres",
            Some("cloudnative-pg"),
            ok(),
        );
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].pointer, "/placement/target");
        assert!(
            missing[0].message.starts_with("operator_missing:"),
            "{missing:?}"
        );
        assert!(
            missing[0].message.contains("cloudnative-pg")
                && missing[0].message.contains("prod-cluster"),
            "{missing:?}"
        );
        assert_eq!(
            refusals(
                &cluster(TargetKind::Kubernetes, &["cloudnative-pg"]),
                "postgres",
                Some("cloudnative-pg"),
                ok()
            ),
            Vec::<ever_one_resources_api::schema::Problem>::new()
        );
        // A `GitOps` target writes the operator's objects, the fleet's excepted.
        assert_eq!(
            refusals(
                &cluster(TargetKind::Gitops, &[]),
                "postgres",
                Some("cloudnative-pg"),
                ok()
            ),
            Vec::<ever_one_resources_api::schema::Problem>::new()
        );
        let mut fleet = cluster(TargetKind::Gitops, &[]);
        fleet.config[ever_one_deploy_api::workload_target::LAYOUT_KEY] = json!("fleet-v1");
        let refused = refusals(&fleet, "postgres", Some("cloudnative-pg"), ok());
        assert_eq!(refused.len(), 1);
        assert!(
            refused[0].message.starts_with("operator_on_fleet:")
                && refused[0].message.contains("prod-cluster")
                && refused[0].message.contains("mode: attach"),
            "{refused:?}"
        );
        for kind in [TargetKind::Kubernetes, TargetKind::Gitops] {
            let flavour = refusals(
                &cluster(kind, &["cloudnative-pg"]),
                "postgres",
                Some("cloudnative-pg"),
                Err(vec![EngineProblem::new(
                    "/flavour",
                    "`timescale` runs on a node target",
                )]),
            );
            assert_eq!(flavour.len(), 1, "{kind:?}: {flavour:?}");
            assert_eq!(flavour[0].pointer, "/flavour", "{kind:?}");
        }
        assert!(
            refusals(&cluster(TargetKind::Gitops, &[]), "fake", None, ok()).is_empty(),
            "an engine without an operator"
        );
        assert_eq!(
            refusals(
                &cluster(TargetKind::Node, &[]),
                "postgres",
                Some("cloudnative-pg"),
                ok()
            ),
            Vec::<ever_one_resources_api::schema::Problem>::new()
        );
        assert_eq!(
            refusals(&cluster(TargetKind::Kubernetes, &[]), "fake", None, ok()),
            Vec::<ever_one_resources_api::schema::Problem>::new()
        );
    }

    /// A-H14-3: `attach` is placed only on the platform's fleet target, only from the staff
    /// workspace that attached it, and only into `pg`; a workspace's own `GitOps` or cluster
    /// target, a platform target without a staff scope, another workspace, a fleet target that
    /// records no staff workspace, and another cluster are each refused with the reason.
    #[test]
    fn attach_joins_the_fleets_shared_cluster_from_the_staff_workspace_only() {
        let staff = WorkspaceId::new();
        let customer = WorkspaceId::new();
        let mut fleet = TargetRow::new("tgt_fleet", TargetKind::Gitops, "fleet");
        fleet.config =
            json!({ STAFF_SCOPE_KEY: "admin:apps", STAFF_WORKSPACE_KEY: staff.to_string() });
        assert_eq!(
            attach_refusals(&fleet, staff, Some("pg")),
            Vec::<ever_one_resources_api::schema::Problem>::new()
        );

        let why = |problems: Vec<ever_one_resources_api::schema::Problem>| {
            assert_eq!(problems.len(), 1, "{problems:?}");
            assert!(
                problems[0].message.starts_with("attach_refused: "),
                "{problems:?}"
            );
            (problems[0].pointer.clone(), problems[0].message.clone())
        };
        let (at, message) = why(attach_refusals(&fleet, customer, Some("pg")));
        assert_eq!(at, "/placement/target");
        assert!(message.contains("staff workspace"), "{message}");
        let (at, message) = why(attach_refusals(&fleet, staff, Some("apps")));
        assert_eq!(at, "/attach_cluster");
        assert!(message.contains("not `apps`"), "{message}");
        assert_eq!(
            why(attach_refusals(&fleet, staff, None)).0,
            "/attach_cluster"
        );

        let mut legacy = fleet.clone();
        legacy.config = json!({ STAFF_SCOPE_KEY: "admin:apps" });
        assert!(
            why(attach_refusals(&legacy, staff, Some("pg")))
                .1
                .contains("attach the target again")
        );

        let mut own = fleet.clone();
        own.workspace = Some(staff);
        let mut unscoped = fleet.clone();
        unscoped.config = json!({ STAFF_WORKSPACE_KEY: staff.to_string() });
        for target in [
            own,
            unscoped,
            cluster(TargetKind::Kubernetes, &["cloudnative-pg"]),
            cluster(TargetKind::Node, &[]),
        ] {
            let (at, message) = why(attach_refusals(&target, staff, Some("pg")));
            assert_eq!(at, "/placement/target", "{target:?}");
            assert!(message.contains("fleet target"), "{message}");
        }
    }

    /// `attach` is a logical database in an operator's cluster: an engine that runs through no
    /// operator is refused at `/mode`, one that does is not.
    #[test]
    fn attach_needs_an_engine_an_operator_runs() {
        let refused = attach_engine_refusal("fake", None).expect("refused");
        assert_eq!(refused.pointer, "/mode");
        assert!(
            refused.message.starts_with("attach_refused: ") && refused.message.contains("`fake`"),
            "{refused:?}"
        );
        assert!(attach_engine_refusal("postgres", Some("cloudnative-pg")).is_none());
    }
}
