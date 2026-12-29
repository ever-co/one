//! [`CloudAccount`]: an account provider over a cloud provider that has the `inventory`
//! capability (spec 081 decision 6). One plugin, one credential: the cloud plugin creates machines
//! for H27 and, through this bridge, lists what its accounts already hold for H60.
//!
//! The credential's `token` field becomes the cloud contract's `Credentials::Token`; the
//! inventory's typed errors become [`AccountError`]s; its objects become [`ProviderObject`]s field
//! for field.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_cloud_api::inventory::{CloudError, CloudInventory, CloudObject};
use ever_one_cloud_api::{CloudProvider, Credentials};
use ever_one_discovery_api::State;

use crate::{
    AccountCx, AccountError, AccountProvider, ConnectMethod, Described, Family, ListPage,
    ObjectLink, ProviderObject, RateBudget, Verified,
};

/// The credential field the bridge reads the token from.
pub const TOKEN_FIELD: &str = "token";

/// An account provider over `cloud`'s inventory.
#[derive(Clone)]
pub struct CloudAccount {
    cloud: Arc<dyn CloudProvider>,
    id: &'static str,
    source_kind: &'static str,
    title: &'static str,
    methods: Vec<ConnectMethod>,
}

impl std::fmt::Debug for CloudAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudAccount")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl CloudAccount {
    /// The account provider `id` (source kind `source_kind`, `account.<id>`) over `cloud`,
    /// connected with `methods` (each asks for a `token` field). `None` when `cloud` has no
    /// inventory.
    #[must_use]
    pub fn new(
        cloud: Arc<dyn CloudProvider>,
        id: &'static str,
        source_kind: &'static str,
        title: &'static str,
        methods: Vec<ConnectMethod>,
    ) -> Option<Self> {
        cloud.inventory()?;
        Some(Self {
            cloud,
            id,
            source_kind,
            title,
            methods,
        })
    }

    fn inventory(&self) -> Result<&dyn CloudInventory, AccountError> {
        self.cloud
            .inventory()
            .ok_or_else(|| AccountError::Unsupported("this cloud lists nothing".into()))
    }

    // A rotated credential must still belong to the account that owns the inventory.
    async fn checked_inventory(
        &self,
        cx: &AccountCx<'_>,
        kind: &str,
        credentials: &Credentials,
    ) -> Result<&dyn CloudInventory, AccountError> {
        let inventory = self.inventory()?;
        if kind == crate::kinds::SNAPSHOT {
            if !inventory.kinds().contains(&crate::kinds::SNAPSHOT) {
                return Err(AccountError::Unsupported(kind.to_owned()));
            }
            let mismatch =
                || AccountError::Unauthorized("snapshot account could not be verified".into());
            let expected = cx.credential.external_id().ok_or_else(mismatch)?;
            let actual = by_deadline(cx, kind, inventory.whoami(credentials)).await?;
            if actual.id != expected {
                return Err(mismatch());
            }
        }
        Ok(inventory)
    }
}

/// The cloud contract's credentials from an account credential.
fn credentials(cx: &AccountCx<'_>) -> Result<Credentials, AccountError> {
    cx.credential
        .get(TOKEN_FIELD)
        .map(|token| Credentials::Token(token.expose().to_owned()))
        .ok_or_else(|| AccountError::Invalid("the credential has no token".into()))
}

/// A cloud error as an account error; `kind` is the kind being read.
#[must_use]
pub fn account_error(error: CloudError, kind: &str) -> AccountError {
    match error {
        CloudError::Unauthorized(why) => AccountError::Unauthorized(why),
        CloudError::Forbidden(_) => AccountError::Forbidden {
            kind: kind.to_owned(),
        },
        CloudError::RateLimited { retry_after } => AccountError::RateLimited { retry_after },
        CloudError::NotFound => AccountError::NotFound,
        CloudError::Transient(why) => AccountError::Transient(why),
        CloudError::Unsupported(why) => AccountError::Unsupported(why),
        CloudError::Invalid(why) | CloudError::Conflict(why) => AccountError::Invalid(why),
        other @ (CloudError::QuotaExceeded { .. } | CloudError::OutOfStock { .. }) => {
            AccountError::Invalid(other.to_string())
        }
    }
}

/// `call`, ended by `cx`'s deadline at the latest: a cloud still answering then is dropped (and
/// its HTTP request with it), and the call is `Transient`. The inventory's methods take no
/// deadline, so the bridge sets it for every request a provider makes through it.
async fn by_deadline<T>(
    cx: &AccountCx<'_>,
    kind: &str,
    call: impl Future<Output = Result<T, CloudError>>,
) -> Result<T, AccountError> {
    match tokio::time::timeout_at(tokio::time::Instant::from_std(cx.deadline), call).await {
        Ok(answer) => answer.map_err(|e| account_error(e, kind)),
        Err(_) => Err(AccountError::Transient(
            "the provider did not answer before the deadline".into(),
        )),
    }
}

/// A cloud object as a provider object, field for field.
#[must_use]
pub fn provider_object(object: CloudObject) -> ProviderObject {
    ProviderObject {
        kind: object.kind,
        native_id: object.native_id,
        name: object.name,
        state: State::parse(&object.state),
        facts: object.facts,
        links: object
            .links
            .into_iter()
            .map(|link| ObjectLink {
                rel: link.rel,
                kind: link.kind,
                native_id: link.native_id,
            })
            .collect(),
        tags: object.tags,
    }
}

#[async_trait]
impl AccountProvider for CloudAccount {
    fn id(&self) -> &'static str {
        self.id
    }

    fn source_kind(&self) -> &'static str {
        self.source_kind
    }

    fn title(&self) -> &'static str {
        self.title
    }

    fn family(&self) -> Family {
        Family::Cloud
    }

    fn connect_methods(&self) -> Vec<ConnectMethod> {
        self.methods.clone()
    }

    fn capabilities(&self) -> Vec<&'static str> {
        self.cloud
            .inventory()
            .map(CloudInventory::kinds)
            .unwrap_or_default()
    }

    fn inventory_read_cost(&self, kind: &str, _page: Option<&str>) -> u32 {
        self.read_cost() + u32::from(kind == crate::kinds::SNAPSHOT)
    }

    fn rate_budget(&self) -> RateBudget {
        self.cloud.inventory().map_or(
            RateBudget {
                per_hour: 0,
                burst: 0,
            },
            |inventory| {
                let budget = inventory.rate_budget();
                RateBudget {
                    per_hour: budget.per_hour,
                    burst: budget.burst,
                }
            },
        )
    }

    async fn verify(&self, cx: &AccountCx<'_>) -> Result<Verified, AccountError> {
        let credentials = credentials(cx)?;
        let info = by_deadline(cx, "account", self.inventory()?.whoami(&credentials)).await?;
        Ok(Verified {
            external_id: info.id,
            external_name: info.name,
            scopes: Vec::new(),
            notes: Vec::new(),
        })
    }

    async fn list(
        &self,
        cx: &AccountCx<'_>,
        kind: &str,
        page: Option<&str>,
    ) -> Result<ListPage, AccountError> {
        let credentials = credentials(cx)?;
        let inventory = self.checked_inventory(cx, kind, &credentials).await?;
        let listed = by_deadline(cx, kind, inventory.list(&credentials, kind, page)).await?;
        Ok(ListPage {
            objects: listed.objects.into_iter().map(provider_object).collect(),
            next: listed.next,
            calls: listed
                .calls
                .saturating_add(u32::from(kind == crate::kinds::SNAPSHOT)),
        })
    }

    async fn describe(
        &self,
        cx: &AccountCx<'_>,
        kind: &str,
        native_id: &str,
        values: bool,
    ) -> Result<Described, AccountError> {
        if values {
            return Err(AccountError::Unsupported(
                "a cloud account has no variable values".into(),
            ));
        }
        let credentials = credentials(cx)?;
        let inventory = self.checked_inventory(cx, kind, &credentials).await?;
        let object = by_deadline(cx, kind, inventory.describe(&credentials, kind, native_id))
            .await?
            .ok_or(AccountError::NotFound)?;
        let details = serde_json::to_value(&object.facts).unwrap_or_default();
        Ok(Described {
            object: provider_object(object),
            details,
            values: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use async_trait::async_trait;
    use ever_one_cloud_api::inventory::{
        CloudAccountInfo, CloudError, CloudInventory, CloudLink, CloudObject, InventoryBudget,
        InventoryPage,
    };
    use ever_one_cloud_api::{
        CloudProvider, CloudServer, Credentials, Region, ServerRequest, Size,
    };
    use ever_one_core::{OneError, WorkspaceId};
    use ever_one_discovery_api::State;
    use serde_json::json;

    use super::CloudAccount;
    use crate::{
        AccountCx, AccountError, AccountProvider, ConnectMethod, Credential, Field, Method,
        ObjectLink,
    };

    /// A cloud whose inventory answers from a script and records the tokens it was given.
    struct Scripted {
        with_inventory: bool,
        tokens: Mutex<Vec<String>>,
        error: Option<CloudError>,
        /// How long each listing takes.
        delay: Duration,
    }

    fn server() -> CloudObject {
        CloudObject {
            kind: "cloud.server".into(),
            native_id: "101".into(),
            name: "web-1".into(),
            state: "running".into(),
            facts: [("region", json!("fra1")), ("ipv4", json!("203.0.113.7"))]
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v))
                .collect::<BTreeMap<_, _>>(),
            links: vec![CloudLink {
                rel: "mounts".into(),
                kind: "cloud.volume".into(),
                native_id: "v-9".into(),
            }],
            tags: vec!["env=prod".into(), "web".into()],
        }
    }

    impl Scripted {
        fn token(&self, credentials: &Credentials) {
            if let Credentials::Token(t) = credentials {
                self.tokens.lock().unwrap().push(t.clone());
            }
        }
        fn fail(&self) -> Result<(), CloudError> {
            self.error.clone().map_or(Ok(()), Err)
        }
    }

    #[async_trait]
    impl CloudInventory for Scripted {
        fn kinds(&self) -> Vec<&'static str> {
            vec!["cloud.server", "cloud.volume"]
        }
        fn rate_budget(&self) -> InventoryBudget {
            InventoryBudget {
                per_hour: 5000,
                burst: 250,
            }
        }
        async fn whoami(&self, credentials: &Credentials) -> Result<CloudAccountInfo, CloudError> {
            self.token(credentials);
            self.fail()?;
            Ok(CloudAccountInfo {
                id: "team-1".into(),
                name: "Acme".into(),
            })
        }
        async fn list(
            &self,
            credentials: &Credentials,
            kind: &str,
            page: Option<&str>,
        ) -> Result<InventoryPage, CloudError> {
            self.token(credentials);
            tokio::time::sleep(self.delay).await;
            self.fail()?;
            assert_eq!(kind, "cloud.server");
            Ok(InventoryPage {
                objects: vec![server()],
                next: page.is_none().then(|| "2".to_owned()),
                calls: 1,
            })
        }
        async fn describe(
            &self,
            credentials: &Credentials,
            _kind: &str,
            native_id: &str,
        ) -> Result<Option<CloudObject>, CloudError> {
            self.token(credentials);
            self.fail()?;
            Ok((native_id == "101").then(server))
        }
    }

    #[async_trait]
    impl CloudProvider for Scripted {
        fn id(&self) -> &'static str {
            "scripted"
        }
        fn name(&self) -> &'static str {
            "Scripted"
        }
        fn has_platform_account(&self) -> bool {
            false
        }
        fn sizes(&self) -> Vec<Size> {
            Vec::new()
        }
        fn regions(&self) -> Vec<Region> {
            Vec::new()
        }
        async fn verify(&self, _credentials: &Credentials) -> Result<(), OneError> {
            Ok(())
        }
        async fn create(
            &self,
            _credentials: &Credentials,
            _request: &ServerRequest,
        ) -> Result<CloudServer, OneError> {
            Err(OneError::invalid("never in this test"))
        }
        async fn get(
            &self,
            _credentials: &Credentials,
            _id: &str,
        ) -> Result<Option<CloudServer>, OneError> {
            Ok(None)
        }
        async fn delete(&self, _credentials: &Credentials, _id: &str) -> Result<(), OneError> {
            Ok(())
        }
        fn inventory(&self) -> Option<&dyn CloudInventory> {
            if self.with_inventory {
                Some(self)
            } else {
                None
            }
        }
    }

    const TOKEN: &[Field] = &[Field {
        name: "token",
        label: "Token",
        secret: true,
        multiline: false,
        help: "",
    }];

    fn methods() -> Vec<ConnectMethod> {
        vec![ConnectMethod {
            method: Method::Token,
            fields: TOKEN,
            scopes: "read",
        }]
    }

    fn scripted(with_inventory: bool, error: Option<CloudError>) -> Arc<Scripted> {
        Arc::new(Scripted {
            with_inventory,
            tokens: Mutex::new(Vec::new()),
            error,
            delay: Duration::ZERO,
        })
    }

    /// Every call of the bridge ends by the caller's deadline at the latest; a cloud that is still
    /// answering then is dropped (its request with it) and the call is `Transient`. Control: with
    /// time to spare, the same slow cloud answers.
    #[tokio::test]
    async fn a_call_ends_by_the_callers_deadline() {
        let slow = Arc::new(Scripted {
            with_inventory: true,
            tokens: Mutex::new(Vec::new()),
            error: None,
            delay: Duration::from_mins(10),
        });
        let account = CloudAccount::new(slow, "s", "account.s", "S", methods()).unwrap();
        let credential = Credential::new().with("token", "t");
        let cx = AccountCx {
            workspace: WorkspaceId::new(),
            connection: "acc_1",
            credential: &credential,
            deadline: Instant::now() + Duration::from_millis(150),
        };
        let started = Instant::now();
        let answer = account.list(&cx, "cloud.server", None).await;
        assert!(
            started.elapsed() < Duration::from_mins(5),
            "the call ran {:?}, past its deadline",
            started.elapsed()
        );
        assert!(
            matches!(answer, Err(AccountError::Transient(_))),
            "{answer:?}"
        );

        // Control: the same cloud, a little slow, with time to spare.
        let unhurried = Arc::new(Scripted {
            with_inventory: true,
            tokens: Mutex::new(Vec::new()),
            error: None,
            delay: Duration::from_millis(50),
        });
        let account = CloudAccount::new(unhurried, "s", "account.s", "S", methods()).unwrap();
        let cx = AccountCx {
            deadline: Instant::now() + Duration::from_mins(1),
            ..cx
        };
        assert_eq!(
            account
                .list(&cx, "cloud.server", None)
                .await
                .unwrap()
                .objects
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn the_bridge_maps_a_scripted_inventory_field_for_field() {
        let cloud = scripted(true, None);
        let account = CloudAccount::new(
            cloud.clone(),
            "scripted",
            "account.scripted",
            "Scripted",
            methods(),
        )
        .unwrap();
        assert_eq!(account.capabilities(), vec!["cloud.server", "cloud.volume"]);
        assert_eq!(account.rate_budget().per_hour, 5000);
        let credential = Credential::new().with("token", "tok-1");
        let cx = AccountCx {
            workspace: WorkspaceId::new(),
            connection: "acc_1",
            credential: &credential,
            deadline: Instant::now() + Duration::from_mins(1),
        };
        let verified = account.verify(&cx).await.unwrap();
        assert_eq!(
            (
                verified.external_id.as_str(),
                verified.external_name.as_str()
            ),
            ("team-1", "Acme")
        );
        let page = account.list(&cx, "cloud.server", None).await.unwrap();
        assert_eq!(page.next.as_deref(), Some("2"));
        assert_eq!(page.calls, 1);
        let object = &page.objects[0];
        assert_eq!(object.kind, "cloud.server");
        assert_eq!(object.native_id, "101");
        assert_eq!(object.name, "web-1");
        assert_eq!(object.state, State::Running);
        assert_eq!(object.facts["region"], json!("fra1"));
        assert_eq!(object.facts["ipv4"], json!("203.0.113.7"));
        assert_eq!(
            object.links,
            vec![ObjectLink {
                rel: "mounts".into(),
                kind: "cloud.volume".into(),
                native_id: "v-9".into(),
            }]
        );
        assert_eq!(object.tags, vec!["env=prod", "web"]);
        let described = account
            .describe(&cx, "cloud.server", "101", false)
            .await
            .unwrap();
        assert_eq!(&described.object, object);
        assert!(described.values.is_none());
        assert_eq!(
            account
                .describe(&cx, "cloud.server", "nope", false)
                .await
                .unwrap_err(),
            AccountError::NotFound
        );
        assert!(matches!(
            account.describe(&cx, "cloud.server", "101", true).await,
            Err(AccountError::Unsupported(_))
        ));
        assert!(
            cloud.tokens.lock().unwrap().iter().all(|t| t == "tok-1"),
            "the credential's token is what the cloud is given"
        );
    }

    #[tokio::test]
    async fn cloud_errors_become_account_errors_and_no_inventory_means_no_provider() {
        assert!(
            CloudAccount::new(scripted(false, None), "s", "account.s", "S", methods()).is_none()
        );
        let cases = [
            (
                CloudError::Unauthorized("revoked".into()),
                AccountError::Unauthorized("revoked".into()),
            ),
            (
                CloudError::Forbidden("scope".into()),
                AccountError::Forbidden {
                    kind: "cloud.server".into(),
                },
            ),
            (
                CloudError::RateLimited {
                    retry_after: Some(Duration::from_secs(7)),
                },
                AccountError::RateLimited {
                    retry_after: Some(Duration::from_secs(7)),
                },
            ),
            (
                CloudError::Transient("502".into()),
                AccountError::Transient("502".into()),
            ),
        ];
        for (cloud_error, expected) in cases {
            let account = CloudAccount::new(
                scripted(true, Some(cloud_error)),
                "s",
                "account.s",
                "S",
                methods(),
            )
            .unwrap();
            let credential = Credential::new().with("token", "t");
            let cx = AccountCx {
                workspace: WorkspaceId::new(),
                connection: "acc_1",
                credential: &credential,
                deadline: Instant::now() + Duration::from_mins(1),
            };
            assert_eq!(
                account.list(&cx, "cloud.server", None).await.unwrap_err(),
                expected
            );
        }
        // A credential without a token is refused before any call.
        let account =
            CloudAccount::new(scripted(true, None), "s", "account.s", "S", methods()).unwrap();
        let empty = Credential::new();
        let cx = AccountCx {
            workspace: WorkspaceId::new(),
            connection: "acc_1",
            credential: &empty,
            deadline: Instant::now() + Duration::from_mins(1),
        };
        assert!(matches!(
            account.verify(&cx).await,
            Err(AccountError::Invalid(_))
        ));
    }
}
