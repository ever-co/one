use ever_one_deploy_api::workload_target::{
    PublicAddresses, TargetDirectory, TargetKind, TargetRow,
};
use ever_one_edge_api::tunnel::RelayMeters;
use serde_json::json;

use super::{HEAD_MAX, Relay, http_host, sni, tunnelled};

/// A TLS record holding a `ClientHello` that names `host` (SNI), with one other extension first.
pub(crate) fn client_hello(host: &str) -> Vec<u8> {
    let name = host.as_bytes();
    let name_len = u16::try_from(name.len()).unwrap();
    let mut sni = Vec::new();
    sni.extend_from_slice(&(name_len + 3).to_be_bytes()); // the list
    sni.push(0); // a host name
    sni.extend_from_slice(&name_len.to_be_bytes());
    sni.extend_from_slice(name);
    let mut extensions = Vec::new();
    // supported_versions (43): TLS 1.3, before the name.
    extensions.extend_from_slice(&[0, 43, 0, 3, 2, 3, 4]);
    extensions.extend_from_slice(&[0, 0]);
    extensions.extend_from_slice(&u16::try_from(sni.len()).unwrap().to_be_bytes());
    extensions.extend_from_slice(&sni);
    let mut body = vec![3, 3];
    body.extend_from_slice(&[7; 32]); // random
    body.push(0); // no session id
    body.extend_from_slice(&[0, 2, 0x13, 0x01]); // one suite
    body.extend_from_slice(&[1, 0]); // no compression
    body.extend_from_slice(&u16::try_from(extensions.len()).unwrap().to_be_bytes());
    body.extend_from_slice(&extensions);
    let len = u32::try_from(body.len()).unwrap().to_be_bytes();
    let mut handshake = vec![1, len[1], len[2], len[3]];
    handshake.extend_from_slice(&body);
    let mut record = vec![0x16, 3, 1];
    record.extend_from_slice(&u16::try_from(handshake.len()).unwrap().to_be_bytes());
    record.extend_from_slice(&handshake);
    record
}

/// The relay routes TLS by the handshake's name: read whole, bit by bit, or across two records;
/// what is not a handshake, or names no host, is refused.
#[test]
fn the_sni_of_a_client_hello_names_the_host() {
    let hello = client_hello("Web.Shop.Ever.APP.");
    assert_eq!(sni(&hello), Ok(Some("web.shop.ever.app".into())));
    for cut in [0, 3, 5, 9, hello.len() - 1] {
        assert_eq!(sni(&hello[..cut]), Ok(None), "cut at {cut}");
    }
    // The same handshake split into two records.
    let handshake = &hello[5..];
    let (a, b) = handshake.split_at(20);
    let mut split = Vec::new();
    for part in [a, b] {
        split.extend_from_slice(&[0x16, 3, 1]);
        split.extend_from_slice(&u16::try_from(part.len()).unwrap().to_be_bytes());
        split.extend_from_slice(part);
    }
    assert_eq!(sni(&split), Ok(Some("web.shop.ever.app".into())));
    assert!(sni(b"GET / HTTP/1.1\r\n").is_err());
    // A Postgres SSLRequest (the classic preamble): no handshake, no name.
    assert!(sni(&[0, 0, 0, 8, 4, 210, 22, 47]).is_err());
    assert!(sni(&vec![0x16; HEAD_MAX + 10]).is_err());
}

/// A plain request names its host with `Host`, port and case aside; a head that never ends, or
/// names no host, is refused.
#[test]
fn the_host_header_names_the_host() {
    assert_eq!(
        http_host(b"GET /.well-known/acme-challenge/x HTTP/1.1\r\nUser-Agent: a\r\nhost: Web.Test:8080\r\n\r\n"),
        Ok(Some("web.test".into()))
    );
    assert_eq!(
        http_host(b"GET / HTTP/1.1\r\nHost: [2001:db8::1]:80\r\n\r\n"),
        Ok(Some("2001:db8::1".into()))
    );
    assert_eq!(http_host(b"GET / HTTP/1.1\r\nHost: web.test"), Ok(None));
    assert!(http_host(b"GET / HTTP/1.1\r\nAccept: */*\r\n\r\n").is_err());
    assert!(http_host(&vec![b'a'; HEAD_MAX]).is_err());
}

fn node(config: serde_json::Value, v4: &[&str]) -> TargetRow {
    let mut row = TargetRow::new("tgt_01home", TargetKind::Node, "home");
    row.config = config;
    row.addresses = PublicAddresses {
        v4: v4.iter().map(|a| (*a).to_owned()).collect(),
        v6: Vec::new(),
    };
    row
}

/// `relay` always tunnels, `direct` never, and by default a node tunnels when its agent reports
/// no public address.
#[test]
fn a_node_without_a_public_address_serves_through_the_relay() {
    assert!(tunnelled(&node(json!({}), &[])));
    assert!(!tunnelled(&node(json!({}), &["203.0.113.7"])));
    assert!(tunnelled(&node(
        json!({ "ingress": "relay" }),
        &["203.0.113.7"]
    )));
    assert!(!tunnelled(&node(json!({ "ingress": "direct" }), &[])));
    assert!(tunnelled(&node(json!({ "ingress": "auto" }), &[])));
}

/// A stream's token opens it once, and no other token does.
#[tokio::test]
async fn a_streams_token_opens_it_once() {
    let pool = sqlx::PgPool::connect_lazy("postgres://one@localhost/none").unwrap();
    let relay = Relay::new(TargetDirectory::new(), pool, RelayMeters::new());
    let _socket = relay.wait_for("s1", "the-token");
    assert!(relay.take("s1", "another").is_none());
    assert!(relay.take("s2", "the-token").is_none());
    assert!(relay.take("s1", "the-token").is_some());
    assert!(relay.take("s1", "the-token").is_none(), "once");
}

/// A tunnelled node's hosts point at the relay's name and at none of its addresses; a node
/// with public ingress keeps its addresses, and with no relay name a tunnelled one points nowhere.
#[test]
fn a_tunnelled_nodes_hosts_point_at_the_relay() {
    use ever_one_core::WorkspaceId;
    use ever_one_deploy_api::workload_target::Subject;

    let subject = Subject::new(WorkspaceId::new(), "prj_a", "env_a", "res_a");
    let routes = vec![("web".to_owned(), vec!["one-home.ever.app".to_owned()])];
    let relayed = node(json!({ "ingress": "relay" }), &["203.0.113.7"]);
    let serving = crate::edge::serving_routes(
        &subject,
        routes.clone(),
        &relayed,
        Some("one-relay.ever.co"),
    );
    assert_eq!(serving.relay.as_deref(), Some("one-relay.ever.co"));
    assert!(serving.v4.is_empty() && serving.v6.is_empty());
    let public = node(json!({}), &["203.0.113.7"]);
    let serving =
        crate::edge::serving_routes(&subject, routes.clone(), &public, Some("one-relay.ever.co"));
    assert_eq!(serving.relay, None);
    assert_eq!(serving.v4, ["203.0.113.7"]);
    let serving = crate::edge::serving_routes(&subject, routes, &node(json!({}), &[]), None);
    assert_eq!((serving.relay, serving.v4.len()), (None, 0));
}
