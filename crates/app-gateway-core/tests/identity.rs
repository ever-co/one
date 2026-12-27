//! The token as an app checks it, with real ES256 keys (S2 section 4).
#![cfg(not(target_family = "wasm"))]
#![allow(clippy::unwrap_used, reason = "this is a test")]

mod world;

use std::collections::BTreeMap;

use ever_one_app_gateway_core::{Event, Millis};
use ever_one_crypto::es256::{Es256PublicKey, Es256Signer};
use serde_json::{Value, json};
use world::{Ask, DAY, HOME, MINUTE, NOTES, START, Signer, WIKI, World, field, part, settings};

/// The keys of a shell, by their thumbprints.
#[derive(Default)]
struct Real(BTreeMap<String, Es256Signer>);

impl Signer for Real {
    fn make(&mut self) -> (String, String, Vec<u8>) {
        let (_, key) = Es256Signer::generate().unwrap();
        let jwk = key.public().jwk("");
        let half = |name: &str| jwk[name].as_str().unwrap().to_owned();
        self.0.insert(key.public().thumbprint(), key);
        (half("x"), half("y"), b"sealed".to_vec())
    }

    fn sign(&self, key: &str, text: &str) -> Vec<u8> {
        self.0[key].sign(text.as_bytes()).unwrap().to_vec()
    }
}

/// An app that does what S2 section 4 tells apps to do, and nothing more.
struct App {
    audience: &'static str,
    keys: Vec<Value>,
    read_at: Option<Millis>,
    reads: u32,
}

impl App {
    fn new(audience: &'static str) -> Self {
        Self {
            audience,
            keys: Vec::new(),
            read_at: None,
            reads: 0,
        }
    }

    fn read_keys(&mut self, w: &mut World) {
        let reply = w.reply(Ask::get(&format!(
            "https://{HOME}/.well-known/ever-apps/jwks.json"
        )));
        let set: Value = serde_json::from_str(&reply.body).unwrap();
        self.keys.clone_from(set["keys"].as_array().unwrap());
        self.read_at = Some(w.now);
        self.reads += 1;
    }

    fn accepts(&mut self, w: &mut World, token: &str) -> Result<Value, &'static str> {
        let [head, claims, signature] = token.split('.').collect::<Vec<_>>()[..] else {
            return Err("form");
        };
        let header = part(token, 0);
        if header["alg"] != "ES256" {
            return Err("alg");
        }
        if header["typ"] != "ever-identity+jwt" {
            return Err("typ");
        }
        if self.read_at.is_none_or(|at| w.now - at >= 10 * MINUTE) {
            self.read_keys(w);
        }
        let key = self
            .keys
            .iter()
            .find(|key| key["kid"] == header["kid"])
            .ok_or("key")?;
        let signature = decoded(signature);
        let key = Es256PublicKey::from_jwk(key).unwrap();
        if !key.verifies(format!("{head}.{claims}").as_bytes(), &signature) {
            return Err("signature");
        }
        let claims = part(token, 1);
        let now = w.now / 1000;
        if claims["iss"] != "https://apps.example.com" {
            return Err("iss");
        }
        if claims["aud"] != self.audience {
            return Err("aud");
        }
        if claims["exp"].as_u64().unwrap() <= now || claims["nbf"].as_u64().unwrap() > now {
            return Err("time");
        }
        Ok(claims)
    }
}

fn decoded(text: &str) -> Vec<u8> {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text)
        .unwrap_or_default()
}

fn encoded(value: &Value) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.to_string())
}

fn token(w: &mut World, host: &str) -> String {
    let ask = w.as_person("per_ada", Ask::get(&format!("https://{host}/")));
    field(&w.passes(ask).fields, "X-Ever-Identity").unwrap()
}

#[test]
fn an_app_accepts_its_own_tokens_and_no_others() {
    let mut w = World::with(settings(), Box::new(Real::default()));
    let mut notes = App::new("app:app_notes:production");
    let good = token(&mut w, NOTES);
    let claims = notes.accepts(&mut w, &good).unwrap();
    assert_eq!(
        (&claims["sub"], &claims["roles"]),
        (&json!("per_ada"), &json!(["admin", "user"]))
    );

    let other = token(&mut w, WIKI);
    assert_eq!(
        notes.accepts(&mut w, &other),
        Err("aud"),
        "the token of another app"
    );
    w.change(|rules| rules.apps[0].environment = "preview:fix-1".into());
    let preview = token(&mut w, NOTES);
    assert_eq!(
        notes.accepts(&mut w, &preview),
        Err("aud"),
        "a preview at production"
    );

    let parts: Vec<&str> = good.split('.').collect();
    let mut admin = part(&good, 1);
    admin["roles"] = json!(["admin", "owner"]);
    let forged = format!("{}.{}.{}", parts[0], encoded(&admin), parts[2]);
    assert_eq!(notes.accepts(&mut w, &forged), Err("signature"));
    let none = encoded(&json!({ "alg": "none", "typ": "ever-identity+jwt" }));
    assert_eq!(
        notes.accepts(&mut w, &format!("{none}.{}.", parts[1])),
        Err("alg")
    );
    let mut header = part(&good, 0);
    header["typ"] = json!("at+jwt");
    let typ = format!("{}.{}.{}", encoded(&header), parts[1], parts[2]);
    assert_eq!(notes.accepts(&mut w, &typ), Err("typ"));
    let stranger = World::with(settings(), Box::new(Real::default()));
    let mut stranger = stranger;
    let foreign = token(&mut stranger, NOTES);
    assert_eq!(
        notes.accepts(&mut w, &foreign),
        Err("key"),
        "another gateway of the same name"
    );

    w.now += 2 * MINUTE;
    assert_eq!(
        notes.accepts(&mut w, &good),
        Err("time"),
        "replayed two minutes later"
    );
}

/// A-H67-27: over a year, with an app that reads the key set every ten minutes and is asked at the worst
/// moments, right before and after each change.
#[test]
fn a_change_of_keys_costs_no_app_a_request() {
    let mut w = World::with(settings(), Box::new(Real::default()));
    let mut notes = App::new("app:app_notes:production");
    let mut signers = std::collections::BTreeSet::new();
    while w.now < START + 365 * DAY {
        let before = token(&mut w, NOTES);
        signers.insert(part(&before, 0)["kid"].to_string());
        notes.accepts(&mut w, &before).unwrap();
        w.now += MINUTE;
        w.event(Event::Timer);
        assert!(
            notes.accepts(&mut w, &before).is_ok(),
            "a token made a minute ago"
        );
        let after = token(&mut w, NOTES);
        notes.accepts(&mut w, &after).unwrap();
        // The session is used, and time goes on by a little more than a day.
        w.now += DAY + 17 * MINUTE;
        w.event(Event::Timer);
    }
    assert_eq!(signers.len(), 5, "90 days each");
}

/// Decision 59: a withdrawn key is worth nothing as soon as an app reads the key set again.
#[test]
fn a_withdrawn_key_is_dead_after_ten_minutes_at_the_latest() {
    let mut w = World::with(settings(), Box::new(Real::default()));
    let mut notes = App::new("app:app_notes:production");
    let stolen = token(&mut w, NOTES);
    notes.accepts(&mut w, &stolen).unwrap();
    world::scenes::withdraw_first_key(&mut w);
    let next = token(&mut w, NOTES);
    assert_ne!(part(&next, 0)["kid"], part(&stolen, 0)["kid"]);
    assert_eq!(
        notes.accepts(&mut w, &next),
        Err("key"),
        "not read yet: an app may ask once more"
    );
    notes.read_keys(&mut w);
    notes.accepts(&mut w, &next).unwrap();
    assert_eq!(notes.accepts(&mut w, &stolen), Err("key"));
}
