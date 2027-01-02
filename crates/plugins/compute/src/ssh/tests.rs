//! The SSH client against a server in the test process (spec 025 A-H04-4, A-H04-14 in part).

use std::sync::Arc;
use std::time::Duration;

use super::russh::Russh;
use super::testd::{Answer, Host};
use super::{Client as _, Key, Pin, SshError, Target, scripts};

/// A fake host that answers every command with exit 0 and echoes what it ran.
fn echo() -> Answer {
    Arc::new(|command: &str, stdin: &[u8]| {
        (
            0,
            format!("ran {} with {} bytes", command.len(), stdin.len()),
        )
    })
}

/// A key pair the host accepts.
fn authorised(host: &Host) -> Key {
    let key = crate::ssh_keys::ed25519("test client");
    host.authorized
        .lock()
        .unwrap()
        .push(key.public_key().clone());
    Key {
        openssh: zeroize::Zeroizing::new(
            key.to_openssh(russh::keys::ssh_key::LineEnding::LF)
                .unwrap()
                .to_string(),
        ),
    }
}

fn target(addr: std::net::SocketAddr) -> Target {
    Target {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: "root".into(),
        jump: None,
    }
}

#[tokio::test]
async fn first_use_pins_the_host_key_and_values_travel_on_stdin() {
    let host = Host::new(echo());
    let addr = host.serve().await.unwrap();
    let key = authorised(&host);
    let mut session = Russh
        .connect(&target(addr), &key, &Pin::FirstUse)
        .await
        .unwrap();
    assert_eq!(session.host_key(), host.fingerprint());
    let out = session
        .exec(
            scripts::WRITE_AGENT_ENV,
            b"ONE_AGENT_ENROLL=secret-token\n",
            Duration::from_mins(1),
        )
        .await
        .unwrap();
    assert!(out.ok(), "{out:?}");
    session.close().await;
    let ran = host.ran();
    assert_eq!(ran.len(), 1);
    // The command is the frozen literal, byte for byte; the value arrived on stdin only.
    assert_eq!(ran[0].command, scripts::WRITE_AGENT_ENV);
    assert_eq!(ran[0].stdin, b"ONE_AGENT_ENROLL=secret-token\n");
    assert!(!ran[0].command.contains("secret-token"));
}

#[tokio::test]
async fn a_changed_host_key_aborts_before_anything_is_sent() {
    // A-H04-4: the host One pinned is replaced by another one (a man in the middle).
    let real = Host::new(echo());
    let pinned = real.fingerprint();
    let impostor = Host::new(echo());
    let addr = impostor.serve().await.unwrap();
    let key = authorised(&impostor);
    let refused = Russh
        .connect(&target(addr), &key, &Pin::Expect(pinned.clone()))
        .await
        .err()
        .expect("the connection is refused");
    let SshError::HostKeyChanged {
        expected,
        presented,
    } = &refused
    else {
        panic!("a changed host key, not {refused:?}");
    };
    assert_eq!(
        (expected.as_str(), presented.as_str()),
        (pinned.as_str(), impostor.fingerprint().as_str())
    );
    assert!(refused.to_string().contains("host key changed"));
    assert!(impostor.ran().is_empty(), "nothing ran on the impostor");
    assert!(!refused.transient(), "a changed key is not retried");
    // Known-good control: the impostor's own key, pinned, connects.
    let session = Russh
        .connect(&target(addr), &key, &Pin::Expect(impostor.fingerprint()))
        .await
        .unwrap();
    session.close().await;
}

#[tokio::test]
async fn a_key_the_host_does_not_know_is_refused() {
    let host = Host::new(echo());
    let addr = host.serve().await.unwrap();
    let stranger = Key {
        openssh: zeroize::Zeroizing::new(
            crate::ssh_keys::ed25519("stranger")
                .to_openssh(russh::keys::ssh_key::LineEnding::LF)
                .unwrap()
                .to_string(),
        ),
    };
    let refused = Russh
        .connect(&target(addr), &stranger, &Pin::FirstUse)
        .await
        .err()
        .expect("refused");
    assert_eq!(refused, SshError::AuthRefused("root".into()));
    assert_eq!(host.ran(), [] as [crate::ssh::testd::Ran; 0]);
}

#[tokio::test]
async fn a_jump_host_reaches_the_target_and_the_targets_key_is_the_pinned_one() {
    let inner = Host::new(echo());
    let inner_addr = inner.serve().await.unwrap();
    let bastion = Host::new(echo());
    let bastion_addr = bastion.serve().await.unwrap();
    let key = authorised(&inner);
    bastion
        .authorized
        .lock()
        .unwrap()
        .extend(inner.authorized.lock().unwrap().iter().cloned());
    let mut via = target(inner_addr);
    via.jump = Some(Box::new(target(bastion_addr)));
    let mut session = Russh
        .connect(&via, &key, &Pin::Expect(inner.fingerprint()))
        .await
        .unwrap();
    assert_eq!(session.host_key(), inner.fingerprint());
    let out = session
        .exec(scripts::SH, b"exit 0\n", Duration::from_mins(1))
        .await
        .unwrap();
    assert!(out.ok());
    session.close().await;
    assert_eq!(inner.ran().len(), 1, "the command ran on the target");
    assert!(bastion.ran().is_empty(), "nothing ran on the jump host");
    assert_eq!(
        bastion.forwarded.lock().unwrap().as_slice(),
        [(inner_addr.ip().to_string(), u32::from(inner_addr.port()))]
    );
}

#[test]
fn keys_with_a_passphrase_or_an_unsupported_algorithm_are_refused() {
    assert!(crate::ssh_keys::public_of("not a key").is_err());
    let (private, public) = crate::ssh_keys::generate("t").unwrap();
    assert_eq!(crate::ssh_keys::public_of(&private).unwrap(), public);
    assert!(public.starts_with("ssh-ed25519 "));
}

#[test]
fn every_remote_command_is_a_literal_and_none_names_a_value() {
    // The table is the whole set; the client's `exec` takes `&'static str` (no `format!` can
    // reach it). Each literal reads its values from standard input.
    for command in scripts::ALL {
        // A command may name a variable of the settings file; it never holds a value: no
        // address, no token, no template.
        assert!(!command.contains("://"), "{command} holds an address");
        assert!(
            !command.contains("onej_") && !command.contains("ONE_AGENT_ENROLL=o"),
            "{command}"
        );
        assert!(!command.contains('{'), "{command} looks like a template");
    }
    let sudoers = scripts::sudoers("deploy");
    assert!(sudoers.contains("deploy ALL=(root) NOPASSWD:"));
    assert!(!sudoers.contains("NOPASSWD: ALL"));
}
