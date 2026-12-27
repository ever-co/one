//! Spec 038 / H17 (A-H17-13): a team's email channel sends through the team's own SMTP server, here
//! a local SMTP fixture; its confirmed fixed address hears it and an unconfirmed one hears nothing.
//! The server's credential is sealed with the channel and never rests in the mail queue: a message
//! names the channel, and the `mail` plugin asks for the configuration when it sends.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::{Method, StatusCode};
use base64::Engine as _;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use super::super::{E2E_SEAL_KEYS, app_with, join, unique};
use super::{channel, rule, settle, team};

/// What the SMTP fixture heard: each `AUTH PLAIN` decoded, each envelope recipient, each
/// message as it was sent.
#[derive(Debug, Default)]
struct Heard {
    auth: Vec<String>,
    rcpt: Vec<String>,
    data: Vec<String>,
}

/// A local SMTP server that takes every message: `EHLO` offers `AUTH PLAIN`, and what it is
/// told is recorded.
async fn smtp_fixture() -> (u16, Arc<Mutex<Heard>>) {
    let heard: Arc<Mutex<Heard>> = Arc::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let shared = Arc::clone(&heard);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let heard = Arc::clone(&shared);
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                let _ = write.write_all(b"220 fixture ESMTP\r\n").await;
                while let Ok(Some(line)) = lines.next_line().await {
                    let upper = line.to_ascii_uppercase();
                    let answer: &[u8] = if upper.starts_with("EHLO") {
                        b"250-fixture\r\n250-AUTH PLAIN\r\n250 8BITMIME\r\n"
                    } else if let Some(plain) = line.strip_prefix("AUTH PLAIN ") {
                        let decoded = base64::engine::general_purpose::STANDARD
                            .decode(plain.trim())
                            .unwrap_or_default();
                        heard
                            .lock()
                            .unwrap()
                            .auth
                            .push(String::from_utf8_lossy(&decoded).into_owned());
                        b"235 2.7.0 accepted\r\n"
                    } else if let Some(to) = upper.strip_prefix("RCPT TO:") {
                        let to = to.trim().trim_start_matches('<').trim_end_matches('>');
                        heard.lock().unwrap().rcpt.push(to.to_ascii_lowercase());
                        b"250 2.1.5 ok\r\n"
                    } else if upper == "DATA" {
                        let _ = write.write_all(b"354 go on\r\n").await;
                        let mut data = Vec::new();
                        while let Ok(Some(line)) = lines.next_line().await {
                            if line == "." {
                                break;
                            }
                            data.push(line);
                        }
                        heard.lock().unwrap().data.push(data.join("\n"));
                        b"250 2.0.0 queued\r\n"
                    } else if upper == "QUIT" {
                        let _ = write.write_all(b"221 bye\r\n").await;
                        break;
                    } else {
                        // MAIL FROM, RSET, NOOP.
                        b"250 ok\r\n"
                    };
                    if write.write_all(answer).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    (port, heard)
}

/// A-H17-13: a workspace SMTP override sends through a local SMTP fixture; unconfirmed fixed
/// addresses receive nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "the team's own server, then what it heard and what rests"
)]
async fn a_teams_own_smtp_server_sends_its_mail_to_members_and_confirmed_addresses() {
    let Some(app) = app_with("http://localhost:8972", json!({})).await else {
        return;
    };
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let owner_email = unique("override-owner");
    let mut owner = app.sign_in(&owner_email).await;
    let workspace = team(&mut owner).await;
    let member = join(&app, &mut owner, &unique("override-member"), "member").await;
    drop(member);
    app.drain_consumers().await;

    // The team's own server, its password sealed with the channel; and the installation's mail
    // (the e2e app's `log` transport) on a control channel.
    let (port, heard) = smtp_fixture().await;
    let password = format!("planted-smtp-password-{tag}");
    let recipients = json!({ "roles": ["owner"] });
    let own = channel(
        &app,
        &workspace,
        "email",
        json!({ "recipients": recipients,
                "via": { "transport": "smtp", "from": "Shop Ops <ops@shop.example>" } }),
    )
    .await;
    let keys = ever_one_crypto::Sealer::from_spec(E2E_SEAL_KEYS).unwrap();
    let mut conn = app.inspect().acquire().await.unwrap();
    ever_one_plugin_notifications::secrets::store(
        &mut conn,
        &keys,
        &own,
        &BTreeMap::from([(
            "url".to_owned(),
            format!("smtp://ops%40shop:{password}@127.0.0.1:{port}"),
        )]),
    )
    .await
    .unwrap();
    drop(conn);
    let (oncall, stranger) = (
        format!("oncall-{tag}@shop.example"),
        format!("stranger-{tag}@elsewhere.example"),
    );
    sqlx::query(
        "INSERT INTO p_notifications.email_addresses (channel_id, address, token_hash, confirmed_at)
         VALUES ($1, $2, NULL, now()), ($1, $3, 'unconfirmed', NULL)",
    )
    .bind(&own)
    .bind(&oncall)
    .bind(&stranger)
    .execute(app.inspect())
    .await
    .unwrap();
    let installation = channel(
        &app,
        &workspace,
        "email",
        json!({ "recipients": recipients }),
    )
    .await;
    rule(
        &app,
        &workspace,
        json!({ "events": ["member.*"] }),
        &[&own, &installation],
    )
    .await;

    // A member made admin: one notice, to both channels.
    let (_, members) = owner
        .call(Method::GET, &format!("/v1/teams/{workspace}/members"), None)
        .await;
    let member_id = members
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "member")
        .and_then(|m| m["account_id"].as_str())
        .unwrap()
        .to_owned();
    let (status, body) = owner
        .call(
            Method::PUT,
            &format!("/v1/teams/{workspace}/members/{member_id}"),
            Some(json!({ "role": "admin" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    app.drain_consumers().await;
    settle(&app, &workspace).await;

    // The credential never rests in the queue, sealed or not: the message names the channel.
    let rests: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM one_job WHERE payload::text LIKE '%' || $1 || '%')",
    )
    .bind(&password)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert!(!rests, "the server's password is in the job queue");

    // The `mail.send` jobs, through the team's server.
    let started = Instant::now();
    while heard.lock().unwrap().data.len() < 2 && started.elapsed() < crate::e2e::GIVE_UP {
        app.drain_jobs().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let heard = std::mem::take(&mut *heard.lock().unwrap());
    let mut rcpt = heard.rcpt.clone();
    rcpt.sort();
    let mut expected = vec![owner_email.to_ascii_lowercase(), oncall.clone()];
    expected.sort();
    assert_eq!(
        rcpt, expected,
        "the owner and the confirmed address, not {stranger}: {heard:#?}"
    );
    assert_eq!(
        heard.data.len(),
        2,
        "control: the installation's channel stays off it"
    );
    assert!(
        heard
            .auth
            .iter()
            .all(|a| a == &format!("\0ops@shop\0{password}")),
        "the sealed credential, opened when sent: {:?}",
        heard.auth
    );
    assert!(!heard.auth.is_empty(), "the server was signed in to");
    for data in &heard.data {
        let from = data
            .lines()
            .find(|l| l.starts_with("From: "))
            .unwrap_or_default();
        assert!(
            from.contains("Shop Ops") && from.contains("<ops@shop.example>"),
            "the team's sender: {data}"
        );
    }

    // The installation's own channel: its mail went the installation's way (captured), to the
    // owner only; nothing at all reached the unconfirmed address.
    let captured: Value = sqlx::query_scalar(
        "SELECT coalesce(json_agg(recipient), '[]') FROM p_mail.captured
          WHERE recipient IN ($1, $2, $3)",
    )
    .bind(&owner_email)
    .bind(&oncall)
    .bind(&stranger)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    let captured: Vec<String> = serde_json::from_value(captured).unwrap();
    assert!(!captured.contains(&stranger), "{captured:?}");
    assert!(
        captured.iter().filter(|r| **r == owner_email).count() >= 2,
        "the owner's two messages, each captured as the e2e app captures all mail: {captured:?}"
    );
}
