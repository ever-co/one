use std::collections::{BTreeMap, BTreeSet};

use ever_one_core::WorkspaceId;
use ever_one_metrics_api::{
    Agg, Aggregate, MatchOp, Matcher, MetricBatch, MetricSample, MetricsStore, Unlimited, catalogue,
};
use serde_json::json;
use time::{Duration, OffsetDateTime};

use super::{
    Definition, MAX_PANELS, Panel, PanelQuery, RenderAsk, Severity, Threshold, VARS, View, builtin,
    render,
};

#[test]
fn every_builtin_dashboard_checks_and_names_its_variables() {
    let ids: Vec<&str> = builtin().iter().map(|(id, _)| *id).collect();
    assert_eq!(
        ids,
        [
            "node", "resource", "database", "traffic", "fleet", "project"
        ]
    );
    for (id, d) in builtin() {
        d.check().unwrap_or_else(|e| panic!("{id}: {e}"));
        assert!(!d.panels.is_empty() && d.panels.len() <= MAX_PANELS, "{id}");
        let used: BTreeSet<&str> = d
            .panels
            .iter()
            .flat_map(|p| p.query.matchers.iter())
            .filter_map(|m| m.value.strip_prefix('$'))
            .collect();
        let declared: BTreeSet<&str> = d.vars.iter().map(String::as_str).collect();
        assert_eq!(
            used, declared,
            "{id}: the variables it uses are the ones it names"
        );
        for p in &d.panels {
            let def = catalogue::series(&p.query.series)
                .unwrap_or_else(|| panic!("{id}: {} is a catalogue series", p.query.series));
            for label in &p.query.group_by {
                assert!(
                    catalogue::SCOPE_LABELS.contains(&label.as_str())
                        || def.labels.contains(&label.as_str()),
                    "{id}: {} is grouped by `{label}`, which it does not have",
                    def.name
                );
            }
        }
    }
    // Generated from the catalogue: every node series is on the Node dashboard.
    let node = &builtin()[0].1;
    for def in catalogue::SERIES
        .iter()
        .filter(|s| s.name.starts_with("node_"))
    {
        assert!(
            node.panels.iter().any(|p| p.query.series == def.name),
            "{}",
            def.name
        );
    }
    let resource = &builtin()[1].1;
    let oom = resource
        .panels
        .iter()
        .find(|p| p.query.series == "proc_oom_kills_total")
        .unwrap();
    assert_eq!(
        (oom.view, oom.query.agg),
        (View::Bar, Agg::Max),
        "a counter"
    );
    let cpu = resource
        .panels
        .iter()
        .find(|p| p.query.series == "proc_cpu_percent")
        .unwrap();
    assert_eq!(cpu.query.group_by, ["process"]);
    assert_eq!(cpu.thresholds.len(), 2, "a percentage has its thresholds");
}

fn panel(series: &str, matchers: Vec<Matcher>) -> Panel {
    Panel {
        title: series.into(),
        query: PanelQuery {
            series: series.into(),
            agg: Agg::Avg,
            matchers,
            group_by: Vec::new(),
        },
        view: View::Line,
        thresholds: Vec::new(),
    }
}

fn dashboard(vars: &[&str], panels: Vec<Panel>) -> Definition {
    Definition {
        name: "Mine".into(),
        vars: vars.iter().map(|v| (*v).to_owned()).collect(),
        panels,
    }
}

#[test]
fn a_custom_dashboard_is_checked() {
    let fine = dashboard(
        &["resource"],
        vec![panel(
            "proc_cpu_percent",
            vec![Matcher::eq("resource", "$resource")],
        )],
    );
    assert_eq!(fine.check(), Ok(()));
    let app = dashboard(
        &[],
        vec![panel("app_jobs_queued", vec![Matcher::eq("queue", "mail")])],
    );
    assert_eq!(app.check(), Ok(()), "an app's own series and labels");
    let cases: Vec<(Definition, &str)> = vec![
        (dashboard(&[], Vec::new()), "1 to 30 panels"),
        (
            dashboard(
                &[],
                vec![panel("proc_cpu_percent", Vec::new()); MAX_PANELS + 1],
            ),
            "1 to 30 panels",
        ),
        (
            dashboard(&[], vec![panel("cpu_percent", Vec::new())]),
            "unknown-series",
        ),
        (
            dashboard(
                &[],
                vec![panel("proc_cpu_percent", vec![Matcher::eq("colour", "x")])],
            ),
            "unknown-label",
        ),
        (
            dashboard(
                &[],
                vec![panel(
                    "proc_cpu_percent",
                    vec![Matcher::eq("resource", "$resource")],
                )],
            ),
            "`$resource` has no value",
        ),
        (
            dashboard(&["region"], vec![panel("proc_pids", Vec::new())]),
            "not a variable",
        ),
        (
            dashboard(&["node", "node"], vec![panel("proc_pids", Vec::new())]),
            "twice",
        ),
    ];
    for (d, want) in cases {
        let why = d.check().unwrap_err();
        assert!(why.contains(want), "{want}: {why}");
    }
    let mut thresholds = fine.clone();
    thresholds.panels[0].thresholds = vec![Threshold {
        value: f64::NAN,
        severity: Severity::Warning,
    }];
    assert!(thresholds.check().unwrap_err().contains("finite"));
    let mut unnamed = fine;
    unnamed.name = "  ".into();
    assert!(unnamed.check().unwrap_err().contains("name"));
    assert_eq!(VARS, ["node", "resource", "project", "environment"]);
}

#[test]
fn a_dashboard_round_trips_as_json() {
    let (_, node) = builtin().remove(0);
    let text = serde_json::to_value(&node).unwrap();
    let back: Definition = serde_json::from_value(text.clone()).unwrap();
    assert_eq!(back, node);
    let mut extra = text;
    extra["colour"] = json!("blue");
    assert!(
        serde_json::from_value::<Definition>(extra).is_err(),
        "unknown fields refused"
    );
    let ne: Matcher =
        serde_json::from_value(json!({ "label": "process", "op": "ne", "value": "web" })).unwrap();
    assert_eq!(ne.op, MatchOp::Ne);
}

#[tokio::test]
async fn rendering_fills_the_variables_and_answers_each_panel() {
    let store = crate::test_store::Minutes::default();
    let ws = WorkspaceId::new();
    let now = OffsetDateTime::now_utc();
    let minute = ever_one_metrics_api::batch::minute_of(now - Duration::minutes(5));
    let sample = |resource: &str, v: f64| MetricSample {
        workspace: ws,
        name: "proc_cpu_percent".into(),
        labels: BTreeMap::from([
            ("resource".to_owned(), resource.to_owned()),
            ("process".to_owned(), "web".to_owned()),
        ]),
        value: Aggregate::one(v),
    };
    store
        .write(
            &MetricBatch {
                node: None,
                at: minute,
                samples: vec![sample("res_1", 40.0), sample("res_2", 90.0)],
            },
            &Unlimited,
        )
        .await
        .unwrap();
    let d = dashboard(
        &["resource"],
        vec![
            panel(
                "proc_cpu_percent",
                vec![Matcher::eq("resource", "$resource")],
            ),
            panel("proc_pids", vec![Matcher::eq("resource", "$resource")]),
        ],
    );
    let ask = RenderAsk {
        vars: BTreeMap::from([("resource".to_owned(), "res_1".to_owned())]),
        ..RenderAsk::default()
    };
    let panels = render(&store, ws, &d, &ask).await.unwrap();
    assert_eq!(panels.len(), 2);
    let series = panels[0]["result"]["series"].as_array().unwrap();
    assert_eq!(series.len(), 1, "{panels:?}");
    let values: Vec<f64> = series[0]["points"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["value"].as_f64())
        .collect();
    assert!(
        values.iter().all(|v| (v - 40.0).abs() < 1e-9),
        "res_1 only: {values:?}"
    );
    assert_eq!(
        panels[1]["result"]["series"].as_array().unwrap().as_slice(),
        [] as [serde_json::Value; 0]
    );
    // Without the variable, each panel says why; a bad value refuses the render.
    let none = render(&store, ws, &d, &RenderAsk::default()).await.unwrap();
    assert!(
        none.iter()
            .all(|p| p["error"].as_str().unwrap().contains("$resource"))
    );
    let bad = RenderAsk {
        vars: BTreeMap::from([("resource".to_owned(), "a\nb".to_owned())]),
        ..RenderAsk::default()
    };
    assert!(render(&store, ws, &d, &bad).await.is_err());
    // Another workspace sees nothing of it.
    let other = render(&store, WorkspaceId::new(), &d, &ask).await.unwrap();
    assert_eq!(
        other[0]["result"]["series"].as_array().unwrap().as_slice(),
        [] as [serde_json::Value; 0]
    );
    // A range wider than the store answers is the panel's error, not the render's.
    let wide = RenderAsk {
        from: Some(now - Duration::days(401)),
        ..ask
    };
    let panels = render(&store, ws, &d, &wide).await.unwrap();
    assert!(
        panels[0]["error"]
            .as_str()
            .unwrap()
            .contains("invalid-range")
    );
}
