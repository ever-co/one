//! One in-memory gateway behind every slot of this contract, for other crates' tests. It remembers
//! what it was told and answers what a test set.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use serde_json::{Map, Value};

use crate::apps::{AppPublisher, AppRef, AppRoute, AppState, GatewayApps, Published};
use crate::hosts::{
    Form, GatewayHost, GatewayHosts, GatewayWish, HostState, HostStep, PlanAction, PlanLine,
};
use crate::link::{
    Acks, AppProbe, AppProbes, GatewayControl, GatewayControls, GatewayLink, GatewayLinks,
    GatewayServices, ProbeCall, ProbeResult, Reported, ServiceReport, ServicesPart, ServicesSource,
};

/// The kind of target [`FakeGateway`] installs on.
pub const KIND: &str = "fake";

/// How many digests stay ready for the way back (decision 29).
const KEPT: usize = 3;

/// An in-memory gateway. Cloning shares it.
#[derive(Debug, Clone, Default)]
pub struct FakeGateway {
    state: Arc<Mutex<State>>,
}

#[derive(Debug, Default)]
struct State {
    version: u64,
    apps: BTreeMap<String, AppRoute>,
    told: BTreeMap<String, AppState>,
    next_published: Option<Published>,
    hosts: BTreeMap<String, HostState>,
    claims: Vec<[u8; 32]>,
    nudges: Vec<(String, u64)>,
    probes: Vec<ProbeCall>,
    probe_paths: Vec<String>,
    services: ServicesPart,
    reports: Vec<(String, ServiceReport)>,
    /// The control keys, by gateway and thumbprint.
    control_keys: BTreeMap<(String, String), Map<String, Value>>,
    /// The newest document of each gateway, with its version.
    offers: BTreeMap<String, (u64, Value)>,
    /// The parts of the documents, by gateway and digest.
    parts: BTreeMap<(String, String), Vec<u8>>,
    /// The reports that came over the link, by gateway and number.
    link_reports: BTreeMap<(String, u64), Value>,
}

fn key(app: &AppRef) -> String {
    format!("{}/{}/{}", app.workspace, app.app, app.environment)
}

impl FakeGateway {
    /// An empty gateway.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Puts this gateway behind every slot given. They have to be the root's copies, or copies of a
    /// plugin that provides them.
    ///
    /// # Errors
    /// A slot's refusal.
    pub fn install(
        &self,
        apps: &GatewayApps,
        hosts: &GatewayHosts,
        links: &GatewayLinks,
        probes: &AppProbes,
        services: &GatewayServices,
    ) -> Result<(), OneError> {
        apps.install(Arc::new(self.clone()))?;
        hosts.register(Arc::new(self.clone()))?;
        links.register(Arc::new(self.clone()))?;
        probes.install(Arc::new(self.clone()))?;
        services.install(Arc::new(self.clone()))
    }

    /// Puts this gateway behind the slot of the link's answers, the root's copy or a copy of a plugin
    /// that provides it.
    ///
    /// # Errors
    /// The slot's refusal.
    pub fn install_control(&self, controls: &GatewayControls) -> Result<(), OneError> {
        controls.install(Arc::new(self.clone()))
    }

    /// The control key of `gateway`, as the installation gave it: its thumbprint and its public JWK.
    pub fn give_control_key(&self, gateway: &str, key: &str, jwk: Map<String, Value>) {
        let at = (gateway.to_owned(), key.to_owned());
        self.lock().control_keys.insert(at, jwk);
    }

    /// The newest document of `gateway`, as it goes over the link, with its parts by digest.
    pub fn offer(&self, gateway: &str, version: u64, offer: Value, parts: &[(String, Vec<u8>)]) {
        let mut state = self.lock();
        state.offers.insert(gateway.to_owned(), (version, offer));
        for (digest, bytes) in parts {
            let at = (gateway.to_owned(), digest.clone());
            state.parts.insert(at, bytes.clone());
        }
    }

    /// The reports that came over the link: gateway, number, report, by gateway and number.
    #[must_use]
    pub fn link_reports(&self) -> Vec<(String, u64, Value)> {
        let state = self.lock();
        let reports = state.link_reports.iter();
        reports
            .map(|((gateway, number), report)| (gateway.clone(), *number, report.clone()))
            .collect()
    }

    /// What the next [`AppPublisher::publish`] answers instead of taking the app in.
    pub fn answer_next_publish(&self, answer: Published) {
        self.lock().next_published = Some(answer);
    }

    /// The paths a test call may name; any other is refused.
    pub fn allow_probes(&self, paths: &[&str]) {
        self.lock().probe_paths = paths.iter().map(|&path| path.to_owned()).collect();
    }

    /// What the services write into the document.
    pub fn set_services(&self, part: ServicesPart) {
        self.lock().services = part;
    }

    /// The route published for `app`.
    #[must_use]
    pub fn app(&self, app: &AppRef) -> Option<AppRoute> {
        self.lock().apps.get(&key(app)).cloned()
    }

    /// The state `app` was last said to be in.
    #[must_use]
    pub fn state_of(&self, app: &AppRef) -> Option<AppState> {
        self.lock().told.get(&key(app)).copied()
    }

    /// The hashes of the claim links, oldest first.
    #[must_use]
    pub fn claims(&self) -> Vec<[u8; 32]> {
        self.lock().claims.clone()
    }

    /// The gateways told of a newer document, with its version, oldest first.
    #[must_use]
    pub fn nudges(&self) -> Vec<(String, u64)> {
        self.lock().nudges.clone()
    }

    /// The test calls made, oldest first.
    #[must_use]
    pub fn probes(&self) -> Vec<ProbeCall> {
        self.lock().probes.clone()
    }

    /// The reports handed on, with their gateway, oldest first.
    #[must_use]
    pub fn reports(&self) -> Vec<(String, ServiceReport)> {
        self.lock().reports.clone()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl AppPublisher for FakeGateway {
    async fn publish(
        &self,
        route: &AppRoute,
        _approval: Option<&str>,
    ) -> Result<Published, OneError> {
        let mut state = self.lock();
        if let Some(answer) = state.next_published.take() {
            return Ok(answer);
        }
        state.version += 1;
        state.apps.insert(key(&route.app), route.clone());
        Ok(Published::Accepted {
            version: state.version,
        })
    }

    async fn withdraw(&self, app: &AppRef, _keep_days: u16) -> Result<(), OneError> {
        let mut state = self.lock();
        state.version += 1;
        state.apps.remove(&key(app));
        state.told.insert(key(app), AppState::Removed);
        Ok(())
    }

    async fn told(&self, app: &AppRef, state: AppState) -> Result<(), OneError> {
        self.lock().told.insert(key(app), state);
        Ok(())
    }
}

#[async_trait]
impl GatewayHost for FakeGateway {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn forms(&self) -> &'static [Form] {
        &[Form::Server]
    }

    async fn plan(&self, wish: &GatewayWish) -> Result<Vec<PlanLine>, OneError> {
        let there = self
            .lock()
            .hosts
            .get(&wish.gateway)
            .and_then(|host| host.serving.clone());
        Ok(vec![PlanLine {
            what: "the gateway".into(),
            action: match there {
                None => PlanAction::Create,
                Some(digest) if digest == wish.digest => PlanAction::Keep,
                Some(_) => PlanAction::Change,
            },
            note: None,
        }])
    }

    async fn apply(&self, wish: &GatewayWish, step: HostStep) -> Result<HostState, OneError> {
        let mut state = self.lock();
        let host = state.hosts.entry(wish.gateway.clone()).or_default();
        match step {
            HostStep::Resources => {}
            HostStep::Start => host.healthy = true,
            HostStep::Switch => {
                if host.serving.as_ref() != Some(&wish.digest)
                    && let Some(before) = host.serving.replace(wish.digest.clone())
                {
                    host.kept.retain(|digest| *digest != wish.digest);
                    host.kept.insert(0, before);
                    host.kept.truncate(KEPT);
                }
            }
            HostStep::Return => {
                if host.kept.is_empty() {
                    return Err(OneError::Conflict("no digest to go back to".into()));
                }
                host.serving = Some(host.kept.remove(0));
            }
            HostStep::Remove => *host = HostState::default(),
        }
        Ok(host.clone())
    }

    async fn look(&self, _workspace: WorkspaceId, gateway: &str) -> Result<HostState, OneError> {
        Ok(self.lock().hosts.get(gateway).cloned().unwrap_or_default())
    }

    async fn reset_first_admin(
        &self,
        _workspace: WorkspaceId,
        _gateway: &str,
        hash: [u8; 32],
    ) -> Result<(), OneError> {
        self.lock().claims.push(hash);
        Ok(())
    }
}

#[async_trait]
impl GatewayLink for FakeGateway {
    fn form(&self) -> Form {
        Form::Server
    }

    async fn nudge(&self, gateway: &str, version: u64) -> Result<(), OneError> {
        self.lock().nudges.push((gateway.to_owned(), version));
        Ok(())
    }
}

#[async_trait]
impl AppProbe for FakeGateway {
    async fn call(&self, probe: &ProbeCall) -> Result<ProbeResult, OneError> {
        let mut state = self.lock();
        state.probes.push(probe.clone());
        if !state.probe_paths.contains(&probe.path) {
            return Err(OneError::forbidden(
                "test_path_refused: the app's document does not name this path",
            ));
        }
        Ok(ProbeResult {
            status: if probe.signed_in { 200 } else { 401 },
            milliseconds: 1,
            body_sha256: "0".repeat(64),
        })
    }
}

#[async_trait]
impl ServicesSource for FakeGateway {
    async fn part(&self, _gateway: &str) -> Result<ServicesPart, OneError> {
        Ok(self.lock().services.clone())
    }

    async fn reported(&self, gateway: &str, report: &ServiceReport) -> Result<Acks, OneError> {
        self.lock()
            .reports
            .push((gateway.to_owned(), report.clone()));
        Ok(Acks {
            lists: report
                .lists
                .iter()
                .map(|(list, entries)| (list.clone(), entries.len() as u64))
                .collect(),
        })
    }
}

/// Answers at once: a test that wants One to hold the question sets no newer document and sees `None`.
#[async_trait]
impl GatewayControl for FakeGateway {
    async fn key(&self, gateway: &str, key: &str) -> Result<Option<Map<String, Value>>, OneError> {
        let at = (gateway.to_owned(), key.to_owned());
        Ok(self.lock().control_keys.get(&at).cloned())
    }

    async fn newer(
        &self,
        gateway: &str,
        after: u64,
        _hold: Duration,
    ) -> Result<Option<Value>, OneError> {
        let state = self.lock();
        let newer = state
            .offers
            .get(gateway)
            .filter(|(version, _)| *version > after);
        Ok(newer.map(|(_, offer)| offer.clone()))
    }

    async fn part(&self, gateway: &str, digest: &str) -> Result<Option<Vec<u8>>, OneError> {
        let at = (gateway.to_owned(), digest.to_owned());
        Ok(self.lock().parts.get(&at).cloned())
    }

    async fn probe(
        &self,
        gateway: &str,
        key: &str,
        _program: &str,
        _policy: u64,
    ) -> Result<bool, OneError> {
        Ok(self.key(gateway, key).await?.is_some())
    }

    async fn report(
        &self,
        gateway: &str,
        number: u64,
        report: &Value,
    ) -> Result<Reported, OneError> {
        let mut state = self.lock();
        let at = (gateway.to_owned(), number);
        if state.link_reports.contains_key(&at) {
            return Ok(Reported::Seen);
        }
        state.link_reports.insert(at, report.clone());
        Ok(Reported::Taken)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosts::{GatewayMode, Place};
    use crate::link::ProbeMethod;
    use crate::policy::{Access, AppSignIn, AppUpstream};
    use serde_json::json;

    fn notes() -> AppRef {
        AppRef {
            workspace: WorkspaceId::new(),
            app: "app_notes".into(),
            environment: "production".into(),
        }
    }

    fn route(app: &AppRef) -> AppRoute {
        AppRoute {
            app: app.clone(),
            target: "tgt_1".into(),
            resource: None,
            host: "notes.example.com".into(),
            upstream: AppUpstream::Inner("notes.inner.test".into()),
            access: Access::default(),
            rights: Vec::new(),
            sign_in: AppSignIn::default(),
            closed_paths: vec!["/events".into()],
            check_paths: vec!["/healthz".into()],
        }
    }

    fn wish(digest: &str) -> GatewayWish {
        GatewayWish {
            gateway: "gtw_1".into(),
            workspace: WorkspaceId::new(),
            target: "tgt_1".into(),
            home_host: "apps.example.com".into(),
            form: Form::Server,
            place: Place::Yours,
            mode: GatewayMode::Shadow,
            digest: digest.into(),
            policy_key: json!({ "kty": "EC" }),
        }
    }

    /// A-H67-45: without the plugin every slot says so, and an app has no services.
    #[tokio::test]
    async fn without_the_plugin_nothing_runs() {
        let missing = |error: Option<OneError>| match error {
            Some(OneError::NotConfigured(why)) => assert!(why.contains("app gateway"), "{why}"),
            other => panic!("{other:?}"),
        };
        missing(GatewayApps::new().get().err());
        missing(AppProbes::new().get().err());
        missing(GatewayControls::new().get().err());
        assert!(GatewayHosts::new().get(KIND).is_none());
        assert!(GatewayHosts::new().kinds().is_empty());
        assert!(GatewayLinks::new().get(Form::Server).is_none());
        let services = GatewayServices::new();
        assert_eq!(
            services.part("gtw_1").await.unwrap(),
            ServicesPart::default()
        );
        let report = ServiceReport {
            lists: [("usage".to_owned(), vec![json!(1)])].into(),
        };
        let acks = services.reported("gtw_1", &report).await.unwrap();
        assert!(acks.lists.is_empty(), "the gateway keeps what nobody took");
    }

    /// Only the plugin that provides a slot fills it.
    #[test]
    fn another_plugin_cannot_take_a_slot() {
        use ever_one_core::slot::SingleProvider as _;
        let fake = || Arc::new(FakeGateway::new());
        let apps = GatewayApps::new();
        assert!(apps.bound_to("other").unwrap().install(fake()).is_err());
        assert!(apps.get().is_err());
        let hosts = GatewayHosts::new();
        assert!(hosts.bound_to("other").unwrap().register(fake()).is_err());
        let node = hosts.bound_as_provider("target-node", &["node"]).unwrap();
        assert!(node.register(fake()).is_err(), "a kind of somebody else");
        assert!(hosts.kinds().is_empty());
        let links = GatewayLinks::new();
        assert!(links.bound_to("other").unwrap().register(fake()).is_err());
        let own = links
            .bound_as_provider("app-gateway", &["server", "worker"])
            .unwrap();
        own.register(fake()).unwrap();
        assert!(links.get(Form::Server).is_some());
        assert!(links.get(Form::Worker).is_none());
    }

    #[tokio::test]
    async fn the_fake_serves_every_slot() {
        let fake = FakeGateway::new();
        let apps = GatewayApps::new();
        let hosts = GatewayHosts::new();
        let links = GatewayLinks::new();
        let probes = AppProbes::new();
        let services = GatewayServices::new();
        fake.install(&apps, &hosts, &links, &probes, &services)
            .unwrap();

        let app = notes();
        let publisher = apps.get().unwrap();
        let wider = Published::Proposed {
            rights: "sha256:00".into(),
            wider: vec!["everybody may open it".into()],
        };
        fake.answer_next_publish(wider.clone());
        assert_eq!(publisher.publish(&route(&app), None).await.unwrap(), wider);
        assert!(fake.app(&app).is_none(), "a proposal changes nothing");
        assert_eq!(
            publisher
                .publish(&route(&app), Some("apr_1"))
                .await
                .unwrap(),
            Published::Accepted { version: 1 }
        );
        assert_eq!(fake.app(&app), Some(route(&app)));
        publisher.told(&app, AppState::Deploying).await.unwrap();
        assert_eq!(fake.state_of(&app), Some(AppState::Deploying));
        publisher.withdraw(&app, 30).await.unwrap();
        assert!(fake.app(&app).is_none());

        links
            .get(Form::Server)
            .unwrap()
            .nudge("gtw_1", 2)
            .await
            .unwrap();
        assert_eq!(fake.nudges(), [("gtw_1".to_owned(), 2)]);

        fake.allow_probes(&["/health"]);
        let mut call = ProbeCall {
            app,
            version: "rel_1".into(),
            path: "/health".into(),
            method: ProbeMethod::Get,
            signed_in: true,
        };
        let probe = probes.get().unwrap();
        assert_eq!(probe.call(&call).await.unwrap().status, 200);
        call.signed_in = false;
        assert_eq!(probe.call(&call).await.unwrap().status, 401);
        call.path = "/admin".into();
        let refused = probe.call(&call).await.unwrap_err().to_string();
        assert!(refused.contains("test_path_refused"), "{refused}");
        assert_eq!(fake.probes().len(), 3);

        let part = ServicesPart {
            limits: json!({ "ai": 5 }).as_object().unwrap().clone(),
            ..ServicesPart::default()
        };
        fake.set_services(part.clone());
        assert_eq!(services.part("gtw_1").await.unwrap(), part);
        let report = ServiceReport {
            lists: [("usage".to_owned(), vec![json!(1), json!(2)])].into(),
        };
        let acks = services.reported("gtw_1", &report).await.unwrap();
        assert_eq!(acks.lists["usage"], 2);
        assert_eq!(fake.reports().len(), 1);
    }

    /// Decision 29: three digests stay ready, and the way back is the one before.
    #[tokio::test]
    async fn an_update_keeps_the_way_back() {
        let hosts = GatewayHosts::new();
        hosts.register(Arc::new(FakeGateway::new())).unwrap();
        let host = hosts.get(KIND).unwrap();
        assert_eq!(
            host.plan(&wish("sha256:1")).await.unwrap()[0].action,
            PlanAction::Create
        );
        for digest in ["sha256:1", "sha256:2", "sha256:3", "sha256:4", "sha256:5"] {
            for step in [HostStep::Resources, HostStep::Start, HostStep::Switch] {
                host.apply(&wish(digest), step).await.unwrap();
            }
        }
        let wanted = wish("sha256:5");
        assert_eq!(
            host.plan(&wanted).await.unwrap()[0].action,
            PlanAction::Keep
        );
        let again = host.apply(&wanted, HostStep::Switch).await.unwrap();
        assert_eq!(again.kept, ["sha256:4", "sha256:3", "sha256:2"]);
        let back = host.apply(&wanted, HostStep::Return).await.unwrap();
        assert_eq!(back.serving.as_deref(), Some("sha256:4"));
        assert!(back.healthy);
        let gone = host.apply(&wanted, HostStep::Remove).await.unwrap();
        assert_eq!(gone, HostState::default());
        let nothing = host.apply(&wanted, HostStep::Return).await.unwrap_err();
        assert!(matches!(nothing, OneError::Conflict(_)), "{nothing}");
        host.reset_first_admin(wanted.workspace, &wanted.gateway, [7; 32])
            .await
            .unwrap();
        assert_eq!(
            host.look(wanted.workspace, &wanted.gateway).await.unwrap(),
            gone
        );
    }

    /// The link's answers: a key of one gateway is no other's, only a newer document is given, and a
    /// report number counts once, whatever order the numbers come in.
    #[tokio::test]
    async fn the_fake_answers_the_link() {
        let fake = FakeGateway::new();
        let controls = GatewayControls::new();
        fake.install_control(&controls).unwrap();
        let control = controls.get().unwrap();
        let jwk = json!({ "kty": "EC", "crv": "P-256", "x": "x", "y": "y" });
        let Value::Object(jwk) = jwk else {
            panic!("an object")
        };
        fake.give_control_key("gtw_1", "kid_1", jwk.clone());
        assert_eq!(control.key("gtw_1", "kid_1").await.unwrap(), Some(jwk));
        assert_eq!(control.key("gtw_2", "kid_1").await.unwrap(), None);

        let offer = json!({ "head": "aGVhZA", "signature": "c2ln" });
        let part = ("sha256:01".to_owned(), b"part".to_vec());
        fake.offer("gtw_1", 3, offer.clone(), &[part]);
        let hold = Duration::from_secs(45);
        assert_eq!(control.newer("gtw_1", 2, hold).await.unwrap(), Some(offer));
        assert_eq!(control.newer("gtw_1", 3, hold).await.unwrap(), None);
        assert_eq!(control.newer("gtw_2", 0, hold).await.unwrap(), None);
        let bytes = control.part("gtw_1", "sha256:01").await.unwrap();
        assert_eq!(bytes.as_deref(), Some(b"part".as_slice()));
        assert_eq!(control.part("gtw_2", "sha256:01").await.unwrap(), None);

        let report = json!({ "number": 7 });
        for (number, answer) in [
            (7, Reported::Taken),
            (5, Reported::Taken),
            (7, Reported::Seen),
        ] {
            let reported = control.report("gtw_1", number, &report).await.unwrap();
            assert_eq!(reported, answer, "{number}");
        }
        let numbers: Vec<u64> = fake
            .link_reports()
            .iter()
            .map(|(_, number, _)| *number)
            .collect();
        assert_eq!(numbers, [5, 7]);
    }
}
