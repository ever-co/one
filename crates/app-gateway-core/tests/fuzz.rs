//! Broken and hostile input for everything the core reads: the head of a request, paths, cookies, return
//! addresses, tokens, forms. Nothing may crash, and what is let through must be in its one
//! normal form. The input is made from pieces that mean something to the rules, in an order that a fixed
//! number decides, so a failure can be repeated. `FUZZ_ROUNDS` sets how many.
#![allow(clippy::unwrap_used, reason = "this is a test")]

mod world;

use ever_one_app_gateway_core::{Decision, Event, Fields, Offer, Part, Peer};
use serde_json::json;
use world::documents::{begin, document, part_of, sealed};
use world::local::{sends, something_waits, takes_the_next};
use world::{Ask, HOME, NOTES, START, WIKI, World, claims, field};

/// Numbers that look random and are the same in every run (splitmix64).
struct Dice(u64);

impl Dice {
    fn number(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, end: usize) -> usize {
        usize::try_from(self.number() % end as u64).unwrap()
    }

    fn one<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.below(of.len())]
    }

    /// A text of up to `most` pieces, sometimes with a stray byte between them.
    fn text(&mut self, pieces: &[&str], most: usize) -> String {
        let mut text = String::new();
        for _ in 0..=self.below(most) {
            text.push_str(self.one(pieces));
            if self.below(9) == 0 {
                text.push(char::from(u8::try_from(self.below(256)).unwrap()));
            }
        }
        text
    }
}

fn rounds() -> u64 {
    let set = std::env::var("FUZZ_ROUNDS")
        .ok()
        .and_then(|n| n.parse().ok());
    set.unwrap_or(20_000)
}

const PATH: &[&str] = &[
    "/",
    "//",
    "..",
    ".",
    "%2e",
    "%2E%2e",
    "%2f",
    "%5c",
    "\\",
    ";",
    "%3b",
    "%00",
    "%",
    "%2",
    "%25",
    "%zz",
    "a",
    "A",
    "share",
    "share/",
    "events",
    "Events",
    "hooks",
    ".ever",
    "/.ever/",
    "/.ever/session",
    "comments",
    "~",
    "%7e",
    "ü",
    "%c3%bc",
    "?",
    "#",
    " ",
    "*",
    "|",
    "\u{202e}",
];
const COOKIE: &[&str] = &[
    "__Host-ever_app",
    "__Host-ever_home",
    "__Host-ever_state",
    "__Secure-ever_x",
    "__host-ever_app",
    "=",
    ";",
    "; ",
    ",",
    "a",
    "a=b",
    "\"",
    " ",
    "notes.example.com-per_ada",
    "home-per_ada",
    "1797667200000.x",
    "ever_app_local",
];
const NAME: &[&str] = &[
    "X-Ever-Identity",
    "X_Ever_Identity",
    "x-ever-",
    "X-Ever-Client-IP",
    "Connection",
    "Upgrade",
    "Cookie",
    "Host",
    "Authorization",
    "Origin",
    "Sec-Fetch-Site",
    "Sec-Fetch-Mode",
    "Accept",
    "X-Forwarded-For",
    "X_Forwarded_Host",
    "Forwarded",
    "Transfer-Encoding",
    "Content-Type",
    "X-User",
    "X-HTTP-Method-Override",
    "",
    " ",
    ":",
    "é",
    "-",
    "_",
    "Access-Control-Request-Method",
    "Access-Control-Request-Headers",
    "X-Ever-Form-Token",
    "Accept-Language",
];
const VALUE: &[&str] = &[
    "Bearer ",
    "bearer",
    "Basic ",
    "evg_",
    "evg_x",
    "ZXZnX2FiYzp4",
    "https://",
    "http://",
    NOTES,
    WIKI,
    HOME,
    ":443",
    "null",
    "same-origin",
    "cross-site",
    "navigate",
    "text/html",
    "websocket",
    "close, X-User",
    ",",
    "1.2.3.4",
    "::1",
    "application/json",
    "token=",
    "GET",
    "\r\n",
    "\0",
    "ÿ",
    "forged",
];
const QUERY: &[&str] = &[
    "app=",
    "&app=notes.example.com",
    "&return=",
    "%2F",
    "%2F%2Fevil.test",
    "%5C",
    "/%5Cevil",
    "&state=",
    "&code=",
    "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
    "%",
    "%zz",
    "%ff",
    "&",
    "=",
    "+",
    "a",
    "evil.test",
    "https:",
];

fn method(dice: &mut Dice) -> &'static str {
    dice.one(&[
        "GET", "GET", "HEAD", "OPTIONS", "POST", "PUT", "DELETE", "CONNECT", "TRACE", "get", "",
        "X Y",
    ])
}

/// Whether a path is the gateway's own.
fn is_ours(path: &str) -> bool {
    let rest = path.strip_prefix("/.ever");
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || rest.starts_with("%2F"))
}

/// What the most forgiving server makes of a path: no empty parts, no parameters, no letter case.
fn forgiving(path: &str) -> Vec<String> {
    let low = path.to_lowercase().replace("%2f", "/").replace("%3b", ";");
    let parts = low
        .split('/')
        .map(|part| part.split(';').next().unwrap_or_default());
    parts
        .filter(|part| !part.is_empty())
        .map(Into::into)
        .collect()
}

/// Whether one of the cookies in a `Cookie` field has a name of the gateway.
fn names_a_cookie_of_ours(text: &str) -> bool {
    let mut names = text.split(';').map(|pair| {
        pair.split('=')
            .next()
            .unwrap_or_default()
            .trim_matches([' ', '\t'])
    });
    names.any(|name| name.starts_with("__Host-ever_") || name.starts_with("__Secure-ever_"))
}

/// What a right request to an app looks like, whatever came in.
fn check(decision: &Decision, at: &str) {
    let forward = match decision {
        Decision::Answer(reply) => {
            assert!((200..=599).contains(&reply.status), "{at}");
            assert_ne!(reply.status, 500, "{at}: a defect");
            if let Some(to) = field(&reply.fields, "Location") {
                let home = to.starts_with(
                    "https://apps.example.com/authorize?app=notes.example.com&return=%2F",
                ) || to.starts_with(
                    "https://apps.example.com/authorize?app=wiki.example.com&return=%2F",
                );
                let app = [NOTES, WIKI]
                    .iter()
                    .any(|host| to.starts_with(&format!("https://{host}/.ever/session?")));
                let page = to.starts_with('/') && !to.starts_with("//") && !to.contains('\\');
                assert!(home || app || page, "{at}: sent to {to}");
            }
            return;
        }
        Decision::Forward(forward) | Decision::Upgrade(forward) => forward,
        other => panic!("{at}: {other:?}"),
    };
    let path = &forward.path;
    assert!(
        path.starts_with('/') && !path.contains(['\\', '\0', ' ', '#', '?']),
        "{at}: {path}"
    );
    assert!(
        path.split('/').all(|part| part != "." && part != ".."),
        "{at}: {path}"
    );
    assert!(!is_ours(path), "{at}: {path}");
    let once = [
        "X-Ever-Identity",
        "X-Forwarded-Host",
        "X-Forwarded-Proto",
        "X-Ever-Request-Id",
    ];
    for name in once {
        assert!(field(&forward.fields, name).is_some(), "{at}: {name}");
    }
    let said = claims(forward);
    assert_eq!(
        said["aud"],
        format!("app:{}:production", forward.open.app),
        "{at}"
    );
    assert_eq!(
        said["kind"] == "person",
        forward.open.session.is_some(),
        "{at}"
    );
    for (name, value) in &forward.fields {
        let name = name.to_lowercase().replace('_', "-");
        let own = once.iter().any(|own| own.eq_ignore_ascii_case(&name));
        assert!(
            own || !name.starts_with("x-ever-") || name == "x-ever-client-ip",
            "{at}: {name}"
        );
        assert!(
            !matches!(
                name.as_str(),
                "host" | "connection" | "forwarded" | "transfer-encoding"
            ),
            "{at}: {name}"
        );
        let text = String::from_utf8_lossy(&value.0);
        assert!(
            name != "cookie" || !names_a_cookie_of_ours(&text),
            "{at}: {text}"
        );
        assert!(
            name != "authorization" || !text.split(' ').any(|word| word.starts_with("evg_")),
            "{at}: {text}"
        );
    }
}

fn ada(w: &mut World) {
    for host in [NOTES, WIKI] {
        drop(w.as_person("per_ada", Ask::get(&format!("https://{host}/"))));
    }
    w.signed_in_at_home("per_ada");
}

/// The head of a request: hosts, methods, names and values of fields, and the peer.
#[test]
fn heads() {
    let mut dice = Dice(1);
    let mut w = World::new();
    ada(&mut w);
    for round in 0..rounds() {
        let mut ask = Ask::get("https://x/");
        ask.0.host = match dice.below(6) {
            0 => dice.text(VALUE, 3),
            1 => HOME.into(),
            2 => WIKI.into(),
            _ => NOTES.into(),
        };
        ask.0.method = method(&mut dice).into();
        ask.0.path = if dice.below(2) == 0 {
            "/".into()
        } else {
            format!("/{}", dice.text(PATH, 3))
        };
        if dice.below(2) == 0 {
            ask = ask.with(
                "Cookie",
                "__Host-ever_app=notes.example.com-per_ada; theme=dark",
            );
        }
        for _ in 0..dice.below(6) {
            let name = if dice.below(5) == 0 {
                dice.text(NAME, 2)
            } else {
                dice.one(NAME).to_owned()
            };
            ask = ask.with(&name, &dice.text(VALUE, 3));
        }
        if dice.below(8) == 0 {
            ask.0
                .fields
                .push(("X-Bytes".into(), vec![0xff, 0xfe, 0].into()));
        }
        ask.0.peer = match dice.below(3) {
            0 => Peer::LocalSocket,
            1 => Peer::Address(dice.text(VALUE, 2)),
            _ => Peer::Address("203.0.113.7".into()),
        };
        let at = format!("round {round}: {:?}", ask.0);
        check(&w.quiet(ask), &at);
    }
}

/// Paths: what an app gets is what was decided on, so deciding on it again changes nothing.
#[test]
fn paths() {
    let mut dice = Dice(2);
    let mut w = World::new();
    ada(&mut w);
    let mut passed = 0;
    for round in 0..rounds() {
        let path = format!("/{}", dice.text(PATH, 6));
        let ask = |path: &str| {
            let mut ask = Ask::get(&format!("https://{NOTES}/"));
            ask.0.path = path.into();
            ask.with("Cookie", "__Host-ever_app=notes.example.com-per_ada")
        };
        let at = format!("round {round}: {path}");
        let decision = w.quiet(ask(&path));
        check(&decision, &at);
        if let Decision::Forward(forward) = decision {
            passed += 1;
            let Decision::Forward(again) = w.quiet(ask(&forward.path)) else {
                panic!("{at}: its normal form is judged otherwise");
            };
            assert_eq!(again.path, forward.path, "{at}");
            assert_ne!(forgiving(&forward.path), ["events"], "{at}: closed");
        }
    }
    assert!(passed > 100, "the input is not only refused: {passed}");
}

/// Cookies: no session but the right one opens anything, and the app never sees one.
#[test]
fn cookies() {
    let mut dice = Dice(3);
    let mut w = World::new();
    ada(&mut w);
    for round in 0..rounds() {
        let mut ask = Ask::get(&format!(
            "https://{NOTES}/{}",
            dice.one(&["", "share/a", ".ever/sign-out"])
        ));
        for _ in 0..=dice.below(2) {
            ask = ask.with("Cookie", &dice.text(COOKIE, 8));
        }
        let sent: Vec<String> = ask
            .0
            .fields
            .iter()
            .filter_map(|(_, v)| v.text().map(Into::into))
            .collect();
        let at = format!("round {round}: {sent:?}");
        let decision = w.quiet(ask);
        check(&decision, &at);
        if let Decision::Forward(forward) = decision
            && forward.open.session.is_some()
        {
            let right = "__Host-ever_app=notes.example.com-per_ada";
            assert_eq!(
                sent.iter()
                    .map(|text| text.replace([' ', '\t'], "").matches(right).count())
                    .sum::<usize>(),
                1,
                "{at}"
            );
        }
    }
}

/// Return addresses, codes and states: the home sends nobody to another site.
#[test]
fn return_addresses() {
    let mut dice = Dice(4);
    let mut w = World::new();
    ada(&mut w);
    for round in 0..rounds() {
        let (host, path) = if dice.below(2) == 0 {
            (HOME, "/authorize")
        } else {
            (NOTES, "/.ever/session")
        };
        let query = dice.text(QUERY, 8);
        let mut ask = Ask::get(&format!("https://{host}{path}"));
        ask.0.query = Some(query.clone());
        // A minute per try: this is not about the limit.
        w.now += world::MINUTE;
        let session = format!("__Host-ever_home=home-per_ada; __Host-ever_state={START}.x");
        check(
            &w.quiet(ask.with("Cookie", &session)),
            &format!("round {round}: {query}"),
        );
    }
}

/// Answers of an app: whatever it says, no cookie of the gateway and no foreign reader.
#[test]
fn answers() {
    let mut dice = Dice(5);
    let mut w = World::new();
    ada(&mut w);
    let names = [
        "Set-Cookie",
        "set-cookie",
        "Access-Control-Allow-Origin",
        "Access-Control-Allow-Credentials",
        "Vary",
        "Content-Security-Policy",
        "X-Frame-Options",
        "Location",
        "",
    ];
    // No parser hands over a line break or a zero byte inside a value.
    let values = [
        "__Host-ever_app=x",
        "; Domain=example.com",
        "; Path=/",
        "a=b",
        "*",
        "true",
        "https://evil.test",
        "Origin",
        "frame-ancestors *",
        ";",
        ",",
        " ",
        "\t",
        "\u{a0}",
    ];
    let ask = w.as_person("per_ada", Ask::get(&format!("https://{NOTES}/")));
    let got = w.passes(ask.from("https://evil.test"));
    for round in 0..rounds() {
        let mut fields = Fields::new();
        for _ in 0..dice.below(6) {
            fields.push((dice.one(&names).into(), dice.text(&values, 4).into()));
        }
        for (name, value) in w.core.answer(&got.rules, &fields) {
            let text = value.text().unwrap_or_default();
            let at = format!("round {round}: {name}: {text}");
            if name.eq_ignore_ascii_case("set-cookie") {
                assert!(
                    !names_a_cookie_of_ours(text.split(';').next().unwrap())
                        && !text.to_lowercase().contains("domain="),
                    "{at}"
                );
            }
            assert!(
                !name.eq_ignore_ascii_case("access-control-allow-origin") || text == "*",
                "{at}"
            );
            assert!(
                !name.eq_ignore_ascii_case("access-control-allow-credentials"),
                "{at}"
            );
        }
    }
}

/// Documents with broken bytes, signed all the same: the key of a control plane signs what that one wrote.
/// Whatever is wrong, the one before stays in force, and a document that is taken is read again after a
/// new start.
#[test]
fn documents() {
    let mut dice = Dice(6);
    let mut w = World::new();
    begin(&mut w);
    let page = format!("https://{NOTES}/share/a");
    let (mut version, mut refused) = (1, 0);
    for round in 0..rounds() / 10 {
        let mut text = serde_json::to_string(&document(version + 1)).unwrap();
        // Values change places, and now and then a byte is lost or another one stands there.
        for _ in 0..dice.below(3) {
            let words: Vec<&str> = text.split('"').collect();
            let (a, b) = (dice.below(words.len()), dice.below(words.len()));
            let mut words = words;
            if dice.below(2) == 0 {
                words.swap(a, b);
            } else {
                words[a] = dice.one(VALUE);
            }
            text = words.join("\"");
        }
        let mut bytes = text.into_bytes();
        if dice.below(4) == 0 {
            let at = dice.below(bytes.len());
            bytes[at] = u8::try_from(dice.below(256)).unwrap();
        }
        let part: Part = part_of(&bytes);
        let head = format!(
            r#"{{"gateway":"gtw_1","kind":"policy","parts":["{}"],"protocol":1,"size":{},"version":{}}}"#,
            part.digest,
            bytes.len(),
            version + 1
        );
        let mut head = head.into_bytes();
        if dice.below(6) == 0 {
            let at = dice.below(head.len());
            head[at] = u8::try_from(dice.below(256)).unwrap();
        }
        w.parts = vec![part];
        let offer: Offer = sealed(head, "1");
        let before = w.store.policy.clone();
        match w.event(Event::Policy(offer)) {
            Decision::PolicyTaken { version: taken, .. } => {
                assert_eq!(taken, version + 1, "round {round}");
                version = taken;
                w.start_again();
                let read = w.event(Event::Timer);
                assert!(matches!(read, Decision::Rest), "round {round}: {read:?}");
            }
            Decision::PolicyRefused { .. } => {
                refused += 1;
                assert_eq!(w.store.policy, before, "round {round}");
            }
            other => panic!("round {round}: {other:?}"),
        }
        let _ = w.quiet(Ask::get(&page));
    }
    assert!(
        version > 10 && refused > 10,
        "{version} taken, {refused} refused"
    );
}

/// What a page of the administrators sends to change the policy, whole and broken. A refusal changes nothing,
/// a yes opens nothing but what waited, and whoever sends it can still come in.
#[test]
fn changes() {
    let mut dice = Dice(7);
    let mut w = World::new();
    something_waits(&mut w);
    let (mut done, mut refused) = (0, 0);
    for round in 0..rounds() / 40 {
        let before = w.store.policy.clone().unwrap();
        let waiting: Vec<_> = before.local.waiting.iter().map(|one| &one.what).collect();
        let one = waiting.get(dice.below(4));
        let (path, body) = match dice.below(6) {
            0 => ("policy/accept", json!({ "accept": waiting })),
            1 => ("policy/accept", json!({ "accept": [one] })),
            2 => (
                "policy/confirm",
                json!({ "on": dice.below(3) > 0, "accept": waiting }),
            ),
            3 => (
                "people/remove",
                json!({ "person": dice.one(&["per_ada", "per_ben", "per_x", ""]) }),
            ),
            4 => (
                "apps/close",
                json!({ "app": dice.one(&["app_wiki", "app_notes", "x"]), "environment": "production" }),
            ),
            _ => ("policy/confirm", json!({ "on": true })),
        };
        let mut body = body.to_string().into_bytes();
        if dice.below(3) == 0 {
            let at = dice.below(body.len());
            body[at] = u8::try_from(dice.below(256)).unwrap();
        }
        if dice.below(9) == 0 {
            body.truncate(dice.below(body.len()));
        }
        let said = String::from_utf8_lossy(&body).into_owned();
        let status = sends(&mut w, path, body);
        let after = w.store.policy.clone().unwrap();
        let at = format!("round {round}: {path} {said}: {status}");
        if status == 200 {
            done += 1;
            assert_eq!(after.revision, before.revision + 1, "{at}");
            let mut opened = after.local.opened.iter().filter(|one| one.since == w.now);
            assert!(opened.all(|one| waiting.contains(&&one.what)), "{at}");
        } else {
            refused += 1;
            // Every signed document in this scene names Ben in admins.
            // Even while his promotion waits, the issuer may know he is
            // the owner's account. No other change should return 403.
            if status == 403 {
                assert_eq!(path, "people/remove", "{at}");
                let asked: serde_json::Value = serde_json::from_str(&said).unwrap();
                assert_eq!(asked, json!({"person":"per_ben"}), "{at}");
            } else {
                assert!(status == 400 || status == 404, "{at}");
            }
            assert_eq!(after, before, "{at}");
        }
        w.now += 1_000;
        // Now and then a document comes that opens something again.
        if dice.below(5) == 0 {
            takes_the_next(&mut w, after.version + 1);
        }
    }
    assert!(done > 50 && refused > 50, "{done} done, {refused} refused");
}
