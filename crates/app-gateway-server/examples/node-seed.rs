//! Seeds a gateway's state folder for the node test of the edge sandbox (`runner-agent`, spec 088): the
//! pin and the sealing keys in `config/`, and in `store/` a store with the first document (the notes, on
//! port `<port>` behind the inner listener) and a person who signed in now. Writes the value of the app's
//! session on standard output. A helper of a test: it signs with a key it makes and forgets.
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    reason = "a helper program of a test"
)]

#[path = "../tests/running/mod.rs"]
mod running;

use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ever_one_app_gateway_core::{Decision, Entry, Event, Millis, Reach};
use ever_one_app_gateway_server::shell::Shell;
use ever_one_app_gateway_server::store::Store;
use ever_one_app_gateway_server::vault::Vault;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let state = std::path::PathBuf::from(args.next().expect("the state folder"));
    let port: u16 = args
        .next()
        .expect("the app's port")
        .parse()
        .expect("a port");
    let control = running::ControlPlane::new();
    let pin = control.pin();
    let pin = serde_json::json!({ "key": pin.key, "owner": pin.owner });
    std::fs::write(state.join("config/pin.json"), pin.to_string()).expect("the pin");
    let keys = format!("k1 {}\n", URL_SAFE_NO_PAD.encode([7_u8; 32]));
    std::fs::write(state.join("config/keys"), &keys).expect("the keys");

    let store = Store::file(&state.join("store/gateway.db"))
        .await
        .expect("the store");
    let mut settings = running::settings(&control);
    settings.reach = Reach::Node;
    settings.entry = Entry {
        local_socket: true,
        ranges: Vec::new(),
    };
    let vault = Vault::read("gtw_1", &keys).expect("the keys");
    let shell = Shell::new(settings, store.clone(), vault);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_millis();
    let now = Millis::try_from(now).expect("milliseconds");
    let (offer, mut parts) = control.offer(&running::document(1, port, "active"));
    let taken = shell.event(Event::Policy(offer), now, &mut parts).await;
    assert!(
        matches!(taken, Ok(Decision::PolicyTaken { version: 1, .. })),
        "{taken:?}"
    );
    let value = running::signed_in_at(&store, "ses_node", now).await;
    store.close().await;
    println!("{value}");
}
