//! Every probe of the crate on one host: the inventory they make together is valid, and each
//! site that names a certificate links to a certificate item that exists.

#![allow(clippy::unwrap_used, reason = "assertions in tests are the point")]

use ever_one_discovery_api::inventory::{ProbeReport, ProbeStatus, key_of, rel};
use ever_one_discovery_api::{Host, Inventory, kinds};

/// A self-signed certificate for `shop.example` and `www.shop.example`, made for these tests.
const SHOP: &str = "-----BEGIN CERTIFICATE-----
MIIDZjCCAk6gAwIBAgIUZCRM0fGbYwfKa7DLbU+qWMhgVzwwDQYJKoZIhvcNAQEL
BQAwLTEVMBMGA1UEAwwMc2hvcC5leGFtcGxlMRQwEgYDVQQKDAtFeGFtcGxlIE9y
ZzAeFw0yNjExMTMwODQwMzhaFw0zNjExMTAwODQwMzhaMC0xFTATBgNVBAMMDHNo
b3AuZXhhbXBsZTEUMBIGA1UECgwLRXhhbXBsZSBPcmcwggEiMA0GCSqGSIb3DQEB
AQUAA4IBDwAwggEKAoIBAQDfLHTJ8nOcC6an3zROHU4hGDGzOoGB1pdeCNMf8n/a
jycl4snVjpVjjMmvwrwo1IGFIyg+mevZPBFVR/xrB5qcJ4nWKOb9DklBJDA2V0uL
kuBYSmmzaE+Wi+KqqQNXjMosdBojPFyuFRyUuSaqWqxBeOnZRcH0LLvvqAd8drwc
krWkkOzbCvZTal10gNTmSWlCjmPlb6qSpD6tB02KJYbGKuVuZowx4ZQa2YxhfgDV
aEv0f+Y0zNkJUkTH7UN7tIKMWz1+OQZl5ozIxZbu92ZINHf/QrLWbUgsIs5fOg7d
jTP2BuRgpQBoyEJlZBzA5ipbfloAcArW5oPFtSo4pc8ZAgMBAAGjfjB8MB0GA1Ud
DgQWBBQVZKqS9rM0TcfI9/Us7uuoo/N/DDAfBgNVHSMEGDAWgBQVZKqS9rM0TcfI
9/Us7uuoo/N/DDAPBgNVHRMBAf8EBTADAQH/MCkGA1UdEQQiMCCCDHNob3AuZXhh
bXBsZYIQd3d3LnNob3AuZXhhbXBsZTANBgkqhkiG9w0BAQsFAAOCAQEAa9dPcdxc
NftwutftcWYzWHBbGDuUW3a3oxHMBEVBamlOrtMwKqNkm5s7hivBBG2HyY6bYzRV
b531O10GjDhm1gKCwdG1YMqP6T/yiAULHCQszVb+PVBj9YFXM1UxX7o9tv3gp2/B
u9cG/lSwaqkbMZa4mN+ML8Zc06ZPYB3QuS+xKWiRDI1JvAN+7jdPi2BlJARd6Biw
rBmYAz19dN50cGXuvcwCoXYHkF0d5dBaZ0Jej9dnzqGRQeRSc0pTjuGkuWybMppO
jDT1mW/7ZwhbW8iivyN9/zpq+a13t0Wv8UspPNxSpDiogb77XV6j+gOF/EXp/SL5
m4E7tiYc7YgqGA==
-----END CERTIFICATE-----
";

/// A made-up key block that must never reach the inventory.
const FAKE_KEY: &str = "-----BEGIN PRIVATE KEY-----
RTJFTUFERVVQS0VZTUFURVJJQUxfTk9UX0FfUkVBTF9LRVlfMDAwMDAwMDAwMDAw
-----END PRIVATE KEY-----
";

fn put(root: &std::path::Path, path: &str, text: &str) {
    let file = root.join(path.trim_start_matches('/'));
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

#[tokio::test]
async fn every_probe_together_makes_a_valid_inventory() {
    let root = std::env::temp_dir().join(format!("ever-one-probe-web-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let live = "/etc/letsencrypt/live/shop.example";
    put(&root, &format!("{live}/cert.pem"), SHOP);
    put(
        &root,
        &format!("{live}/fullchain.pem"),
        &format!("{FAKE_KEY}{SHOP}"),
    );
    put(&root, &format!("{live}/privkey.pem"), FAKE_KEY);
    put(
        &root,
        "/etc/letsencrypt/renewal/shop.example.conf",
        "version = 2.11.0\n",
    );
    put(
        &root,
        "/etc/nginx/nginx.conf",
        "events {}\nhttp { include /etc/nginx/sites-enabled/*; }\n",
    );
    put(
        &root,
        "/etc/nginx/sites-enabled/shop",
        &format!(
            "server {{ listen 443 ssl; server_name shop.example;
               ssl_certificate {live}/fullchain.pem; ssl_certificate_key {live}/privkey.pem;
               location / {{ proxy_pass http://user:pa55word@127.0.0.1:3000; }} }}
             server {{ listen 80; server_name shop.example; return 301 https://$host$request_uri; }}"
        ),
    );
    put(
        &root,
        "/etc/caddy/Caddyfile",
        &format!(
            "api.example {{\n\ttls {live}/cert.pem {live}/privkey.pem\n\treverse_proxy :4000\n}}\n"
        ),
    );
    put(
        &root,
        "/etc/apache2/sites-enabled/legacy.conf",
        "<VirtualHost *:8080>\n  ServerName legacy.example\n  ProxyPass / http://127.0.0.1:5000/\n</VirtualHost>\n",
    );
    let host = Host::at(&root);

    let set = ever_one_probe_web::probes();
    let mut items = Vec::new();
    let mut reports = Vec::new();
    for probe in set.probes() {
        let found = probe.scan(&host).await.unwrap();
        reports.push(ProbeReport {
            id: probe.id().into(),
            version: probe.version(),
            status: ProbeStatus::Ok,
            items: u32::try_from(found.len()).unwrap(),
            took_ms: 0,
            note: None,
        });
        items.extend(found);
    }
    let inventory = Inventory::assemble(1, 2, reports, items)
        .validate()
        .unwrap();

    let sites: Vec<&str> = inventory
        .of_kind(kinds::SITE)
        .map(|i| i.key.as_str())
        .collect();
    assert_eq!(
        sites,
        vec![
            "site:apache/legacy.example/8080",
            "site:caddy/api.example/443",
            "site:nginx/shop.example/443",
            "site:nginx/shop.example/80",
        ]
    );
    for key in ["site:nginx/shop.example/443", "site:caddy/api.example/443"] {
        let site = inventory.item(key).unwrap();
        let targets: Vec<&str> = site.linked(rel::SECURED_BY).collect();
        assert_eq!(targets.len(), 1, "{key}");
        let certificate = inventory.item(targets[0]).unwrap();
        assert_eq!(certificate.kind, kinds::CERTIFICATE);
        assert_eq!(certificate.name, "shop.example");
        assert_eq!(certificate.attrs["renewal"], "certbot");
    }
    // The certbot lineage is reported once per file: the probe's cert.pem is the same key the
    // Caddyfile names, so the two reports are one item.
    let certificates: Vec<&str> = inventory
        .of_kind(kinds::CERTIFICATE)
        .map(|i| i.key.as_str())
        .collect();
    assert_eq!(
        certificates,
        vec![
            key_of(kinds::CERTIFICATE, &format!("{live}/cert.pem")),
            key_of(kinds::CERTIFICATE, &format!("{live}/fullchain.pem")),
        ]
    );
    let wire = serde_json::to_string(&inventory).unwrap();
    assert!(!wire.contains("RTJFTUFERVVQS0VZ"), "no key material");
    assert!(!wire.contains("pa55word"), "no credential");
    // Controls for the two absences above.
    assert!(wire.contains("www.shop.example"));
    assert!(wire.contains("127.0.0.1:3000"));
    std::fs::remove_dir_all(&root).unwrap();
}
