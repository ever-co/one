//! One thing reported twice under two names.
//!
//! A certificate on disk is often several files of the same certificate (the leaf alone and the
//! leaf with its chain), and different probes name different files: the ACME directory probe one,
//! a site's configuration the other. Each file is found, so the inventory would list the
//! certificate twice. This refiner keeps one item per certificate and points every link at it.

use std::collections::BTreeMap;

use ever_one_discovery_api::inventory::{Item, rel};
use ever_one_discovery_api::{Refiner, kinds};
use serde_json::{Value, json};

/// Merges certificate items that are the same certificate (equal `serial` and `not_after`): the
/// one a site is secured by stays (else the first by key); it takes the other's `renewal` when
/// it has none and lists the other files in `also_at`; links to the others move to it.
#[derive(Debug, Clone, Copy, Default)]
pub struct SameCertificate;

impl Refiner for SameCertificate {
    fn id(&self) -> &'static str {
        "certificates.same"
    }

    fn refine(&self, items: &mut Vec<Item>) {
        let referenced: Vec<String> = items
            .iter()
            .flat_map(|item| item.linked(rel::SECURED_BY).map(str::to_owned))
            .collect();
        // Certificates by identity → their keys, in key order.
        let mut groups: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
        for item in items.iter().filter(|item| item.kind == kinds::CERTIFICATE) {
            if let (Some(serial), Some(end)) = (item.text("serial"), item.text("not_after")) {
                groups
                    .entry((serial.to_owned(), end.to_owned()))
                    .or_default()
                    .push(item.key.clone());
            }
        }
        // Every dropped key → the key that stays.
        let mut moved: BTreeMap<String, String> = BTreeMap::new();
        for mut keys in groups.into_values().filter(|keys| keys.len() > 1) {
            keys.sort();
            let keep = keys
                .iter()
                .find(|key| referenced.contains(key))
                .or_else(|| keys.first())
                .cloned();
            let Some(keep) = keep else { continue };
            for key in keys.into_iter().filter(|key| *key != keep) {
                moved.insert(key, keep.clone());
            }
        }
        if moved.is_empty() {
            return;
        }
        // What the kept item learns from the ones that go.
        let mut renewal: BTreeMap<String, Value> = BTreeMap::new();
        let mut also_at: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for item in items.iter() {
            if let Some(keep) = moved.get(&item.key) {
                if let Some(value) = item.attrs.get("renewal") {
                    renewal.entry(keep.clone()).or_insert_with(|| value.clone());
                }
                if let Some(path) = item.attrs.get("path") {
                    also_at.entry(keep.clone()).or_default().push(path.clone());
                }
            }
        }
        items.retain(|item| !moved.contains_key(&item.key));
        for item in items.iter_mut() {
            for link in &mut item.links {
                if let Some(keep) = moved.get(&link.to) {
                    link.to.clone_from(keep);
                }
            }
            item.links.dedup();
            if let Some(value) = renewal.remove(&item.key) {
                item.attrs.entry("renewal".to_owned()).or_insert(value);
            }
            if let Some(paths) = also_at.remove(&item.key) {
                item.attrs.insert("also_at".to_owned(), json!(paths));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_discovery_api::inventory::{Item, rel};
    use ever_one_discovery_api::{Refiner, kinds};
    use serde_json::json;

    use super::SameCertificate;

    fn certificate(path: &str, serial: &str) -> Item {
        Item::new(kinds::CERTIFICATE, path, "shop.example")
            .attr("serial", serial)
            .attr("not_after", "2027-02-11T09:30:00Z")
            .attr("path", path)
    }

    #[test]
    fn the_same_certificate_under_two_files_is_one_item() {
        let live = "/etc/letsencrypt/live/shop.example";
        let mut items = vec![
            certificate(&format!("{live}/cert.pem"), "0a").attr("renewal", "certbot"),
            certificate(&format!("{live}/fullchain.pem"), "0a"),
            certificate("/etc/ssl/other.pem", "0b"),
            Item::new(kinds::SITE, "nginx/shop.example/443", "shop.example")
                .link(rel::SECURED_BY, format!("certificate:{live}/fullchain.pem")),
        ];
        SameCertificate.refine(&mut items);
        let keys: Vec<_> = items.iter().map(|item| item.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "certificate:/etc/letsencrypt/live/shop.example/fullchain.pem",
                "certificate:/etc/ssl/other.pem",
                "site:nginx/shop.example/443",
            ],
            "the file the site names stays; the other certificate (the control) is untouched"
        );
        let kept = &items[0];
        assert_eq!(kept.attrs["renewal"], "certbot");
        assert_eq!(kept.attrs["also_at"], json!([format!("{live}/cert.pem")]));
        // A second run changes nothing.
        let before = items.clone();
        SameCertificate.refine(&mut items);
        assert_eq!(items, before);
    }

    #[test]
    fn links_to_a_dropped_file_move_to_the_kept_one() {
        let mut items = vec![
            certificate("/a/cert.pem", "0a"),
            certificate("/a/fullchain.pem", "0a"),
            Item::new(kinds::SITE, "caddy/x/443", "x")
                .link(rel::SECURED_BY, "certificate:/a/fullchain.pem"),
            Item::new(kinds::SITE, "nginx/x/443", "x")
                .link(rel::SECURED_BY, "certificate:/a/cert.pem"),
        ];
        SameCertificate.refine(&mut items);
        // Both files are referenced: the first by key stays.
        let certificates: Vec<_> = items
            .iter()
            .filter(|i| i.kind == kinds::CERTIFICATE)
            .collect();
        assert_eq!(certificates.len(), 1);
        assert_eq!(certificates[0].key, "certificate:/a/cert.pem");
        for site in items.iter().filter(|i| i.kind == kinds::SITE) {
            assert_eq!(
                site.linked(rel::SECURED_BY).collect::<Vec<_>>(),
                ["certificate:/a/cert.pem"]
            );
        }
    }
}
