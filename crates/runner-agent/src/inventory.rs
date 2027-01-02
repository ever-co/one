//! The `inventory.scan` command (spec 080 / H59 decisions 7, 10, 13): what already runs on this
//! node, read-only.
//!
//! The command's payload is a `ScanRequest`; its answer is a `ScanPage`. The link carries
//! frames of at most one mebibyte and a busy server's inventory can be larger, so the answer is
//! paged: the first call scans and answers with the first page, later calls name the scan and an
//! offset and get the next pages from the scan this handler keeps for [`KEEP`]. A page of a scan
//! that is no longer kept answers `not_found`; the asker scans again.
//!
//! The handler knows no probe: a binary gives it a [`Scanner`] built from the probe families it
//! was compiled with ([`handlers`]). An agent built without one does not advertise the command,
//! and One is told `unsupported` when it asks.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ever_one_discovery_api::page::{PAGE_BYTES, page};
use ever_one_discovery_api::{Inventory, SCAN_COMMAND, ScanRequest, Scanner};
use ever_one_node_proto::command::{Command, ErrorCode, Outcome};
use tokio::sync::Mutex;

use crate::link::{CommandHandler, Handlers};

/// How long a scan stays available for its later pages.
pub const KEEP: Duration = Duration::from_secs(120);

struct Kept {
    scan: String,
    inventory: Inventory,
    at: Instant,
}

/// Handles `inventory.scan` with any [`Scanner`].
pub struct InventoryScan {
    scanner: Arc<dyn Scanner>,
    /// The last scan, kept for paging. One is enough: a node is scanned by one asker at a time,
    /// and a second asker simply scans again.
    kept: Mutex<Option<Kept>>,
    page_bytes: usize,
}

impl std::fmt::Debug for InventoryScan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InventoryScan")
            .field("probes", &self.scanner.probes())
            .finish_non_exhaustive()
    }
}

impl InventoryScan {
    /// The handler over `scanner`.
    #[must_use]
    pub fn new(scanner: Arc<dyn Scanner>) -> Self {
        Self {
            scanner,
            kept: Mutex::new(None),
            page_bytes: PAGE_BYTES,
        }
    }

    /// The same handler with pages of at most `bytes` (tests use small pages).
    #[must_use]
    pub const fn with_page_bytes(mut self, bytes: usize) -> Self {
        self.page_bytes = bytes;
        self
    }
}

#[async_trait]
impl CommandHandler for InventoryScan {
    async fn handle(&self, command: &Command) -> Outcome {
        let request: ScanRequest = if command.payload.is_null() {
            ScanRequest::default()
        } else {
            match serde_json::from_value(command.payload.clone()) {
                Ok(request) => request,
                Err(e) => {
                    return Outcome::error(ErrorCode::INVALID, format!("not a scan request: {e}"));
                }
            }
        };
        let mut kept = self.kept.lock().await;
        let answer = if let Some(wanted) = &request.page {
            match kept.as_ref() {
                Some(have) if have.scan == wanted.scan && have.at.elapsed() <= KEEP => {
                    page(&have.scan, &have.inventory, wanted.offset, self.page_bytes)
                }
                _ => {
                    return Outcome::error(
                        ErrorCode::NOT_FOUND,
                        "this scan is no longer kept; scan again",
                    );
                }
            }
        } else {
            // An asker that holds what this scan found gets "unchanged", not the items again
            // (spec 080 decision 13).
            let inventory = self
                .scanner
                .scan(&request)
                .await
                .answering(request.known.as_deref());
            // The command's idempotency key names the scan: a repeated first call with the same
            // key is answered by the link's own record, and later pages name this id.
            let scan = command.key.clone();
            let first = page(&scan, &inventory, 0, self.page_bytes);
            *kept = first.next.is_some().then(|| Kept {
                scan,
                inventory,
                at: Instant::now(),
            });
            first
        };
        drop(kept);
        match serde_json::to_value(answer) {
            Ok(value) => Outcome::Ok { value },
            Err(e) => Outcome::error(ErrorCode::FAILED, e.to_string()),
        }
    }
}

/// The handlers a node agent with `scanner` adds to its command set.
#[must_use]
pub fn handlers(scanner: Arc<dyn Scanner>) -> Handlers {
    Handlers::new().with(SCAN_COMMAND, Arc::new(InventoryScan::new(scanner)))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use ever_one_discovery_api::page::{PageRef, ScanPage, join};
    use ever_one_discovery_api::{Inventory, Item, ScanRequest, Scanner};
    use ever_one_node_proto::command::{Command, Outcome};

    use super::{InventoryScan, handlers};
    use crate::link::CommandHandler;

    struct Scripted {
        items: usize,
        scans: AtomicUsize,
    }

    #[async_trait]
    impl Scanner for Scripted {
        fn probes(&self) -> Vec<String> {
            vec!["scripted".into()]
        }
        async fn scan(&self, _request: &ScanRequest) -> Inventory {
            self.scans.fetch_add(1, Ordering::SeqCst);
            Inventory::assemble(
                1,
                2,
                vec![],
                (0..self.items)
                    .map(|n| {
                        Item::new("unit", &format!("u{n:03}"), "u").attr("pad", "x".repeat(200))
                    })
                    .collect(),
            )
        }
    }

    fn command(key: &str, payload: serde_json::Value) -> Command {
        Command {
            id: format!("cmd_{key}"),
            key: key.into(),
            name: "inventory.scan".into(),
            payload,
            expires_at_ms: None,
            principal: None,
            plan: None,
            sig: None,
        }
    }

    fn page_of(outcome: Outcome) -> ScanPage {
        match outcome {
            Outcome::Ok { value } => serde_json::from_value(value).unwrap(),
            other => panic!("expected a page, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_large_inventory_arrives_in_pages_from_one_scan() {
        let scanner = Arc::new(Scripted {
            items: 40,
            scans: AtomicUsize::new(0),
        });
        let handler = InventoryScan::new(scanner.clone()).with_page_bytes(3_000);
        let first = page_of(
            handler
                .handle(&command("k1", serde_json::Value::Null))
                .await,
        );
        assert_eq!(
            (first.scan.as_str(), first.offset, first.total),
            ("k1", 0, 40)
        );
        let mut pages = vec![first];
        while let Some(offset) = pages.last().and_then(|page| page.next) {
            let request = ScanRequest {
                page: Some(PageRef {
                    scan: "k1".into(),
                    offset,
                }),
                ..ScanRequest::default()
            };
            let payload = serde_json::to_value(request).unwrap();
            pages.push(page_of(
                handler
                    .handle(&command(&format!("k1-{offset}"), payload))
                    .await,
            ));
        }
        assert!(pages.len() > 2);
        let whole = join(pages).unwrap().validate().unwrap();
        assert_eq!(whole.items.len(), 40);
        assert_eq!(
            scanner.scans.load(Ordering::SeqCst),
            1,
            "paging does not scan again"
        );
    }

    #[tokio::test]
    async fn a_page_of_an_unknown_scan_and_a_malformed_request_are_refused() {
        let scanner = Arc::new(Scripted {
            items: 2,
            scans: AtomicUsize::new(0),
        });
        let handler = InventoryScan::new(scanner.clone());
        // Everything fits one page, so nothing is kept (control for the refusal below).
        let only = page_of(handler.handle(&command("k1", serde_json::json!({}))).await);
        assert_eq!((only.total, only.next), (2, None));
        let stale = serde_json::json!({"page": {"scan": "k1", "offset": 1}});
        match handler.handle(&command("k2", stale)).await {
            Outcome::Error { code, .. } => assert_eq!(code.as_str(), "not_found"),
            other => panic!("expected a refusal, got {other:?}"),
        }
        match handler
            .handle(&command("k3", serde_json::json!({"probes": "all"})))
            .await
        {
            Outcome::Error { code, .. } => assert_eq!(code.as_str(), "invalid"),
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert_eq!(scanner.scans.load(Ordering::SeqCst), 1);
    }

    /// Spec 080 decision 13: an asker that sends the digest of what it holds gets "unchanged"
    /// (the header, no items, one page) when the new scan found the same; a different digest, or
    /// none, gets the items.
    #[tokio::test]
    async fn an_asker_that_holds_what_the_scan_found_gets_unchanged() {
        let scanner = Arc::new(Scripted {
            items: 3,
            scans: AtomicUsize::new(0),
        });
        let handler = InventoryScan::new(scanner.clone());
        let full = page_of(
            handler
                .handle(&command("k1", serde_json::Value::Null))
                .await,
        );
        assert!(!full.inventory.unchanged);
        assert_eq!(full.inventory.items.len(), 3);
        let held = full.inventory.clone().validate().unwrap().digest();

        let ask = |known: &str| serde_json::json!({ "known": known });
        let same = page_of(handler.handle(&command("k2", ask(&held))).await);
        assert!(same.inventory.unchanged, "{same:?}");
        assert_eq!(
            same.inventory.items,
            [] as [ever_one_discovery_api::Item; 0]
        );
        assert_eq!((same.total, same.next), (0, None), "one page");
        assert_eq!(same.inventory.scanned_at_ms, 1, "the header is this scan's");

        // Control: another digest gets the items.
        let other = page_of(
            handler
                .handle(&command("k3", ask("0123456789abcdef")))
                .await,
        );
        assert!(!other.inventory.unchanged);
        assert_eq!(other.inventory.items.len(), 3);
        assert_eq!(
            scanner.scans.load(Ordering::SeqCst),
            3,
            "each asks a new scan"
        );
    }

    #[test]
    fn the_command_is_advertised_under_its_reserved_name() {
        let scanner = Arc::new(Scripted {
            items: 0,
            scans: AtomicUsize::new(0),
        });
        assert_eq!(handlers(scanner).names(), vec!["inventory.scan"]);
        assert_eq!(
            ever_one_node_proto::command::owner_of("inventory.scan"),
            Some("H59")
        );
        assert_eq!(
            ever_one_node_proto::command::owner_of("adopted.restart"),
            Some("H59")
        );
        // The migration assistant keeps its own prefix.
        assert_eq!(
            ever_one_node_proto::command::owner_of("adopt.stop"),
            Some("H37")
        );
    }
}
