//! An inventory in pages: how a scan's answer fits a link whose frames are bounded.
//!
//! The node link carries frames of at most one mebibyte, and a busy server's inventory can be
//! larger. So the answer of `inventory.scan` is a [`ScanPage`]: the inventory's header and as
//! many items as fit [`PAGE_BYTES`]. The asker follows [`ScanPage::next`] with
//! [`crate::ScanRequest::page`] until there is none, and [`join`]s the pages. The scanner keeps
//! the scan it is paging for a short while; a page of a scan it no longer has is an error the
//! asker answers by scanning again.

use serde::{Deserialize, Serialize};

use crate::inventory::Inventory;

/// The size of one page's items as JSON, in bytes. The binary encoding of the link is smaller,
/// so a page always fits a frame with room for the envelope.
pub const PAGE_BYTES: usize = 512 * 1024;

/// Where in a scan a page starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageRef {
    /// The scan's id, from the first page.
    pub scan: String,
    /// The index of the first item wanted.
    pub offset: usize,
}

/// One page of a scan's answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScanPage {
    /// The scan's id: the same on every page of one scan.
    pub scan: String,
    /// The inventory's header (schema, times, probe reports, `truncated`) with **this page's
    /// items only**.
    pub inventory: Inventory,
    /// The index of this page's first item.
    #[serde(default)]
    pub offset: usize,
    /// How many items the whole inventory has.
    #[serde(default)]
    pub total: usize,
    /// The offset of the next page; `None` on the last one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<usize>,
}

/// The page of `inventory` that starts at `offset` and holds at most `max_bytes` of items (at
/// least one item, so a single oversized item cannot stall the paging).
#[must_use]
pub fn page(scan: &str, inventory: &Inventory, offset: usize, max_bytes: usize) -> ScanPage {
    let total = inventory.items.len();
    let mut items = Vec::new();
    let mut size = 0usize;
    for item in inventory.items.iter().skip(offset) {
        let bytes = serde_json::to_vec(item).map_or(usize::MAX / 2, |bytes| bytes.len());
        if !items.is_empty() && size.saturating_add(bytes) > max_bytes {
            break;
        }
        size = size.saturating_add(bytes);
        items.push(item.clone());
    }
    let end = offset.saturating_add(items.len());
    ScanPage {
        scan: scan.to_owned(),
        inventory: Inventory {
            schema: inventory.schema,
            scanned_at_ms: inventory.scanned_at_ms,
            took_ms: inventory.took_ms,
            probes: inventory.probes.clone(),
            items,
            truncated: inventory.truncated,
            in_place: inventory.in_place.clone(),
            unchanged: inventory.unchanged,
        },
        offset,
        total,
        next: (end < total).then_some(end),
    }
}

/// Why pages do not make an inventory.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JoinError {
    /// No page was given.
    #[error("no pages")]
    Empty,
    /// The pages are of different scans, out of order, or leave a gap.
    #[error("the pages do not follow each other (expected offset {expected}, got {got})")]
    Broken {
        /// The offset the next page had to start at.
        expected: usize,
        /// The offset it started at.
        got: usize,
    },
    /// The last page says more follow.
    #[error("the last page is not the last")]
    Incomplete,
}

/// The whole inventory from its pages, in order. The result is not yet validated.
///
/// # Errors
/// [`JoinError`] when the pages are not one scan's pages in order and complete.
pub fn join(pages: Vec<ScanPage>) -> Result<Inventory, JoinError> {
    let mut pages = pages.into_iter();
    let first = pages.next().ok_or(JoinError::Empty)?;
    if first.offset != 0 {
        return Err(JoinError::Broken {
            expected: 0,
            got: first.offset,
        });
    }
    let scan = first.scan;
    let mut inventory = first.inventory;
    let mut next = first.next;
    for page in pages {
        let expected = next.ok_or(JoinError::Broken {
            expected: inventory.items.len(),
            got: page.offset,
        })?;
        if page.scan != scan || page.offset != expected {
            return Err(JoinError::Broken {
                expected,
                got: page.offset,
            });
        }
        inventory.items.extend(page.inventory.items);
        next = page.next;
    }
    if next.is_some() {
        return Err(JoinError::Incomplete);
    }
    Ok(inventory)
}

#[cfg(test)]
mod tests {
    use super::{JoinError, join, page};
    use crate::inventory::{Inventory, Item};

    fn inventory(items: usize) -> Inventory {
        Inventory::assemble(
            1,
            2,
            vec![],
            (0..items)
                .map(|n| Item::new("unit", &format!("u{n:04}"), "u").attr("pad", "x".repeat(100)))
                .collect(),
        )
    }

    #[test]
    fn pages_cover_every_item_once_and_join_back() {
        let mut whole = inventory(50);
        // What the place offers rides on every page and comes back whole.
        whole.in_place = Some(crate::adopt::InPlaceOffer {
            allows: "read".into(),
            verbs: [("unit".to_owned(), vec!["status".to_owned()])].into(),
            ..crate::adopt::InPlaceOffer::default()
        });
        let mut pages = Vec::new();
        let mut offset = Some(0);
        while let Some(at) = offset {
            let one = page("scan-1", &whole, at, 2_000);
            assert_ne!(one.inventory.items, [] as [crate::inventory::Item; 0]);
            assert_eq!(one.total, 50);
            assert_eq!(one.inventory.in_place, whole.in_place);
            offset = one.next;
            pages.push(one);
        }
        assert!(pages.len() > 3, "a small page size makes several pages");
        assert_eq!(join(pages).unwrap(), whole);
    }

    #[test]
    fn one_page_when_everything_fits_and_an_empty_inventory_is_one_page() {
        let whole = inventory(3);
        let one = page("s", &whole, 0, 1_000_000);
        assert_eq!(one.next, None);
        assert_eq!(join(vec![one]).unwrap(), whole);
        let empty = inventory(0);
        let one = page("s", &empty, 0, 10);
        assert_eq!((one.total, one.next), (0, None));
        assert_eq!(join(vec![one]).unwrap(), empty);
    }

    #[test]
    fn an_oversized_item_still_moves_the_paging_forward() {
        let whole = inventory(3);
        let one = page("s", &whole, 0, 1);
        assert_eq!(one.inventory.items.len(), 1);
        assert_eq!(one.next, Some(1));
    }

    #[test]
    fn broken_page_sequences_are_refused() {
        let whole = inventory(20);
        let first = page("a", &whole, 0, 1_500);
        let second = page("a", &whole, first.next.unwrap(), 1_500);
        assert_eq!(join(vec![]), Err(JoinError::Empty));
        assert_eq!(join(vec![first.clone()]), Err(JoinError::Incomplete));
        assert!(matches!(
            join(vec![second.clone(), first.clone()]),
            Err(JoinError::Broken { .. })
        ));
        let mut other = second.clone();
        other.scan = "b".into();
        assert!(matches!(
            join(vec![first.clone(), other]),
            Err(JoinError::Broken { .. })
        ));
        let mut gap = second;
        gap.offset += 1;
        assert!(matches!(
            join(vec![first, gap]),
            Err(JoinError::Broken { .. })
        ));
    }
}
