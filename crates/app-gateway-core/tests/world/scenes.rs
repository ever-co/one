//! The scenes: what S2 section 9 asks for, as far as the core decides it. Each one checks what it shows,
//! and the whole exchange is compared with the record in `fixtures/traces`.

use ever_one_app_gateway_core::{
    App, AppState, Decision, FieldValue, Fields, Forward, Peer, PlainFields, Reach, Settings,
    Trouble, Upstream,
};
use serde_json::json;

use super::{
    Ask, DAY, HOME, MINUTE, NOTES, START, WIKI, World, claims, documents, field, local, part,
};

pub type Scene = fn(&mut World);

pub const SCENES: [(&str, Scene); 64] = [
    ("hosts", hosts),
    ("hosts-without-a-policy", without_a_policy),
    ("hosts-after-a-rename", after_a_rename),
    ("names-from-outside", names_from_outside),
    ("names-plain-fields", plain_fields),
    ("names-on-a-node", on_a_node),
    ("caller-address", caller_address),
    ("paths", paths),
    ("paths-public", public_paths),
    ("preflight", preflight),
    ("origins", origins),
    ("upgrades", only_a_web_socket_is_an_upgrade),
    ("origins-on-a-public-route", origins_on_a_public_route),
    ("origins-of-an-answer", origins_of_an_answer),
    ("origins-of-what-is-open", origins_of_what_is_open),
    ("answers", answers),
    ("app-states", app_states),
    ("app-read-only", app_read_only),
    ("tokens-of-the-gateway", tokens_of_the_gateway),
    ("tokens-identity", identity_tokens),
    ("tokens-key-withdrawn", key_withdrawn),
    ("tokens-key-withdrawn-meanwhile", key_withdrawn_meanwhile),
    ("sessions-one-sign-in-two-apps", one_sign_in_two_apps),
    ("sessions-code-used-wrongly", code_used_wrongly),
    ("sessions-return-paths", return_paths),
    ("sessions-doubled-cookies", doubled_cookies),
    ("sessions-lifetime", lifetime),
    ("sessions-sign-out", sign_out),
    ("sessions-removed-person", removed_person),
    ("sessions-ended-elsewhere", ended_elsewhere),
    ("sessions-after-a-restart", after_a_restart),
    ("sessions-admin-by-group", admin_by_group),
    ("sessions-public-app", public_app),
    ("sessions-stated-groups", stated_groups),
    ("own-pages", own_pages),
    ("store-away", store_away),
    ("floods", floods),
    ("policy-taken", documents::taken),
    ("policy-refused", documents::refused),
    ("policy-after-a-restart", documents::after_a_restart),
    ("policy-two-copies", documents::two_copies),
    ("policy-people", documents::people),
    ("policy-old-hosts", documents::old_hosts),
    ("policy-held-hosts", documents::held_hosts),
    ("policy-swapped-hosts", documents::swapped_hosts),
    ("policy-no-host-yet", documents::no_host_yet),
    ("policy-unreadable", documents::unreadable),
    ("policy-too-old", documents::too_old),
    ("policy-subjects", documents::subjects),
    ("policy-entries", documents::entries),
    ("policy-routes", local::routes),
    ("local-openings-are-shown", local::openings_are_shown),
    ("local-confirm", local::confirm),
    ("local-waits-seven-days", local::waits_seven_days),
    ("local-confirm-off", local::confirm_off),
    ("local-changed-meanwhile", local::changed_meanwhile),
    ("local-person-removed", local::person_removed),
    ("local-whom-to-remove", local::whom_to_remove),
    ("local-app-closed", local::app_closed),
    ("local-store-began-anew", local::store_began_anew),
    ("local-refusals", local::refusals),
    ("local-who-may", local::who_may),
    ("local-shared-route", local::shared_route),
    ("local-app-comes-back", local::app_comes_back),
];

fn https(host: &str, path: &str) -> String {
    format!("https://{host}{path}")
}

fn hosts(w: &mut World) {
    for host in [
        NOTES,
        "NOTES.example.com",
        "notes.example.com.",
        "notes.example.com:443",
    ] {
        let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/")));
        let mut ask = ask;
        ask.0.host = host.into();
        assert_eq!(w.passes(ask).host, NOTES, "{host}");
    }
    let unknown = (404, "app_not_found".to_owned());
    for host in [
        "other.example.com",
        "example.com",
        "",
        "notes.example.com.evil.test",
    ] {
        let ask = Ask::get("https://x/").with("X-Forwarded-Host", NOTES);
        let mut ask = ask.with("Forwarded", "host=notes.example.com");
        ask.0.host = host.into();
        assert_eq!(
            w.refusal(ask),
            unknown,
            "{host}: a forwarding field names no app"
        );
    }
    // Nothing of a request to an unknown host is judged: not its cookies, not its token.
    let twice = "__Host-ever_app=a; __Host-ever_app=b";
    let ask = Ask::get("https://other.example.com/%00").with("Cookie", twice);
    assert_eq!(
        w.refusal(ask.with("Authorization", "Bearer evg_x")),
        unknown
    );
}

fn without_a_policy(w: &mut World) {
    w.core.set_policy(None);
    for address in [
        https(NOTES, "/share/a"),
        https(HOME, "/"),
        "https://x.test/".into(),
    ] {
        assert_eq!(
            w.refusal(Ask::get(&address)),
            (503, "policy_refused".into()),
            "{address}"
        );
    }
}

fn after_a_rename(w: &mut World) {
    w.change(|rules| {
        rules.apps[0].host = "papers.example.com".into();
        rules.moved.insert(NOTES, "papers.example.com");
        rules.gone.insert("old.example.com");
    });
    let reply = w.reply(Ask::post(&https(NOTES, "/a/%7eb?c=d")));
    assert_eq!(reply.status, 308, "the method stays");
    let to = field(&reply.fields, "Location").unwrap();
    assert_eq!(to, "https://papers.example.com/a/~b?c=d");
    let gone = w.refusal(Ask::get("https://old.example.com/"));
    assert_eq!(gone, (410, "app_gone".into()));
}

/// Every name that may not come from outside, and those that may.
fn names_from_outside(w: &mut World) {
    let dropped = [
        "X-Ever-Identity",
        "X_Ever_Identity",
        "x-ever-identity",
        "X-Ever-Request-Id",
        "X-Ever-Account",
        "X-Ever-Route",
        "X-Ever-Gateway-New",
        "X-Ever-Subject",
        "X-Ever-Wake",
        "Forwarded",
        "X-Forwarded-Host",
        "X-Forwarded-Proto",
        "X-Forwarded-Prefix",
        "X_Forwarded_For",
        "X-Real-IP",
        "CF-Connecting-IP",
        "True-Client-IP",
        "X-Original-URL",
        "X-Rewrite-URL",
        "Proxy",
        "Keep-Alive",
        "Transfer-Encoding",
        "Cloudflare-Workers-Version-Overrides",
        "X-Named",
        "Bad.Name",
    ];
    let mut ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/")));
    for name in dropped {
        ask = ask.with(name, "forged");
    }
    let ask = ask
        .with("Connection", "close, X-Named")
        .with("X-Ever-Client-IP", "kept")
        .with("X-Ever-Signature-256", "kept")
        .with("X-Ever-Works-Trigger", "kept")
        .with("Accept-Language", "kept");
    let got = w.passes(ask);
    let forged: Vec<_> = got
        .fields
        .iter()
        .filter(|(_, v)| v.text() == Some("forged"))
        .collect();
    assert!(forged.is_empty(), "{forged:?}");
    assert_eq!(
        got.fields
            .iter()
            .filter(|(_, v)| v.text() == Some("kept"))
            .count(),
        4
    );
    assert_eq!(field(&got.fields, "X-Forwarded-Host").unwrap(), NOTES);
    assert_eq!(field(&got.fields, "X-Forwarded-Proto").unwrap(), "https");
    assert!(
        field(&got.fields, "X-Ever-Request-Id")
            .unwrap()
            .starts_with("req_")
    );
    assert!(field(&got.fields, "Connection").is_none());
}

/// On a node (decision 8) the app is behind the edge proxy's inner listener, which picks its route by a field
/// that only the gateway sends: the app's id. The same name from outside is gone, and a plain process sends
/// none.
fn on_a_node(w: &mut World) {
    let routes = |reach: Reach, w: &mut World| {
        w.restart(Settings {
            reach,
            ..super::settings()
        });
        w.change(|rules| {
            for app in &mut rules.apps {
                app.to = Upstream::Port(20_001);
            }
        });
        let ask = Ask::get(&https(NOTES, "/")).with("X-Ever-Route", "app_wiki");
        let ask = w.as_person("per_ada", ask);
        let got = w.passes(ask);
        assert_eq!(got.to, Upstream::Port(20_001));
        let named = |field: &&(String, FieldValue)| field.0.eq_ignore_ascii_case("x-ever-route");
        got.fields
            .iter()
            .filter(named)
            .filter_map(|(_, value)| value.text().map(str::to_owned))
            .collect::<Vec<_>>()
    };
    assert_eq!(routes(Reach::Node, w), ["app_notes"]);
    assert_eq!(routes(Reach::Machine, w), [] as [String; 0]);
}

/// Mode `headers`: the names the app trusts are the gateway's, in every spelling.
fn plain_fields(w: &mut World) {
    w.change(|rules| {
        rules.apps[0].plain = PlainFields {
            user: Some("X-User".into()),
            email: Some("X-Mail".into()),
            name: Some("X-Name".into()),
            roles: Some("X-Roles".into()),
        };
    });
    let forged = |ask: Ask| {
        ask.with("X_User", "forged")
            .with("x-roles", "forged")
            .with("X-Mail", "forged")
    };
    let ask = w.as_person("per_ben", forged(Ask::get(&https(NOTES, "/"))));
    let got = w.passes(ask);
    let value = |name: &str| field(&got.fields, name).unwrap();
    assert_eq!(
        (value("X-User"), value("X-Mail")),
        ("per_ben".into(), "ben@example.com".into())
    );
    assert_eq!(
        (value("X-Name"), value("X-Roles")),
        ("BEN".into(), "editor,user".into())
    );
    assert!(field(&got.fields, "X_User").is_none());
    // Of nobody the app hears nothing, and nothing from outside either.
    let got = w.passes(forged(Ask::get(&https(NOTES, "/share/a"))));
    for name in ["X-User", "X_User", "X-Mail", "X-Name", "X-Roles"] {
        assert!(field(&got.fields, name).is_none(), "{name}");
    }
    assert_eq!(claims(&got)["kind"], "nobody");
}

fn caller_address(w: &mut World) {
    let address = |w: &mut World, peer: Peer, forwarded: &str| {
        let ask = Ask::get(&https(NOTES, "/share/a")).peer(peer);
        let got = w.passes(
            ask.with("X-Forwarded-For", forwarded)
                .with("X-Real-IP", "9.9.9.9"),
        );
        field(&got.fields, "X-Forwarded-For")
    };
    // No entry was named: what a client writes there is never believed.
    let peer = |text: &str| Peer::Address(text.into());
    assert_eq!(
        address(w, peer("203.0.113.7"), "1.2.3.4").as_deref(),
        Some("203.0.113.7")
    );
    assert_eq!(address(w, Peer::LocalSocket, "1.2.3.4"), None);

    let mut settings = super::settings();
    settings.entry.ranges = vec!["10.0.0.0/8".into()];
    settings.entry.local_socket = true;
    w.restart(settings);
    let behind = [
        (
            peer("10.0.0.1"),
            "6.6.6.6, 198.51.100.2",
            Some("198.51.100.2"),
        ),
        (peer("10.0.0.1"), "nonsense", Some("10.0.0.1")),
        (
            Peer::LocalSocket,
            "6.6.6.6, 198.51.100.2",
            Some("198.51.100.2"),
        ),
        (peer("203.0.113.7"), "6.6.6.6", Some("203.0.113.7")),
    ];
    for (from, forwarded, wanted) in behind {
        assert_eq!(address(w, from, forwarded).as_deref(), wanted);
    }
    // Apps made for the edge cloud read the address under that cloud's own names.
    w.restart(super::settings());
    w.change(|rules| rules.apps[0].to = Upstream::Binding("APP_NOTES".into()));
    let got = w.passes(Ask::get(&https(NOTES, "/share/a")).with("CF-Connecting-IP", "1.2.3.4"));
    for name in ["CF-Connecting-IP", "X-Real-IP", "X-Forwarded-For"] {
        assert_eq!(
            field(&got.fields, name).as_deref(),
            Some("203.0.113.7"),
            "{name}"
        );
    }
}

fn paths(w: &mut World) {
    let bad = [
        "/a%00",
        "/a\\b",
        "/a%5Cb",
        "/%zz",
        "/%",
        "/%252e",
        "/a/%2e%2e/b",
        "/..",
        "/a/../../b",
        "/share/a%2Fb",
        "/.ever%2Fx",
        // S2 section 1: a lenient server behind could take these for our own addresses.
        "//.ever/x",
        "/.EVER/x",
        "/.ever;a/x",
        "/a/..//.ever",
        "/a/..;/b",
        "/a/..%3Bx/b",
        "/ü",
    ];
    for path in bad {
        let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/")));
        let mut ask = ask;
        ask.0.path = path.into();
        assert_eq!(w.refusal(ask), (400, "bad_path".into()), "{path}");
    }
    for (path, wanted) in [
        ("/a/%7euser/%2f", "/a/~user/%2F"),
        ("/a//b/./c/../d", "/a//b/d"),
    ] {
        let ask = w.as_person("per_ada", Ask::get(&https(NOTES, path)));
        assert_eq!(
            w.passes(ask).path,
            wanted,
            "what is decided on is what is sent"
        );
    }
    // Only the gateway calls these, however they are written.
    for path in [
        "/events",
        "/EVENTS/",
        "//events",
        "/%65vents",
        "/events;x=1",
    ] {
        let ask = w.as_person("per_ada", Ask::post(&https(NOTES, path)));
        assert_eq!(w.refusal(ask), (404, "not_found".into()), "{path}");
    }
    let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/.ever/anything")));
    assert_eq!(w.refusal(ask), (404, "not_found".into()), "never the app's");
}

fn public_paths(w: &mut World) {
    let nobody = |w: &mut World, ask: Ask| claims(&w.passes(ask))["kind"].clone();
    for ask in [
        Ask::get(&https(NOTES, "/share/a")),
        Ask::new("HEAD", &https(NOTES, "/share/")),
        Ask::post(&https(NOTES, "/hooks")),
    ] {
        assert_eq!(nobody(w, ask), "nobody");
    }
    for ask in [
        Ask::get(&https(NOTES, "/share")),
        Ask::get(&https(NOTES, "/shared")),
        Ask::get(&https(NOTES, "/share%2Fa")),
        Ask::get(&https(NOTES, "/Share/a")),
        Ask::post(&https(NOTES, "/share/a")),
        Ask::get(&https(NOTES, "/hooks")),
    ] {
        assert_eq!(w.refusal(ask), (401, "sign_in_required".into()));
    }
    // A person stays a person on a public route, but not where the app checks its caller itself.
    let ask = w.as_person("per_ben", Ask::get(&https(NOTES, "/share/a")));
    let got = w.passes(ask);
    assert_eq!(claims(&got)["sub"], "per_ben");
    let own = Ask::post(&https(NOTES, "/hooks")).with("Authorization", "Bearer app-secret");
    let ask = w.as_person("per_ben", own.with("X-HTTP-Method-Override", "DELETE"));
    let got = w.passes(ask);
    assert_eq!(claims(&got)["kind"], "nobody", "a session is not looked at");
    assert_eq!(
        field(&got.fields, "Authorization").unwrap(),
        "Bearer app-secret"
    );
    assert!(field(&got.fields, "X-HTTP-Method-Override").is_none());
    // Somebody without a right is nobody there.
    let ask = w.as_person("per_cem", Ask::get(&https(NOTES, "/share/a")));
    assert_eq!(claims(&w.passes(ask))["kind"], "nobody");
}

/// The other app may call the notes; a partner's site is listed.
fn connected(w: &mut World) {
    w.change(|rules| {
        rules.peers.push(("app_notes", WIKI, START + DAY));
        rules.apps[0].foreign_origins = vec!["https://partner.test".into()];
    });
}

/// What a page of another origin has open ends with its permission: a new one would be refused then.
fn origins_of_what_is_open(w: &mut World) {
    let [own, wiki, partner] = [
        "https://notes.example.com",
        "https://wiki.example.com",
        "https://partner.test",
    ];
    connected(w);
    let open = |w: &mut World, path: &str, socket: bool, origin: &str| {
        let ask = w.as_person("per_ada", Ask::get(&https(NOTES, path)).from(origin));
        w.passes(if socket { ask.socket() } else { ask }).open
    };
    let ends = [
        (open(w, "/live", true, wiki), "cross_app_denied"),
        (open(w, "/live", true, partner), "origin_refused"),
        // The page reads this answer as long as it lasts.
        (open(w, "/live", false, wiki), "cross_app_denied"),
        // A new one would go on as nobody, and this one has a name.
        (open(w, "/share/a", true, wiki), "cross_app_denied"),
    ];
    let stays = [
        open(w, "/live", true, own),
        // A link there leads here. That page cannot read the answer, so it needed no permission.
        open(w, "/live", false, "https://evil.test"),
        w.passes(Ask::get(&https(NOTES, "/share/a")).socket().from(wiki))
            .open,
    ];
    w.now += MINUTE;
    for one in ends.iter().map(|(one, _)| one).chain(&stays) {
        assert!(matches!(w.still_open(one), Decision::Stay), "{one:?}");
    }
    w.change(|rules| {
        rules.peers.clear();
        rules.apps[0].foreign_origins.clear();
    });
    w.now += MINUTE;
    for (one, why) in &ends {
        let decision = w.still_open(one);
        let Decision::End { code } = decision else {
            panic!("{one:?}: {decision:?}")
        };
        assert_eq!(code, *why, "{one:?}");
    }
    for one in &stays {
        assert!(matches!(w.still_open(one), Decision::Stay), "{one:?}");
    }
}

fn preflight(w: &mut World) {
    let question = |origin: &str| {
        let ask = Ask::new("OPTIONS", &https(NOTES, "/private")).from(origin);
        ask.with("Access-Control-Request-Method", "PUT")
            .with("Access-Control-Request-Headers", "x-a")
    };
    let wiki = "https://wiki.example.com";
    assert_eq!(w.refusal(question(wiki)), (403, "cross_app_denied".into()));
    let listed = "https://partner.test";
    assert_eq!(w.refusal(question(listed)), (403, "origin_refused".into()));
    connected(w);
    for origin in [wiki, listed, "https://notes.example.com"] {
        let reply = w.reply(question(origin));
        assert_eq!(reply.status, 204, "{origin}");
        let value = |name: &str| field(&reply.fields, name);
        assert_eq!(
            value("Access-Control-Allow-Origin").as_deref(),
            Some(origin)
        );
        assert_eq!(
            value("Access-Control-Allow-Methods").as_deref(),
            Some("PUT")
        );
        assert!(value("Access-Control-Max-Age").is_none());
    }
    assert_eq!(w.refusal(question("https://evil.test")).0, 403);
    assert_eq!(w.refusal(question("null")).0, 403);
    // The app answers itself: the question goes on, without the person.
    w.change(|rules| rules.apps[0].answers_preflight = true);
    let ask = w.as_person("per_ada", question("https://evil.test"));
    let got = w.passes(ask);
    assert_eq!(claims(&got)["kind"], "nobody");
    // The calling page can read why it was refused.
    w.change(|rules| rules.apps[0].answers_preflight = false);
    for (origin, readable) in [(wiki, true), (listed, true), ("https://evil.test", false)] {
        let reply = w.reply(Ask::get(&https(NOTES, "/private")).from(origin));
        assert_eq!(reply.status, 401);
        let allowed = field(&reply.fields, "Access-Control-Allow-Origin");
        assert_eq!(allowed.as_deref() == Some(origin), readable, "{origin}");
        assert_eq!(field(&reply.fields, "Vary").as_deref(), Some("Origin"));
    }
}

fn origins(w: &mut World) {
    let post = |w: &mut World, from: &dyn Fn(Ask) -> Ask| {
        let ask = w.as_person("per_ada", Ask::post(&https(NOTES, "/save")));
        w.send(from(ask))
    };
    let code = |decision: Decision| match decision {
        Decision::Forward(_) | Decision::Upgrade(_) => "passes".to_owned(),
        Decision::Answer(reply) => {
            let body: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
            body["error"]["code"].as_str().unwrap().to_owned()
        }
        other => panic!("{other:?}"),
    };
    let from = |origin: &'static str| move |ask: Ask| ask.from(origin);
    let site = |site: &'static str| move |ask: Ask| ask.with("Sec-Fetch-Site", site);
    let check = |w: &mut World, from: &dyn Fn(Ask) -> Ask, wanted: &str| {
        assert_eq!(code(post(w, from)), wanted);
    };
    check(w, &from("https://notes.example.com"), "passes");
    check(w, &from("https://wiki.example.com"), "cross_app_denied");
    check(w, &from("http://notes.example.com"), "origin_refused");
    check(w, &from("https://notes.example.com:8443"), "origin_refused");
    check(w, &from("https://other.example.com"), "origin_refused");
    check(w, &from("https://partner.test"), "origin_refused");
    check(w, &from("null"), "origin_refused");
    check(w, &site("same-origin"), "passes");
    check(w, &site("none"), "passes");
    check(w, &site("same-site"), "origin_refused");
    check(w, &site("cross-site"), "origin_refused");
    check(w, &|ask| ask, "origin_refused");
    // A socket opens with GET, and is checked all the same.
    let socket = |w: &mut World, origin: &str| {
        let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/live")));
        code(w.send(ask.socket().from(origin)))
    };
    assert_eq!(socket(w, "https://notes.example.com"), "passes");
    assert_eq!(socket(w, "https://wiki.example.com"), "cross_app_denied");
    assert_eq!(socket(w, "https://evil.test"), "origin_refused");
    connected(w);
    check(w, &from("https://wiki.example.com"), "passes");
    check(w, &from("https://partner.test"), "passes");
    assert_eq!(socket(w, "https://wiki.example.com"), "passes");
    // A grant between two apps ends when it says so, also in the middle of a policy.
    w.now += DAY;
    check(w, &from("https://wiki.example.com"), "cross_app_denied");
}

/// Any other protocol would be a tunnel to the app past every check that follows. Without the field it is
/// a request like others.
fn only_a_web_socket_is_an_upgrade(w: &mut World) {
    let own = "https://notes.example.com";
    for (protocol, method) in [
        ("h2c", "GET"),
        ("websocket, h2c", "GET"),
        ("h2c", "POST"),
        ("websocket", "POST"),
        ("TLS/1.0", "GET"),
    ] {
        let ask = w.as_person("per_ada", Ask::new(method, &https(NOTES, "/live")));
        let ask = ask.with("Connection", "Upgrade, HTTP2-Settings");
        let ask = ask
            .with("Upgrade", protocol)
            .with("HTTP2-Settings", "AAMAAABk");
        let decision = w.send(ask.clone().from(own));
        let Decision::Forward(got) = decision else {
            panic!("{method} {protocol}: {decision:?}")
        };
        for name in ["Upgrade", "Connection", "HTTP2-Settings"] {
            assert!(
                field(&got.fields, name).is_none(),
                "{method} {protocol}: {name}"
            );
        }
        let foreign = w.send(ask.from("https://evil.test"));
        assert_eq!(matches!(foreign, Decision::Answer(_)), method == "POST");
    }
    let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/live")));
    let twice = ask.with("Upgrade", "websocket").with("Upgrade", "h2c");
    assert!(matches!(w.send(twice), Decision::Forward(_)));
    let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/live")));
    let ask = ask
        .with("Connection", "Upgrade")
        .with("Upgrade", "WebSocket");
    let decision = w.send(ask.from(own));
    let Decision::Upgrade(got) = decision else {
        panic!("{decision:?}")
    };
    assert_eq!(field(&got.fields, "Upgrade").as_deref(), Some("WebSocket"));
}

/// Where anybody may write, a page of another site writes as nobody: it never uses the session.
fn origins_on_a_public_route(w: &mut World) {
    for (origin, wanted) in [
        ("https://notes.example.com", "person"),
        ("https://evil.test", "nobody"),
    ] {
        let ask = w.as_person("per_ada", Ask::post(&https(NOTES, "/comments")));
        let got = w.passes(ask.from(origin));
        assert_eq!(claims(&got)["kind"], wanted, "{origin}");
        assert_eq!(got.open.session.is_some(), wanted == "person");
    }
}

/// S2 section 2, step 11: the app may say what it likes, only the gateway names a reader.
fn origins_of_an_answer(w: &mut World) {
    let says = |origin: &str| -> Fields {
        vec![
            ("Access-Control-Allow-Origin".into(), origin.into()),
            ("Access-Control-Allow-Credentials".into(), "true".into()),
            ("Access-Control-Expose-Headers".into(), "X-Total".into()),
        ]
    };
    let wiki = "https://wiki.example.com";
    let read = |w: &mut World, origin: &str, says: &Fields| {
        let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/list")));
        let got = w.passes(ask.from(origin));
        w.answered(&got.rules, says)
    };
    let allowed = |fields: &Fields| {
        let value = |name: &str| field(fields, name);
        (
            value("Access-Control-Allow-Origin"),
            value("Access-Control-Allow-Credentials"),
        )
    };
    let answer = read(w, wiki, &says(wiki));
    assert_eq!(allowed(&answer), (None, None), "no grant, no reader");
    assert_eq!(
        field(&answer, "Access-Control-Expose-Headers").as_deref(),
        Some("X-Total")
    );
    let answer = read(w, wiki, &says("*"));
    assert_eq!(
        allowed(&answer),
        (Some("*".into()), None),
        "everybody, but without the session"
    );
    connected(w);
    let answer = read(w, wiki, &Fields::new());
    assert_eq!(allowed(&answer), (Some(wiki.into()), Some("true".into())));
    let answer = read(w, "https://evil.test", &says("https://evil.test"));
    assert_eq!(allowed(&answer), (None, None));
    assert_eq!(
        field(&answer, "Vary").as_deref(),
        Some("Origin"),
        "a cache keeps them apart"
    );
    w.change(|rules| rules.apps[0].answers_preflight = true);
    let answer = read(w, "https://evil.test", &says("https://evil.test"));
    assert_eq!(
        allowed(&answer).0.as_deref(),
        Some("https://evil.test"),
        "`access.cors: app`"
    );
}

fn answers(w: &mut World) {
    let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/")));
    let got = w.passes(ask);
    let cookies = [
        ("theme=dark; Path=/", Some("theme=dark; Path=/")),
        ("a=b; Domain=example.com; Secure", Some("a=b; Secure")),
        ("__Host-ever_app=x; Path=/", None),
        ("__Secure-ever_x=1", None),
        (" __Host-ever_home=x", None),
    ];
    for (sent, wanted) in cookies {
        let fields = vec![("Set-Cookie".to_owned(), sent.into())];
        let answer = w.answered(&got.rules, &fields);
        assert_eq!(field(&answer, "Set-Cookie").as_deref(), wanted, "{sent}");
    }
    let plain = w.answered(&got.rules, &Fields::new());
    assert_eq!(
        field(&plain, "Cross-Origin-Resource-Policy").unwrap(),
        "same-origin"
    );
    assert_eq!(field(&plain, "X-Content-Type-Options").unwrap(), "nosniff");
    let policy = field(&plain, "Content-Security-Policy").unwrap();
    assert!(policy.contains("frame-ancestors 'self'"), "{policy}");
    let own = vec![("X-Frame-Options".to_owned(), "DENY".into())];
    let answer = w.answered(&got.rules, &own);
    assert!(
        field(&answer, "Content-Security-Policy").is_none(),
        "the app said less already"
    );
    // A public route gets nothing added.
    let got = w.passes(Ask::get(&https(NOTES, "/share/a")));
    assert_eq!(
        w.answered(&got.rules, &Fields::new()),
        [] as [(String, ever_one_app_gateway_core::FieldValue); 0]
    );
    // An app that gives no answer.
    for (what, status, code) in [
        (Trouble::Unreachable, 502, "app_unreachable"),
        (Trouble::TooSlow, 504, "app_too_slow"),
        (Trouble::TooLarge, 413, "too_large"),
    ] {
        let reply = w.trouble(&got.rules, what);
        assert_eq!(reply.status, status);
        assert!(reply.body.contains(code));
    }
}

fn app_states(w: &mut World) {
    let states = [
        (AppState::Deploying, (503, "app_starting")),
        (AppState::NeedsSetup, (503, "app_not_ready")),
        (AppState::Closed, (403, "app_closed")),
        (AppState::Removed, (410, "app_gone")),
    ];
    for (state, (status, code)) in states {
        w.change(|rules| rules.apps[0].state = state);
        let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/")));
        assert_eq!(w.refusal(ask), (status, code.to_owned()));
        let public = w.refusal(Ask::get(&https(NOTES, "/share/a")));
        assert_eq!(
            public,
            (status, code.to_owned()),
            "a public route is closed too"
        );
    }
    w.change(|rules| rules.apps[0].state = AppState::Closed);
    let signed_out = w.refusal(Ask::get(&https(NOTES, "/")));
    assert_eq!(
        signed_out,
        (401, "sign_in_required".into()),
        "strangers are told nothing"
    );
}

fn app_read_only(w: &mut World) {
    let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/live")));
    let socket = w.passes(ask.socket().from("https://notes.example.com"));
    let ask = w.as_person("per_ada", Ask::post(&https(NOTES, "/import")));
    let upload = w.passes(ask.from("https://notes.example.com"));
    w.change(|rules| {
        rules.read_only.insert("app_notes", START + 10 * MINUTE);
    });
    let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/export")));
    let download = w.passes(ask);
    let own = "https://notes.example.com";
    let ask = w.as_person("per_ada", Ask::post(&https(NOTES, "/save")));
    assert_eq!(w.refusal(ask.from(own)), (503, "app_read_only".into()));
    let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/live")));
    assert_eq!(
        w.refusal(ask.socket().from(own)),
        (503, "app_read_only".into())
    );
    w.now += MINUTE;
    for open in [socket.open, upload.open] {
        let decision = w.still_open(&open);
        assert!(matches!(
            decision,
            Decision::End {
                code: "app_read_only"
            }
        ));
    }
    let decision = w.still_open(&download.open);
    assert!(matches!(decision, Decision::Stay), "people take their data");
    w.now += 9 * MINUTE;
    let ask = w.as_person("per_ada", Ask::post(&https(NOTES, "/save")));
    w.passes(ask.from(own));
}

/// A token of this gateway opens nothing yet, and no app ever sees one.
fn tokens_of_the_gateway(w: &mut World) {
    let values = [
        "Bearer evg_abc",
        "bearer  evg_abc",
        "Basic ZXZnX2FiYzp4",
        "evg_abc",
        "Token evg_abc",
    ];
    for value in values {
        for path in ["/", "/share/a"] {
            let ask = w.as_person("per_ada", Ask::get(&https(NOTES, path)));
            let refused = w.refusal(ask.with("Authorization", value));
            assert_eq!(
                refused,
                (401, "sign_in_required".into()),
                "{value} at {path}"
            );
        }
    }
    let ask = Ask::get(&https(NOTES, "/")).with("Authorization", "Bearer of-the-app");
    assert_eq!(w.refusal(ask).0, 401, "a token of the app signs nobody in");
    let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/")));
    let got = w.passes(ask.with("Authorization", "Bearer of-the-app"));
    assert_eq!(
        field(&got.fields, "Authorization").unwrap(),
        "Bearer of-the-app"
    );
}

fn identity_tokens(w: &mut World) {
    let ada = |w: &mut World, host: &str| {
        let ask = w.as_person("per_ada", Ask::get(&https(host, "/")));
        field(&w.passes(ask).fields, "X-Ever-Identity").unwrap()
    };
    let first = ada(w, NOTES);
    let header = part(&first, 0);
    assert_eq!(
        (&header["alg"], &header["typ"]),
        (&"ES256".into(), &"ever-identity+jwt".into())
    );
    assert_eq!(header["kid"], w.store.keys.keys[0].id.as_str());
    let said = part(&first, 1);
    assert_eq!(said["iss"], "https://apps.example.com");
    assert_eq!(said["aud"], "app:app_notes:production");
    assert_eq!(
        (&said["sub"], &said["kind"]),
        (&"per_ada".into(), &"person".into())
    );
    assert_eq!(said["roles"], serde_json::json!(["admin", "user"]));
    assert_eq!(
        (&said["wks"], &said["env"]),
        (&"wks_1".into(), &"production".into())
    );
    assert_eq!(said["iat"], START / 1000);
    assert_eq!(said["nbf"], START / 1000);
    assert_eq!(said["exp"], START / 1000 + 120);
    assert_eq!(
        (&said["email"], &said["email_verified"]),
        (&"ada@example.com".into(), &true.into())
    );
    // Another app gets another token.
    let other = part(&ada(w, WIKI), 1);
    assert_eq!(other["aud"], "app:app_wiki:production");
    assert_eq!(
        (&other["roles"], &other["sid"]),
        (&serde_json::json!(["user"]), &said["sid"])
    );
    assert_ne!(other["jti"], said["jti"]);
    // One token serves half a minute, unless the policy changed.
    w.now += 29_999;
    assert_eq!(ada(w, NOTES), first);
    w.change(|rules| rules.grants[0].2 = vec!["user"]);
    let narrower = ada(w, NOTES);
    assert_eq!(part(&narrower, 1)["roles"], serde_json::json!(["user"]));
    w.now += 30_000;
    assert_ne!(ada(w, NOTES), narrower);
    // A role that ends in the middle of a policy is gone with the next request, half a minute or not.
    let soon = w.now + 1000;
    w.change(|rules| {
        rules.grants[0].2 = vec!["admin", "user"];
        rules.admin_until = Some(soon);
    });
    assert_eq!(part(&ada(w, NOTES), 1)["roles"], json!(["admin", "user"]));
    w.now = soon;
    assert_eq!(part(&ada(w, NOTES), 1)["roles"], json!(["user"]));
    // A preview is another audience.
    w.change(|rules| rules.apps[0].environment = "preview:fix-1".into());
    assert_eq!(
        part(&ada(w, NOTES), 1)["aud"],
        "app:app_notes:preview:fix-1"
    );
    // Nobody is somebody too: the app can always check the token.
    let nobody = claims(&w.passes(Ask::get(&https(WIKI, "/share/a"))));
    assert_eq!(
        (&nobody["sub"], &nobody["kind"]),
        (&"nobody".into(), &"nobody".into())
    );
    assert_eq!(nobody["roles"], serde_json::json!([]));
    assert!(nobody["email"].is_null() && nobody["sid"].is_null());
}

/// "Withdraw now" of decision 59, through the gateway's own address.
fn key_withdrawn(w: &mut World) {
    let key_set = |w: &mut World| -> Vec<String> {
        let reply = w.reply(Ask::get(&https(HOME, "/.well-known/ever-apps/jwks.json")));
        let keys: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
        let keys = keys["keys"].as_array().unwrap().clone();
        keys.iter()
            .map(|key| key["kid"].as_str().unwrap().to_owned())
            .collect()
    };
    let old = key_set(w);
    assert_eq!(old.len(), 1);
    w.signed_in_at_home("per_ada");
    w.body = serde_json::json!({ "id": old[0] }).to_string().into_bytes();
    let token = w.form_token(HOME);
    let withdraw = |w: &World, token: &str| {
        let ask = Ask::post(&https(HOME, "/.ever/admin/v1/keys/withdraw"));
        w.in_browser(
            ask.from("https://apps.example.com")
                .with("Content-Type", "application/json"),
        )
        .with("X-Ever-Form-Token", token)
    };
    let ask = withdraw(w, "wrong");
    assert_eq!(w.refusal(ask), (403, "origin_refused".into()));
    // An administrator, and one who proved it just now.
    w.change(|rules| rules.admins.clear());
    let ask = withdraw(w, &token);
    assert_eq!(w.refusal(ask), (403, "no_access".into()));
    w.change(|rules| {
        rules.admins.insert("per_ada");
    });
    w.now += 10 * MINUTE;
    let ask = withdraw(w, &token);
    assert_eq!(
        w.refusal(ask),
        (401, "sign_in_required".into()),
        "use does not make it fresh"
    );
    w.now -= 10 * MINUTE;
    let ask = withdraw(w, &token);
    assert_eq!(w.reply(ask).status, 200);
    let new = key_set(w);
    assert_eq!(new.len(), 1);
    assert_ne!(new, old);
    let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/")));
    let token = field(&w.passes(ask).fields, "X-Ever-Identity").unwrap();
    assert_eq!(part(&token, 0)["kid"], new[0].as_str());
    // S2 section 7: a change of the keys stands in the audit, with the one who made it.
    let withdrawn = format!("per_ada key.withdraw {}", old[0]);
    assert_eq!(w.store.audit, std::slice::from_ref(&withdrawn));
    w.now += 89 * DAY;
    w.event(ever_one_app_gateway_core::Event::Timer);
    w.event(ever_one_app_gateway_core::Event::Timer);
    let fresh = &w.store.keys.keys.last().unwrap().id;
    assert_eq!(
        w.store.audit,
        [withdrawn, format!("gateway key.change {fresh}")]
    );
}

/// A withdrawal that lost against a change of the keys made at the same moment, at another copy of the
/// program, writes nothing and says so (S2 section 6): the key still signs. Asked again, it goes through.
fn key_withdrawn_meanwhile(w: &mut World) {
    let reply = w.reply(Ask::get(&https(HOME, "/.well-known/ever-apps/jwks.json")));
    let keys: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
    let first = keys["keys"][0]["kid"].as_str().unwrap().to_owned();
    w.signed_in_at_home("per_ada");
    w.body = serde_json::json!({ "id": first }).to_string().into_bytes();
    let token = w.form_token(HOME);
    let withdraw = |w: &World| {
        let ask = Ask::post(&https(HOME, "/.ever/admin/v1/keys/withdraw"));
        w.in_browser(
            ask.from("https://apps.example.com")
                .with("Content-Type", "application/json"),
        )
        .with("X-Ever-Form-Token", &token)
    };
    // The other copy writes the table one revision on, as after a minute of its own.
    let mut other = w.store.keys.clone();
    other.revision += 1;
    w.store.keys_meanwhile = Some(other.clone());
    let audit = w.store.audit.clone();
    let ask = withdraw(w);
    assert_eq!(w.refusal(ask), (409, "changed_meanwhile".into()));
    assert_eq!(w.store.keys, other, "only the other one is written");
    assert_eq!(w.store.audit, audit, "and no line of this one");
    let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/")));
    let signed = field(&w.passes(ask).fields, "X-Ever-Identity").unwrap();
    assert_eq!(
        part(&signed, 0)["kid"],
        first.as_str(),
        "the key still signs"
    );
    // Asked again, on the table as it is now.
    let ask = withdraw(w);
    assert_eq!(w.reply(ask).status, 200);
    assert_eq!(w.store.audit, [format!("per_ada key.withdraw {first}")]);
    let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/")));
    let signed = field(&w.passes(ask).fields, "X-Ever-Identity").unwrap();
    assert_ne!(part(&signed, 0)["kid"], first.as_str());
}

/// The short way to the same, for another test.
pub fn withdraw_first_key(w: &mut World) {
    w.signed_in_at_home("per_ada");
    let token = w.form_token(HOME);
    w.body = serde_json::json!({ "id": w.store.keys.keys[0].id })
        .to_string()
        .into_bytes();
    let ask = Ask::post(&https(HOME, "/.ever/admin/v1/keys/withdraw"));
    let ask = ask
        .from("https://apps.example.com")
        .with("Content-Type", "application/json");
    let ask = w.in_browser(ask.with("X-Ever-Form-Token", &token));
    assert_eq!(w.reply(ask).status, 200);
}

/// A-H67-18, the first half.
fn one_sign_in_two_apps(w: &mut World) {
    w.signed_in_at_home("per_ada");
    let (way, end) = w.browse(&https(NOTES, "/page?tab=2&q=%26"));
    let Decision::Forward(got) = end else {
        panic!("{way:?}")
    };
    assert_eq!(way.len(), 4, "app, home, app, page: {way:?}");
    assert!(way[1].starts_with("https://apps.example.com/authorize?app=notes.example.com&return=%2Fpage%3Ftab%3D2%26q%3D%2526&state="));
    assert_eq!(way[3], https(NOTES, "/page?tab=2&q=%26"));
    assert_eq!(got.query.as_deref(), Some("tab=2&q=%26"));
    assert!(
        field(&got.fields, "Cookie").is_none(),
        "the app sees no cookie of the gateway"
    );
    let sid = claims(&got)["sid"].clone();
    // The second app asks nobody anything.
    let (way, end) = w.browse(&https(WIKI, "/"));
    let Decision::Forward(got) = end else {
        panic!("{way:?}")
    };
    assert_eq!(claims(&got)["sid"], sid, "one sign-in");
    let app_cookie = |host: &str| w.jar[&(host.to_owned(), "__Host-ever_app".to_owned())].clone();
    assert_ne!(
        app_cookie(NOTES),
        app_cookie(WIKI),
        "each app has its own session"
    );
    assert_eq!(w.store.audit, ["per_ada app.open", "per_ada app.open"]);
    // A program is not sent anywhere, and its body is not kept.
    let refused = w.refusal(Ask::post(&https(NOTES, "/page")).from("https://notes.example.com"));
    assert_eq!(refused, (401, "sign_in_required".into()));
    let frame = Ask::get(&https(NOTES, "/")).with("Accept", "text/html");
    let frame = frame
        .with("Sec-Fetch-Mode", "navigate")
        .with("Sec-Fetch-Dest", "iframe");
    assert_eq!(
        w.reply(frame).status,
        401,
        "only a whole page starts a sign-in"
    );
    // Somebody without a right gets no session for the app.
    w.jar.clear();
    w.signed_in_at_home("per_ben");
    let (way, end) = w.browse(&https(WIKI, "/"));
    let Decision::Answer(reply) = end else {
        panic!("{way:?}")
    };
    assert_eq!((way.len(), reply.status), (2, 403));
    assert!(
        w.store
            .sessions
            .values()
            .all(|s| s.person.id != "per_ben" || s.host == HOME)
    );
    // Nobody at the home: no way in is set up in this version.
    w.jar.clear();
    let (_, end) = w.browse(&https(NOTES, "/"));
    assert!(matches!(end, Decision::Answer(reply) if reply.status == 503));
}

/// Goes to the home from an app and stops with the address that holds the code.
fn code(w: &mut World, page: &str) -> String {
    let ask = w.in_browser(Ask::get(page).page());
    let host = ask.0.host.clone();
    let reply = w.reply(ask);
    w.keep_cookies(&host, &reply);
    let to = field(&reply.fields, "Location").unwrap();
    let ask = w.in_browser(Ask::get(&to).page());
    let reply = w.reply(ask);
    field(&reply.fields, "Location").unwrap()
}

/// TM-8, TM-9: whatever is wrong with a code gives one answer, and the code is gone.
fn code_used_wrongly(w: &mut World) {
    w.signed_in_at_home("per_ada");
    let page = https(NOTES, "/");
    let failed = (400, "sign_in_failed".to_owned());
    let come = |w: &World, at: &str| w.in_browser(Ask::get(at));

    let at = code(w, &page);
    let ask = come(w, &at);
    assert_eq!(w.reply(ask.clone()).status, 302);
    assert_eq!(w.refusal(ask), failed, "used twice");

    let at = code(w, &page);
    assert_eq!(
        w.refusal(Ask::get(&at)),
        failed,
        "another browser: no state cookie"
    );
    let planted = Ask::get(&at).with("Cookie", &format!("__Host-ever_state={START}.planted"));
    assert_eq!(
        w.refusal(planted),
        failed,
        "a state cookie somebody else wrote"
    );
    let ask = come(w, &at);
    assert_eq!(w.refusal(ask), failed, "the wrong try used it up");

    let at = code(w, &page);
    w.now += MINUTE;
    let ask = come(w, &at);
    assert_eq!(w.refusal(ask), failed, "a minute later");

    // The code of one app at another one, with that app's own state cookie in the browser.
    let at = code(w, &page);
    code(w, &https(WIKI, "/"));
    let elsewhere = at.replace(NOTES, WIKI);
    let ask = come(w, &elsewhere);
    assert_eq!(w.refusal(ask), failed, "another host");

    // The code of somebody else's sign-in, sent to this browser with this browser's own state.
    let mine = code(w, &page);
    let (_, state) = mine.split_once("&state=").unwrap();
    let jar = std::mem::take(&mut w.jar);
    w.signed_in_at_home("per_ben");
    let theirs = code(w, &page);
    w.jar = jar;
    let (theirs, _) = theirs.split_once("&state=").unwrap();
    let ask = come(w, &format!("{theirs}&state={state}"));
    assert_eq!(w.refusal(ask), failed, "another person's code");
    let (mine, _) = mine.split_once("&state=").unwrap();
    let ask = come(w, &format!("{mine}&state={}", "A".repeat(43)));
    assert_eq!(w.refusal(ask), failed, "another state in the address");

    // Between the two steps the host became another app's, or another environment's.
    for change in [
        |app: &mut App| app.id = "app_new".into(),
        |app: &mut App| app.environment = "staging".into(),
    ] {
        let at = code(w, &page);
        w.change(|rules| {
            rules.grants.push(("app_new", "per_ada", vec!["user"]));
            change(&mut rules.apps[0]);
        });
        let ask = come(w, &at);
        assert_eq!(w.refusal(ask), failed, "an app that the code is not for");
        w.change(|rules| rules.apps = super::rules().apps);
    }

    // Somebody changed the page to come back to on the way to the home.
    let reply = {
        let ask = w.in_browser(Ask::get(&page).page());
        w.reply(ask)
    };
    let to = field(&reply.fields, "Location").unwrap();
    let ask = come(w, &to.replace("return=%2F", "return=%2Fdelete-all"));
    let at = field(&w.reply(ask).fields, "Location").unwrap();
    let ask = come(w, &at);
    assert_eq!(
        w.refusal(ask),
        failed,
        "another page than the app asked for"
    );

    for address in [
        "/.ever/session",
        "/.ever/session?code=a",
        "/.ever/session?code=a&state=b",
        "/.ever/session?code=a&code=b&state=c",
    ] {
        let ask = come(w, &https(NOTES, address));
        assert_eq!(w.refusal(ask), failed, "{address}");
    }
    // Two tabs at once: both arrive.
    let (one, two) = (
        code(w, &https(NOTES, "/one")),
        code(w, &https(NOTES, "/two")),
    );
    for (at, page) in [(two, "/two"), (one, "/one")] {
        let ask = come(w, &at);
        assert_eq!(
            field(&w.reply(ask).fields, "Location").as_deref(),
            Some(page)
        );
    }
}

fn return_paths(w: &mut World) {
    w.signed_in_at_home("per_ada");
    let state = "A".repeat(43);
    let ask = |w: &World, app: &str, back: &str| {
        let at = https(
            HOME,
            &format!("/authorize?app={app}&return={back}&state={state}"),
        );
        w.in_browser(Ask::get(&at))
    };
    for back in [
        "//evil.test",
        "/%5Cevil.test",
        "/%2F%2Fevil.test",
        "%2F%2Fevil.test",
        "https:%2F%2Fevil.test",
        "evil",
        "",
        "/%09/evil.test",
    ] {
        let asked = ask(w, NOTES, back);
        assert_eq!(w.refusal(asked), (400, "sign_in_failed".into()), "{back}");
    }
    for app in ["evil.test", "", "notes.example.com.evil.test", HOME] {
        let asked = ask(w, app, "%2F");
        assert_eq!(w.refusal(asked), (404, "app_not_found".into()), "{app}");
    }
    let asked = ask(w, NOTES, "%2Fa%3Fb%3Dc");
    let to = field(&w.reply(asked).fields, "Location").unwrap();
    assert!(
        to.starts_with("https://notes.example.com/.ever/session?code="),
        "{to}"
    );
}

fn doubled_cookies(w: &mut World) {
    w.signed_in_at_home("per_ada");
    for name in ["__Host-ever_app", "__Host-ever_home", "__Host-ever_state"] {
        for address in [
            https(NOTES, "/"),
            https(NOTES, "/share/a"),
            https(NOTES, "/.ever/session?code=a&state=b"),
            https(HOME, "/authorize"),
        ] {
            let ask = Ask::get(&address).with("Cookie", &format!("{name}=a; x=1; {name}=b"));
            assert_eq!(
                w.refusal(ask),
                (400, "bad_cookie".into()),
                "{name} at {address}"
            );
            let ask = Ask::get(&address).with("Cookie", &format!("{name}=a"));
            let ask = ask.with("Cookie", &format!("{name}=a"));
            assert_eq!(w.refusal(ask), (400, "bad_cookie".into()), "in two fields");
        }
    }
    let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/")));
    let got = w.passes(ask.with("Cookie", "theme=dark; __Host-ever_state=x; lang=de"));
    assert_eq!(field(&got.fields, "Cookie").unwrap(), "theme=dark; lang=de");
    // A session of one app is nothing at another one, and the home's is nothing at an app.
    let notes = format!("__Host-ever_app={NOTES}-per_ada");
    let home = "__Host-ever_app=home-per_ada";
    for cookie in [notes.as_str(), home] {
        let ask = Ask::get(&https(WIKI, "/")).with("Cookie", cookie);
        assert_eq!(w.refusal(ask), (401, "sign_in_required".into()));
    }
}

fn lifetime(w: &mut World) {
    let visit = |w: &mut World| {
        let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/")));
        w.send(ask)
    };
    // Used every six days, a session stays; its use is written at most every five minutes.
    for _ in 0..4 {
        assert!(matches!(visit(w), Decision::Forward(_)));
        w.now += 6 * DAY;
        w.event(ever_one_app_gateway_core::Event::Timer);
    }
    let seen = |w: &World| w.store.sessions.values().next().unwrap().seen_at;
    assert!(matches!(visit(w), Decision::Forward(_)));
    let before = seen(w);
    w.now += 4 * MINUTE;
    visit(w);
    assert_eq!(seen(w), before);
    w.now += MINUTE;
    visit(w);
    assert_eq!(seen(w), before + 5 * MINUTE);
    let proved = w.store.sessions.values().next().unwrap().signed_in_at;
    assert_eq!(proved, START, "use does not move the sign-in");
    w.now += 7 * DAY;
    let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/")));
    assert_eq!(
        w.refusal(ask),
        (401, "sign_in_required".into()),
        "seven days without use"
    );
}

/// A-H67-18, the second half.
fn sign_out(w: &mut World) {
    let open = |w: &mut World, host: &str| {
        let (_, end) = w.browse(&https(host, "/"));
        matches!(end, Decision::Forward(_))
    };
    let signed_in = |w: &World, host: &str| {
        let at = (host.to_owned(), "__Host-ever_app".to_owned());
        w.jar
            .get(&at)
            .is_some_and(|value| w.store.sessions.contains_key(&super::session_hash(value)))
    };
    let post = |w: &mut World, host: &str, more: &str| {
        let token = w.form_token(host);
        w.body = format!("token={token}{more}").into_bytes();
        let ask = Ask::post(&https(host, "/.ever/sign-out")).from(&https(host, ""));
        let ask = w.in_browser(ask.with("Content-Type", "application/x-www-form-urlencoded"));
        let reply = w.reply(ask);
        assert_eq!(reply.status, 200);
        w.keep_cookies(host, &reply);
    };
    w.signed_in_at_home("per_ada");
    assert!(open(w, NOTES) && open(w, WIKI));
    // At an app: this app only, and at once.
    let before = w.in_browser(Ask::get(&https(NOTES, "/")));
    w.passes(before.clone());
    post(w, NOTES, "");
    assert_eq!(
        w.refusal(before).0,
        401,
        "the session in memory is gone too"
    );
    assert!(!signed_in(w, NOTES) && signed_in(w, WIKI));
    assert!(open(w, NOTES), "the home still knows the person");
    let ask = Ask::get(&https(NOTES, "/.ever/sign-out")).page();
    let page = w.reply(ask).body;
    assert!(
        page.contains("You are signed out") && !page.contains("<form"),
        "nothing to press"
    );
    // At the home: everything from this sign-in.
    let (notes, wiki) = (Ask::get(&https(NOTES, "/")), Ask::get(&https(WIKI, "/")));
    let before = [w.in_browser(notes), w.in_browser(wiki)];
    post(w, HOME, "");
    for ask in before {
        assert_eq!(w.refusal(ask).0, 401);
    }
    assert!(w.store.sessions.is_empty());
    // Everywhere: other devices of the same person, and nobody else.
    w.signed_in_at_home("per_ada");
    let other = w.as_person("per_ben", Ask::get(&https(NOTES, "/")));
    w.as_person("per_ada", Ask::get(&https(WIKI, "/")));
    post(w, HOME, "&everywhere=yes");
    assert_eq!(w.store.sessions.len(), 1);
    w.passes(other);
    // A code that was on its way when the person signed out opens nothing, in either form.
    for more in ["", "&everywhere=yes"] {
        w.signed_in_at_home("per_ada");
        let at = code(w, &https(NOTES, "/"));
        let lines = w.store.audit.len();
        post(w, HOME, more);
        let ask = w.in_browser(Ask::get(&at));
        assert_eq!(w.refusal(ask), (400, "sign_in_failed".into()), "{more}");
        assert!(!signed_in(w, NOTES));
        assert_eq!(w.store.audit.len(), lines + 1, "only the sign-out");
        w.store.audit.truncate(lines);
    }
    let wanted = [
        "app.sign_out",
        "app.open",
        "sign_out",
        "sign_out.everywhere",
    ];
    let written: Vec<_> = w
        .store
        .audit
        .iter()
        .skip(2)
        .map(|line| line.trim_start_matches("per_ada "))
        .collect();
    assert_eq!(written, wanted);
}

/// A session that ended at another copy of the program is not taken for a fresh one because its use is
/// written down just then.
fn ended_elsewhere(w: &mut World) {
    let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/")));
    let open = w.passes(ask.clone()).open;
    w.now += 5 * MINUTE - 10_000;
    w.passes(ask.clone());
    w.store.sessions.clear();
    // It was read ten seconds ago, so this copy would not ask for it yet.
    w.now += 10_000;
    let signed_out = (401, "sign_in_required".to_owned());
    assert_eq!(w.refusal(ask.clone()), signed_out);
    assert!(matches!(w.still_open(&open), Decision::End { .. }));
    w.now += 1;
    assert_eq!(w.refusal(ask), signed_out, "and it stays so");
}

/// TM-20: the next request, and what is open at the next check, whatever the store says.
fn removed_person(w: &mut World) {
    let ask = w.as_person("per_ben", Ask::get(&https(NOTES, "/live")));
    let socket = w.passes(ask.socket().from("https://notes.example.com"));
    let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/stream")));
    let other = w.passes(ask);
    w.now += MINUTE;
    assert!(matches!(w.still_open(&socket.open), Decision::Stay));
    w.change(|rules| {
        rules.removed.insert("per_ben");
    });
    let ask = w.as_person("per_ben", Ask::get(&https(NOTES, "/")));
    assert_eq!(w.refusal(ask), (401, "sign_in_required".into()));
    w.now += MINUTE;
    assert!(matches!(
        w.still_open(&socket.open),
        Decision::End {
            code: "sign_in_required"
        }
    ));
    assert!(
        matches!(w.still_open(&other.open), Decision::Stay),
        "others stay"
    );
    w.store.away = true;
    w.now += MINUTE;
    assert!(matches!(w.still_open(&socket.open), Decision::End { .. }));
    assert!(matches!(w.still_open(&other.open), Decision::Stay));
    w.store.away = false;
    // Removed between the home and the app: the code is worth nothing.
    w.change(|rules| rules.removed.clear());
    w.signed_in_at_home("per_ben");
    let at = code(w, &https(NOTES, "/"));
    w.change(|rules| {
        rules.removed.insert("per_ben");
    });
    let ask = w.in_browser(Ask::get(&at));
    assert_eq!(w.refusal(ask), (403, "no_access".into()));
    // A right that is taken away ends it as well, and so does an app that is closed.
    w.change(|rules| {
        rules.grants.remove(0);
    });
    assert!(matches!(
        w.still_open(&other.open),
        Decision::End { code: "no_access" }
    ));
    let public = w.passes(Ask::get(&https(NOTES, "/share/a")));
    assert!(matches!(w.still_open(&public.open), Decision::Stay));

    // The host now shows another environment of the same app: what is open belongs to the old one, also for
    // somebody who may open both.
    w.change(|rules| rules.apps[0].environment = "staging".into());
    assert!(matches!(
        w.still_open(&public.open),
        Decision::End { code: "app_gone" }
    ));
    w.change(|rules| rules.apps = super::rules().apps);
    assert!(matches!(w.still_open(&public.open), Decision::Stay));
    w.change(|rules| rules.apps[0].public_routes.clear());
    assert!(matches!(w.still_open(&public.open), Decision::End { .. }));
}

/// S2 section 5: the names that a source stated go with the sign-in to every app. What they are worth is
/// asked of the policy of now, and no app learns them.
fn stated_groups(w: &mut World) {
    w.signed_in_at_home("per_cem");
    let page = https(NOTES, "/");
    let (_, end) = w.browse(&page);
    let Decision::Answer(reply) = end else {
        panic!("no grant and no group: {end:?}")
    };
    assert_eq!(reply.status, 403);

    for session in w.store.sessions.values_mut() {
        session
            .person
            .state_groups(vec!["made-up-editors".into()], true);
    }
    w.now += MINUTE;
    w.change(|rules| rules.claims.push(("app_notes", "made-up-editors")));
    let (_, end) = w.browse(&page);
    let Decision::Forward(got) = end else {
        panic!("{end:?}")
    };
    assert_eq!(claims(&got)["roles"], json!(["user"]));
    assert!(!claims(&got).to_string().contains("made-up-editors"));
    let seen = |(_, value): &(String, FieldValue)| {
        value.text().is_some_and(|v| v.contains("made-up-editors"))
    };
    assert!(!got.fields.iter().any(seen), "{:?}", got.fields);
    assert!(matches!(w.still_open(&got.open), Decision::Stay));

    // The group has another name in the next policy: it counts at once.
    w.change(|rules| rules.claims[0].1 = "made-up-readers");
    let ask = w.in_browser(Ask::get(&page));
    assert_eq!(w.refusal(ask), (403, "no_access".into()));
    assert!(matches!(w.still_open(&got.open), Decision::End { .. }));
}

/// S2 section 5: anybody may enter a public app. The app learns a person only when the policy gives them a
/// role, also if the session knows who it is.
fn public_app(w: &mut World) {
    let told = |got: &Forward| {
        let claims = claims(got);
        let named = !claims["email"].is_null() || !claims["name"].is_null();
        assert_eq!(claims["kind"] == "person", named, "{claims}");
        assert_eq!(got.open.session.is_some(), named);
        let plain = got
            .fields
            .iter()
            .any(|(name, _)| name.starts_with("X-Plain-"));
        assert_eq!(plain, named, "{:?}", got.fields);
        (claims["kind"].clone(), claims["roles"].clone())
    };
    let nobody = (json!("nobody"), json!([]));
    w.change(|rules| {
        rules.apps[0].everybody = true;
        rules.apps[0].plain.user = Some("X-Plain-User".into());
        rules.apps[0].plain.roles = Some("X-Plain-Roles".into());
    });
    let page = https(NOTES, "/");
    let visitor = w.passes(Ask::get(&page).page());
    assert_eq!(told(&visitor), nobody, "no way to the home");
    let write = w.passes(Ask::post(&page).from(&https(NOTES, "")));
    assert_eq!(told(&write), nobody);
    let closed = w.refusal(Ask::get(&https(NOTES, "/events")));
    assert_eq!(closed, (404, "not_found".into()), "closed for everybody");

    // `per_cem` has no grant: signed in, that is `user` in a public app and nothing elsewhere.
    let cem = w.as_person("per_cem", Ask::get(&page));
    let known = w.passes(cem.clone());
    assert_eq!(told(&known), (json!("person"), json!(["user"])));
    let elsewhere = w.as_person("per_cem", Ask::get(&https(WIKI, "/")));
    assert_eq!(w.refusal(elsewhere.clone()), (403, "no_access".into()));

    // No role any more: the next request is a visitor's, and what is open as a person ends.
    w.change(|rules| {
        rules.visitors.insert("per_cem");
    });
    let got = w.passes(cem.clone());
    assert_eq!(told(&got), nobody);
    assert!(matches!(
        w.still_open(&known.open),
        Decision::End { code: "no_access" }
    ));
    assert!(matches!(w.still_open(&visitor.open), Decision::Stay));
    assert_eq!(w.refusal(elsewhere), (403, "no_access".into()));
    w.change(|rules| {
        rules.visitors.clear();
        rules.removed.insert("per_cem");
    });
    let got = w.passes(cem);
    assert_eq!(told(&got), nobody, "removed");
}

/// S2 section 5: an administrator is `admin` in every app that does not say otherwise, and the audit list
/// says that no grant made them so.
fn admin_by_group(w: &mut World) {
    w.change(|rules| {
        rules.grants.retain(|grant| grant.1 != "per_ada");
        rules.closed_to_admins.remove("app_wiki");
    });
    w.signed_in_at_home("per_ada");
    let (way, end) = w.browse(&https(WIKI, "/"));
    let Decision::Forward(got) = end else {
        panic!("{way:?}")
    };
    assert_eq!(claims(&got)["roles"], serde_json::json!(["admin", "user"]));
    assert_eq!(w.store.audit, ["per_ada app.open as admin by group"]);
    let (way, end) = w.browse(&https(NOTES, "/"));
    let Decision::Answer(reply) = end else {
        panic!("{way:?}")
    };
    assert_eq!(reply.status, 403, "an app that is closed to administrators");
    w.change(|rules| {
        rules
            .grants
            .push(("app_notes", "per_ada", vec!["admin", "user"]));
    });
    let (_, end) = w.browse(&https(NOTES, "/"));
    assert!(matches!(end, Decision::Forward(_)));
    assert_eq!(
        w.store.audit.last().unwrap(),
        "per_ada app.open",
        "by a grant"
    );
}

/// Nothing that counts is only in the memory of the program.
fn after_a_restart(w: &mut World) {
    let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/")));
    let before = claims(&w.passes(ask.clone()));
    w.restart(super::settings());
    let after = claims(&w.passes(ask));
    assert_eq!(
        (&before["sid"], &before["iss"]),
        (&after["sid"], &after["iss"])
    );
    assert_eq!(w.store.keys.keys.len(), 1, "the same key");
}

/// Decision 79: a change at the gateway's own addresses comes from a page of the same host that holds
/// the form token of this session.
fn own_pages(w: &mut World) {
    w.signed_in_at_home("per_ada");
    let home = "https://apps.example.com";
    let token = w.form_token(HOME);
    let refused = (403, "origin_refused".to_owned());
    let form = |w: &World, origin: &str| {
        let ask = Ask::post(&https(HOME, "/.ever/sign-out")).from(origin);
        w.in_browser(ask.with(
            "Content-Type",
            "application/x-www-form-urlencoded; charset=utf-8",
        ))
    };
    w.body = format!("token={token}").into_bytes();
    for origin in [
        "https://notes.example.com",
        "https://evil.test",
        "http://apps.example.com",
        "null",
    ] {
        let ask = form(w, origin);
        assert_eq!(
            w.refusal(ask),
            refused,
            "{origin}: an app is a sibling, not the home"
        );
    }
    let without = w.in_browser(Ask::post(&https(HOME, "/.ever/sign-out")));
    assert_eq!(w.refusal(without), refused, "no origin at all");
    let ask = form(w, home).with("Sec-Fetch-Site", "same-site");
    assert_eq!(w.refusal(ask), refused);
    let ask = w.in_browser(Ask::post(&https(HOME, "/.ever/sign-out")).from(home));
    assert_eq!(
        w.refusal(ask.with("Content-Type", "text/plain")),
        refused,
        "another kind of body"
    );
    let other = w.as_person("per_ben", Ask::get(&https(NOTES, "/.ever/sign-out")).page());
    let others = w.reply(other).body;
    assert!(!others.contains(&token), "each session has its own");
    for body in [
        "",
        "token=",
        "token=wrong",
        &format!("token={token}&token={token}"),
        "token=%",
    ] {
        w.body = body.as_bytes().to_vec();
        let ask = form(w, home);
        assert_eq!(w.refusal(ask), refused, "{body}");
    }
    w.body = format!("token={token}&x={}", "x".repeat(65_536)).into_bytes();
    let ask = form(w, home);
    assert_eq!(w.refusal(ask), (413, "too_large".into()));
    assert!(
        w.store.audit.is_empty() && w.store.sessions.len() == 2,
        "nothing has happened"
    );

    // No page of the gateway is ever inside a frame.
    let ask = w.in_browser(Ask::get(&https(HOME, "/.ever/sign-out")).page());
    let page = w.reply(ask);
    let policy = field(&page.fields, "Content-Security-Policy").unwrap();
    assert!(policy.contains("frame-ancestors 'none'"), "{policy}");
    // What is not there, and what is only there for somebody who comes to stay.
    let missing = (404, "not_found".to_owned());
    for ask in [
        Ask::get(&https(HOME, "/")),
        Ask::get(&https(HOME, "/.ever/session?code=a&state=b")),
        Ask::new("HEAD", &https(HOME, "/authorize")),
        Ask::get(&https(HOME, "/.ever/sign-out")).socket(),
        Ask::post(&https(HOME, "/.ever/nothing")).from(home),
        Ask::get(&https(NOTES, "/.ever/admin/v1/keys/withdraw")),
        Ask::new("HEAD", &https(NOTES, "/.ever/session?code=a&state=b")),
    ] {
        assert_eq!(w.refusal(ask), missing);
    }
    let ask = Ask::post(&https(HOME, "/.ever/nothing")).from("https://notes.example.com");
    assert_eq!(
        w.refusal(ask),
        refused,
        "an app does not learn what is there"
    );
}

/// A-H67-38: a store that is away never opens a private app.
fn store_away(w: &mut World) {
    let ada = w.as_person("per_ada", Ask::get(&https(NOTES, "/")));
    w.passes(ada.clone());
    w.store.away = true;
    w.now += 29_000;
    w.passes(ada.clone());
    w.now += 1_000;
    let refused = w.reply(ada);
    assert_eq!(refused.status, 503);
    assert!(refused.body.contains("gateway_unavailable"));
    assert_eq!(field(&refused.fields, "Retry-After").as_deref(), Some("5"));
    // What anybody may open stays open, for nobody.
    let ask = w.as_person("per_ada", Ask::get(&https(NOTES, "/share/a")));
    assert_eq!(claims(&w.passes(ask))["kind"], "nobody");
}

/// A-H67-32, the codes: guessing costs the store nothing after a while.
fn floods(w: &mut World) {
    let guess = |from: &str| {
        let ask = Ask::get(&https(NOTES, "/.ever/session?code=a&state=b"));
        ask.peer(Peer::Address(from.into()))
    };
    for _ in 0..30 {
        assert_eq!(w.refusal(guess("203.0.113.9")).0, 400);
    }
    assert_eq!(
        w.refusal(guess("203.0.113.9")),
        (429, "rate_limited".into())
    );
    assert_eq!(
        w.refusal(guess("203.0.113.10")).0,
        400,
        "others are not stopped"
    );
    w.now += MINUTE;
    assert_eq!(w.refusal(guess("203.0.113.9")).0, 400);
    // A cookie that has to be looked up first changes nothing, whatever is in it.
    let with_cookie = |n: u32| {
        let ask = guess("203.0.113.11");
        ask.with("Cookie", &format!("__Host-ever_app=x{n}"))
    };
    for n in 0..30 {
        assert_eq!(w.refusal(with_cookie(n)).0, 400);
    }
    assert_eq!(w.refusal(with_cookie(30)), (429, "rate_limited".into()));
}
