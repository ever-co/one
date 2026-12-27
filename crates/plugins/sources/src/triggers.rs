//! The workflow triggers `push` and `tag` (spec 082 / H61; plan §14, the H08 row).
//!
//! Both listen to `source.changed`, which routing appends once per binding a push or a tag
//! reaches (after ref matching, skip markers and watch paths), so a workflow starts on what a
//! resource would deploy, never on a raw host delivery. Registered into the `FlowTriggers` slot
//! when the server has one: this plugin depends on no workflow plugin.
//!
//! - `push`: filter `resource` (one resource's id; any of the workspace's when absent), `branch`
//!   (a glob over the branch name, `main`, `release/*`) and `paths` (globs; the push fires when
//!   one of the paths it changed fits one). The paths are `source.changed`'s `changed_paths`:
//!   when the list is unknown (a capped list from the host while the binding watches
//!   everything, or a host that sends no list, as a poller) or longer than 100 paths or 32 KiB,
//!   it is `null` and the push counts as touching everything. So a binding
//!   that watches everything on a host that sends no list never filters on `paths`.
//! - `tag`: filter `resource` and `tag` (a glob over the tag name, `v*`).
//!
//! In a glob, `*` and `?` stay within one path segment (`release/*` fits `release/1`, not
//! `release/1/rc`) and `**` crosses segments (`apps/**`). A glob that does not read fits nothing.
//!
//! A run knows the commit, its short form, the branch or tag, the full ref, and the resource,
//! project and environment ids (`{{trigger.<field>}}`): names and ids, never file contents. The
//! debounce key is the commit, so one commit that reaches several resources within the debounce
//! (10 seconds unless the trigger names one) starts one run. The subject is the resource, so a
//! hold on it holds its pushes.

use std::sync::Arc;
use std::time::Duration;

use ever_one_core::Event;
use ever_one_flow_api::FlowTriggers;
use ever_one_flow_api::step::{Output, ValueKind};
use ever_one_flow_api::trigger::{
    Fired, Subject, SubjectKind, TriggerKindSpec, TriggerMatch, TriggerSource,
};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde_json::{Map, Value, json};

/// The plugin that registers them.
const OWNER: &str = "sources";
/// The event both listen to.
const CHANGED: &str = "source.changed";
/// The debounce a trigger gets when it names none: the events of one commit's bindings come
/// within it.
const DEBOUNCE: Duration = Duration::from_secs(10);

const fn field(name: &'static str, description: &'static str) -> Output {
    Output {
        name,
        kind: ValueKind::String,
        description,
    }
}

const COMMIT: Output = field("commit", "The commit's full id.");
const COMMIT_SHORT: Output = field("commit_short", "The commit's id, shortened.");
const REF: Output = field(
    "ref",
    "The full ref (`refs/heads/main`, `refs/tags/v1.2.0`).",
);
const RESOURCE: Output = field("resource", "The id of the resource whose source moved.");
const PROJECT: Output = field("project", "The resource's project id.");
const ENVIRONMENT: Output = field("environment", "The resource's environment id.");

/// `push`: a branch a bound resource follows moved.
pub(crate) const PUSH: TriggerKindSpec = TriggerKindSpec {
    sentence: "When {filter.branch} of {filter.resource} gets a push",
    filter: push_filter,
    fields: &[
        COMMIT,
        COMMIT_SHORT,
        field("branch", "The branch that moved."),
        REF,
        RESOURCE,
        PROJECT,
        ENVIRONMENT,
    ],
    source: TriggerSource::Event { types: &[CHANGED] },
    debounce: DEBOUNCE,
    holdable: true,
    ..TriggerKindSpec::new("push", OWNER, "A push")
};

/// `tag`: a tag a bound resource follows was pushed.
pub(crate) const TAG: TriggerKindSpec = TriggerKindSpec {
    sentence: "When {filter.resource} gets a tag {filter.tag}",
    filter: tag_filter,
    fields: &[
        COMMIT,
        COMMIT_SHORT,
        field("tag", "The tag's name."),
        REF,
        RESOURCE,
        PROJECT,
        ENVIRONMENT,
    ],
    source: TriggerSource::Event { types: &[CHANGED] },
    debounce: DEBOUNCE,
    holdable: true,
    ..TriggerKindSpec::new("tag", OWNER, "A tag")
};

fn push_filter() -> Value {
    json!({
        "type": "object",
        "properties": {
            "resource": { "type": "string", "maxLength": 64, "description": "Only this resource's pushes (its id); any resource's when absent." },
            "branch": { "type": "string", "maxLength": 255, "description": "A glob over the branch name (`main`, `release/*`; `*` stays within one segment, `**` crosses them); any branch when absent." },
            "paths": { "type": "array", "maxItems": 50, "items": { "type": "string", "maxLength": 255 }, "description": "Globs over the paths the push changed (`docs/**`, `*.md`; `*` stays within one segment, `**` crosses them); any path when absent. A push whose list of changed paths is unknown, over 100 paths or over 32 KiB counts as touching every path; so on a host that sends no list of changed files, a binding that watches every path never filters." }
        },
        "additionalProperties": false
    })
}

fn tag_filter() -> Value {
    json!({
        "type": "object",
        "properties": {
            "resource": { "type": "string", "maxLength": 64, "description": "Only this resource's tags (its id); any resource's when absent." },
            "tag": { "type": "string", "maxLength": 255, "description": "A glob over the tag name (`v*`; `*` stays within one segment, `**` crosses them); any tag when absent." }
        },
        "additionalProperties": false
    })
}

/// Registers `push` and `tag` into `triggers`.
pub(crate) fn register(triggers: &FlowTriggers) {
    let _ = triggers.register(PUSH, Some(Arc::new(Changed { tag: false })));
    let _ = triggers.register(TAG, Some(Arc::new(Changed { tag: true })));
}

/// The globs `patterns` as one set, compiled once (`*` within a segment, `**` across them); a
/// pattern that does not read is left out, so it fits nothing.
fn glob_set<'a>(patterns: impl IntoIterator<Item = &'a str>) -> GlobSet {
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        if let Ok(glob) = GlobBuilder::new(pattern).literal_separator(true).build() {
            set.add(glob);
        }
    }
    set.build().unwrap_or_else(|_| GlobSet::empty())
}

/// Whether `text` fits the glob `pattern`.
fn fits(pattern: &str, text: &str) -> bool {
    glob_set([pattern]).is_match(text)
}

/// Matches `source.changed` for `push` (`tag: false`) or `tag`.
struct Changed {
    tag: bool,
}

impl TriggerMatch for Changed {
    fn matches(&self, filter: &Value, event: &Event) -> Option<Fired> {
        let data = event.data.as_object()?;
        let (kind, prefix, name_field) = if self.tag {
            ("tag", "refs/tags/", "tag")
        } else {
            ("push", "refs/heads/", "branch")
        };
        if data.get("trigger").and_then(Value::as_str) != Some(kind) {
            return None;
        }
        let git_ref = data.get("ref").and_then(Value::as_str)?;
        let name = git_ref.strip_prefix(prefix)?;
        let commit = data.get("commit").and_then(Value::as_str)?;
        let resource = data.get("resource_id").and_then(Value::as_str)?;
        if let Some(wanted) = filter.get("resource").and_then(Value::as_str)
            && wanted != resource
        {
            return None;
        }
        if let Some(pattern) = filter.get(name_field).and_then(Value::as_str)
            && !fits(pattern, name)
        {
            return None;
        }
        // The paths the push changed; `null` (unknown, or too many) touches everything.
        if !self.tag
            && let Some(globs) = filter.get("paths").and_then(Value::as_array)
            && let Some(changed) = data.get("changed_paths").and_then(Value::as_array)
        {
            let set = glob_set(globs.iter().filter_map(Value::as_str));
            if !changed
                .iter()
                .filter_map(Value::as_str)
                .any(|path| set.is_match(path))
            {
                return None;
            }
        }
        let mut fields = Map::new();
        fields.insert("commit".into(), json!(commit));
        fields.insert(name_field.into(), json!(name));
        fields.insert("ref".into(), json!(git_ref));
        fields.insert("resource".into(), json!(resource));
        for (from, to) in [
            ("commit_short", "commit_short"),
            ("project_id", "project"),
            ("environment_id", "environment"),
        ] {
            if let Some(value) = data.get(from).and_then(Value::as_str) {
                fields.insert(to.into(), json!(value));
            }
        }
        Some(Fired {
            fields,
            subject: Some(Subject {
                kind: SubjectKind::Resource,
                id: resource.to_owned(),
            }),
            bucket: commit.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed(trigger: &str, git_ref: &str, paths: &[&str]) -> Event {
        changed_with(trigger, git_ref, &json!(paths))
    }

    /// `source.changed` whose `changed_paths` is `paths` (`null`: unknown or too many), and whose
    /// watch-matched list (`other/x`) the filter never reads.
    fn changed_with(trigger: &str, git_ref: &str, paths: &Value) -> Event {
        Event::new(
            ulid::Ulid::new(),
            1,
            format!("sources:{}", ever_one_core::WorkspaceId::new()),
            CHANGED,
            time::OffsetDateTime::UNIX_EPOCH,
            json!({ "resource_id": "res_api", "project_id": "prj_a", "environment_id": null,
                    "kind": "git", "trigger": trigger, "ref": git_ref, "commit": "c0ffee1234",
                    "commit_short": "c0ffee1", "matched_paths": ["other/x"],
                    "changed_paths": paths }),
        )
    }

    #[test]
    fn a_push_fires_on_its_branch_resource_and_paths() {
        let push = Changed { tag: false };
        let event = changed("push", "refs/heads/release/1", &["apps/api/main.rs"]);
        let fired = push
            .matches(
                &json!({ "branch": "release/*", "resource": "res_api", "paths": ["apps/api/**"] }),
                &event,
            )
            .unwrap();
        assert_eq!(
            Value::Object(fired.fields),
            json!({ "commit": "c0ffee1234", "commit_short": "c0ffee1", "branch": "release/1",
                    "ref": "refs/heads/release/1", "resource": "res_api", "project": "prj_a" })
        );
        assert_eq!(fired.bucket, "c0ffee1234");
        assert_eq!(fired.subject.unwrap().id, "res_api");
        assert!(push.matches(&json!({}), &event).is_some(), "no filter: any");
        assert!(push.matches(&json!({ "branch": "main" }), &event).is_none());
        assert!(
            push.matches(&json!({ "resource": "res_web" }), &event)
                .is_none()
        );
        assert!(
            push.matches(&json!({ "paths": ["apps/web/**"] }), &event)
                .is_none()
        );
        let unknown = changed_with("push", "refs/heads/release/1", &Value::Null);
        assert!(
            push.matches(&json!({ "paths": ["apps/web/**"] }), &unknown)
                .is_some(),
            "no file list: touching everything"
        );
        assert!(
            push.matches(
                &json!({ "paths": ["apps/web/**"] }),
                &changed("push", "refs/heads/main", &[])
            )
            .is_none(),
            "a push that changed nothing listed touches no path"
        );
        assert!(
            push.matches(&json!({}), &changed("tag", "refs/tags/v1", &[]))
                .is_none()
        );
    }

    /// `paths` reads the paths the push changed, never the
    /// watch-matched list; past the 20th path a fit still fires; `*` stays within a segment and
    /// `**` crosses them, for paths and branches alike; a glob that does not read fits nothing,
    /// beside one that fits.
    #[test]
    fn paths_read_what_the_push_changed_and_a_star_stays_in_its_segment() {
        let push = Changed { tag: false };
        let docs = json!({ "paths": ["docs/**"] });
        let many: Vec<String> = (0..60).map(|n| format!("apps/api/{n}.rs")).collect();
        let mut late: Vec<&str> = many.iter().map(String::as_str).collect();
        late.push("docs/guide.md");
        let main = "refs/heads/main";
        assert!(
            push.matches(&docs, &changed("push", main, &["apps/api/main.rs"]))
                .is_none(),
            "a push outside docs/ does not fire it"
        );
        assert!(
            push.matches(
                &json!({ "paths": ["other/**"] }),
                &changed("push", main, &["apps/api/main.rs"])
            )
            .is_none(),
            "the watch-matched list is not read"
        );
        assert!(
            push.matches(&docs, &changed("push", main, &late)).is_some(),
            "the 61st path fits"
        );
        let star = json!({ "paths": ["docs/*"] });
        assert!(
            push.matches(&star, &changed("push", main, &["docs/a.md"]))
                .is_some()
        );
        assert!(
            push.matches(&star, &changed("push", main, &["docs/deep/a.md"]))
                .is_none(),
            "`*` stays within its segment"
        );
        assert!(
            push.matches(
                &json!({ "paths": ["*.md"] }),
                &changed("push", main, &["README.md"])
            )
            .is_some()
        );
        assert!(
            push.matches(
                &json!({ "branch": "release/*" }),
                &changed("push", "refs/heads/release/1/rc", &[])
            )
            .is_none(),
            "`*` stays within its segment in a branch too"
        );
        assert!(
            push.matches(
                &json!({ "branch": "release/**" }),
                &changed("push", "refs/heads/release/1/rc", &[])
            )
            .is_some()
        );
        assert!(
            push.matches(
                &json!({ "paths": ["docs/[", "apps/**"] }),
                &changed("push", main, &["apps/api/main.rs"])
            )
            .is_some(),
            "a glob that does not read is left out"
        );
        assert!(
            push.matches(
                &json!({ "paths": ["docs/["] }),
                &changed("push", main, &["docs/["])
            )
            .is_none(),
            "and fits nothing"
        );
    }

    #[test]
    fn a_tag_fires_on_its_name() {
        let tag = Changed { tag: true };
        let event = changed("tag", "refs/tags/v1.2.0", &[]);
        let fired = tag.matches(&json!({ "tag": "v*" }), &event).unwrap();
        assert_eq!(fired.fields["tag"], "v1.2.0");
        assert!(
            tag.matches(&json!({ "tag": "release-*" }), &event)
                .is_none()
        );
        assert!(
            tag.matches(&json!({}), &changed("push", "refs/heads/main", &[]))
                .is_none()
        );
    }

    #[test]
    fn both_register_and_declare_what_they_fill() {
        let triggers = FlowTriggers::new();
        register(&triggers);
        for id in ["push", "tag"] {
            let kind = triggers.get(id).unwrap();
            assert_eq!(kind.spec.owner, "sources");
            assert!(kind.spec.field("commit").is_some());
        }
    }
}
