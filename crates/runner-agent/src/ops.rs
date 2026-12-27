//! Console v2 ops on the runner (spec 008; rule R65).
//!
//! The relay has already checked the op (writable viewer, strict shape, no content, once per
//! idempotency key). Here it takes effect in the session's checkout:
//!
//! - **The teaching verbs:** `init` scaffolds `.ever/instructions.md` and `.ever/journal/`.
//!   `memory` appends to `.ever/instructions.md`. `validate` checks the data repo, read-only,
//!   and answers with a report. The edits are data in the person's own repository; the session's
//!   push-back (or "save") carries them.
//! - **Everything else** is acknowledged with a content-free notice. `plan` and `rewind` are the
//!   person's own keystrokes (the page types `/plan …` or `/rewind …` into `0` and they press
//!   Enter), so the framework runs them under its own permission mode and hooks, as locally; an
//!   op says how. A profile applies when a console starts (`--profile`), so a `profile` op only
//!   says that: the session's profile is the one it started with.
//!
//! The teaching verbs touch `.ever/` only, never through a symbolic link, so nothing outside the
//! checkout is read or written.

use std::path::Path;

use serde_json::{Value, json};

/// The seed `.ever/instructions.md`.
const INSTRUCTIONS_SEED: &str = "# Instructions\n\nDurable guidance taught via `0 prefer/always/never/tone` \
— or edited directly with `0 memory <edit>` (the explicit escape hatch).\n";

/// What an op asks of the console: keystrokes for `0`, and control messages for the browsers.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Effect {
    pub(crate) keys: Option<Vec<u8>>,
    pub(crate) controls: Vec<Value>,
}

fn notice(session: &str, op: &str, text: &str) -> Value {
    json!({ "kind": "notice", "payload": { "sessionId": session, "op": op, "text": text } })
}

/// The largest `ever.yml` the check reads.
const MAX_YAML: u64 = 1024 * 1024;

/// The most YAML events the check reads before giving up (a 1 MiB file has far fewer).
const MAX_YAML_EVENTS: usize = 200_000;

/// Whether `text` is well-formed YAML, read as a stream of events: nothing is built, so an alias
/// that would expand to a billion nodes costs one event.
fn yaml_parses(text: &str) -> bool {
    let mut parser = yaml_rust2::parser::Parser::new_from_str(text);
    for _ in 0..MAX_YAML_EVENTS {
        match parser.next_token() {
            Ok((yaml_rust2::parser::Event::StreamEnd, _)) => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
}

/// Writes `path` whole or not at all: a save running at the same moment never commits half a
/// file.
async fn write_whole(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("tmp-{}", ulid::Ulid::new()));
    tokio::fs::write(&tmp, text).await?;
    if let Err(e) = tokio::fs::rename(&tmp, path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e);
    }
    Ok(())
}

/// Whether `path` is absent or a plain file (not a link, a directory or a FIFO).
async fn plain_or_absent(path: &Path) -> bool {
    match tokio::fs::symlink_metadata(path).await {
        Ok(m) => m.is_file(),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

async fn exists(path: &Path) -> bool {
    tokio::fs::try_exists(path).await.unwrap_or(false)
}

/// Whether `path` is a symbolic link (one the teaching verbs never follow).
async fn is_link(path: &Path) -> bool {
    tokio::fs::symlink_metadata(path)
        .await
        .is_ok_and(|m| m.file_type().is_symlink())
}

/// Whether the teaching verbs may touch `.ever/` in `dir`: no symbolic link on the way.
async fn safe_ever(dir: &Path) -> bool {
    for rel in [".ever", ".ever/instructions.md", ".ever/journal"] {
        if is_link(&dir.join(rel)).await {
            return false;
        }
    }
    true
}

/// `ever.yml`'s problem, if any: missing, a link, too large, or not YAML. Parsed off the async
/// workers.
async fn yaml_problem(path: std::path::PathBuf) -> Option<String> {
    let Ok(meta) = tokio::fs::symlink_metadata(&path).await else {
        return Some("ever.yml is missing".to_owned());
    };
    if meta.file_type().is_symlink() {
        return Some("ever.yml is a symbolic link; it is not read".to_owned());
    }
    if !meta.is_file() {
        return Some("ever.yml is not a regular file; it is not read".to_owned());
    }
    if meta.len() > MAX_YAML {
        return Some("ever.yml is larger than 1 MiB; it is not read".to_owned());
    }
    let Ok(text) = tokio::fs::read_to_string(&path).await else {
        return Some("ever.yml could not be read".to_owned());
    };
    let parses = tokio::task::spawn_blocking(move || yaml_parses(&text))
        .await
        .unwrap_or(false);
    (!parses).then(|| "ever.yml does not parse as YAML".to_owned())
}

/// The platform's quick check (the `validate` teaching verb), read-only: whether `ever.yml`
/// parses and `.ever/` is scaffolded. The framework's own `0 validate` checks more.
async fn validate(dir: &Path) -> Value {
    let mut schema_errors = Vec::new();
    if let Some(problem) = yaml_problem(dir.join("ever.yml")).await {
        schema_errors.push(problem);
    }
    for (rel, label) in [
        (
            ".ever/instructions.md",
            ".ever/instructions.md is missing — run `0 init`",
        ),
        (".ever/journal", ".ever/journal/ is missing — run `0 init`"),
    ] {
        if !exists(&dir.join(rel)).await {
            schema_errors.push(label.to_owned());
        }
    }
    json!({ "kind": "validate", "payload": {
        "schemaErrors": schema_errors, "staleFacts": [], "contradictions": [], "mutated": false } })
}

/// A teaching verb in the checkout: what it did, as a control message.
async fn teach(verb: &str, edit: &str, dir: &Path, session: &str) -> Value {
    let instructions = dir.join(".ever/instructions.md");
    if verb != "validate" && !(safe_ever(dir).await && plain_or_absent(&instructions).await) {
        return notice(
            session,
            "teach",
            ".ever/ holds a symbolic link; the console does not write through it.",
        );
    }
    match verb {
        "init" => {
            let done = async {
                tokio::fs::create_dir_all(dir.join(".ever/journal")).await?;
                if !exists(&instructions).await {
                    write_whole(&instructions, INSTRUCTIONS_SEED).await?;
                }
                Ok::<(), std::io::Error>(())
            }
            .await;
            notice(
                session,
                "teach",
                if done.is_ok() {
                    "Scaffolded .ever/instructions.md and .ever/journal/ (saved with the session)."
                } else {
                    "0 init could not write to the checkout."
                },
            )
        }
        "memory" => {
            let edit = edit.trim();
            let done = async {
                // Only a missing file starts from the seed: one that cannot be read is left alone.
                let current = match tokio::fs::read_to_string(&instructions).await {
                    Ok(text) => text,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        INSTRUCTIONS_SEED.to_owned()
                    }
                    Err(e) => return Err(e),
                };
                let joined = if current.ends_with('\n') {
                    format!("{current}\n{edit}\n")
                } else {
                    format!("{current}\n\n{edit}\n")
                };
                tokio::fs::create_dir_all(dir.join(".ever")).await?;
                write_whole(&instructions, &joined).await
            }
            .await;
            notice(
                session,
                "teach",
                if done.is_ok() {
                    "Added to .ever/instructions.md (saved with the session)."
                } else {
                    "0 memory could not write to the checkout."
                },
            )
        }
        _ => validate(dir).await,
    }
}

/// The answer to an op that arrives after the program exited: nothing changes.
pub(crate) fn too_late(op: &Value, session: &str) -> Effect {
    let kind = op.get("kind").and_then(Value::as_str).unwrap_or("teach");
    Effect {
        keys: None,
        controls: vec![notice(
            session,
            if matches!(
                kind,
                "teach"
                    | "plan"
                    | "worker"
                    | "checkpoint"
                    | "rewind"
                    | "profile"
                    | "promote"
                    | "rollback"
            ) {
                kind
            } else {
                "teach"
            },
            "The session has ended: nothing was changed.",
        )],
    }
}

/// Applies one op in `dir` for `session`. Errors become a notice: an op never breaks the session.
pub(crate) async fn apply(op: &Value, dir: &Path, session: &str) -> Effect {
    let kind = op.get("kind").and_then(Value::as_str).unwrap_or_default();
    let text = |k: &str| op.get(k).and_then(Value::as_str).unwrap_or_default();
    let mut effect = Effect::default();
    match kind {
        "teach" => effect
            .controls
            .push(teach(text("verb"), text("edit"), dir, session).await),
        "plan" => effect.controls.push(notice(
            session,
            "plan",
            "Type /plan and what should change in the console, then press Enter: nothing is applied in plan mode.",
        )),
        "rewind" => effect.controls.push(notice(
            session,
            "rewind",
            "Type /rewind and the checkpoint in the console, then press Enter.",
        )),
        "profile" => effect.controls.push(notice(
            session,
            "profile",
            "A profile applies when a console starts: start a new console with it.",
        )),
        "worker" => effect.controls.push(notice(
            session,
            "worker",
            "Background workers are dispatched by /loop and /workflow in the console.",
        )),
        "checkpoint" => effect.controls.push(notice(
            session,
            "checkpoint",
            "0 takes a checkpoint each turn; /rewind lists them.",
        )),
        "promote" | "rollback" => effect.controls.push(notice(
            session,
            kind,
            "Promote and roll back from Deployments: they re-point production, never the session.",
        )),
        _ => {}
    }
    effect
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]
    use serde_json::json;

    use super::apply;

    #[tokio::test]
    async fn teaching_verbs_edit_the_checkout_and_validate_reads_it() {
        let dir = std::env::temp_dir().join(format!("one-ops-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let validated = apply(&json!({ "kind": "teach", "verb": "validate" }), &dir, "s").await;
        let report = &validated.controls[0]["payload"];
        assert_eq!(report["mutated"], false);
        assert_eq!(report["schemaErrors"].as_array().unwrap().len(), 3);

        apply(&json!({ "kind": "teach", "verb": "init" }), &dir, "s").await;
        assert!(dir.join(".ever/journal").is_dir());
        apply(
            &json!({ "kind": "teach", "verb": "memory", "edit": "Prefer short pages." }),
            &dir,
            "s",
        )
        .await;
        let instructions = std::fs::read_to_string(dir.join(".ever/instructions.md")).unwrap();
        assert!(
            instructions.starts_with("# Instructions")
                && instructions.ends_with("Prefer short pages.\n")
        );

        std::fs::write(dir.join("ever.yml"), "site: [unclosed").unwrap();
        let validated = apply(&json!({ "kind": "teach", "verb": "validate" }), &dir, "s").await;
        assert_eq!(
            validated.controls[0]["payload"]["schemaErrors"],
            json!(["ever.yml does not parse as YAML"])
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn nothing_is_typed_for_the_person() {
        let dir = std::env::temp_dir();
        for op in [
            json!({ "kind": "plan", "intent": "a careers page\r/deploy" }),
            json!({ "kind": "rewind", "checkpointId": "c3" }),
            json!({ "kind": "profile", "profileName": "staging" }),
        ] {
            let effect = apply(&op, &dir, "s").await;
            assert!(effect.keys.is_none(), "{op}");
            assert_eq!(effect.controls.len(), 1);
            assert_eq!(effect.controls[0]["kind"], "notice", "{op}");
        }
    }

    #[test]
    fn an_alias_bomb_is_read_as_events() {
        use std::fmt::Write as _;
        let mut bomb = String::from(
            "a: &a [x, x, x, x, x, x, x, x, x, x]
",
        );
        for level in 1..12 {
            let prev = if level == 1 {
                "a".to_owned()
            } else {
                format!("l{}", level - 1)
            };
            let items = vec![format!("*{prev}"); 10].join(", ");
            let _ = writeln!(bomb, "l{level}: &l{level} [{items}]");
        }
        assert!(super::yaml_parses(&bomb), "parsed without expanding");
        assert!(!super::yaml_parses("site: [unclosed"));
    }

    #[tokio::test]
    async fn validate_reads_only_a_small_plain_ever_yml() {
        let dir = std::env::temp_dir().join(format!("one-ops-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("ever.yml"),
            "x".repeat(usize::try_from(super::MAX_YAML).unwrap() + 1),
        )
        .unwrap();
        let validated = apply(&json!({ "kind": "teach", "verb": "validate" }), &dir, "s").await;
        assert!(
            validated.controls[0]["payload"]["schemaErrors"][0]
                .as_str()
                .unwrap()
                .contains("larger than 1 MiB")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_teaching_verbs_never_write_through_a_link() {
        let dir = std::env::temp_dir().join(format!("one-ops-{}", ulid::Ulid::new()));
        let outside = std::env::temp_dir().join(format!("one-outside-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join(".ever")).unwrap();
        apply(
            &json!({ "kind": "teach", "verb": "memory", "edit": "x" }),
            &dir,
            "s",
        )
        .await;
        assert!(!outside.join("instructions.md").exists());
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(outside);
    }
}
