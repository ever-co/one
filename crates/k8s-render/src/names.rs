//! Names, labels and annotations of everything Ever One writes into a cluster (spec 028 / H07
//! decisions 10 and 24, ruling R-2: the prefix is `one.ever.co/`).
//!
//! Every name here is a pure function of ids, so the adapter, the `GitOps` layout and a person
//! reading a cluster agree on it.

use ever_one_deploy_api::workload::sha256;

/// The value of `app.kubernetes.io/managed-by` on every object.
pub const MANAGED_BY: &str = "ever-one";

/// Label keys.
pub mod label {
    /// `app.kubernetes.io/managed-by`.
    pub const MANAGED_BY: &str = "app.kubernetes.io/managed-by";
    /// `app.kubernetes.io/name`: the resource's object name.
    pub const NAME: &str = "app.kubernetes.io/name";
    /// `app.kubernetes.io/instance`: the resource's id.
    pub const INSTANCE: &str = "app.kubernetes.io/instance";
    /// `app.kubernetes.io/component`: the process.
    pub const COMPONENT: &str = "app.kubernetes.io/component";
    /// On a namespace Ever One manages.
    pub const MANAGED: &str = "one.ever.co/managed";
    /// The owning workspace's id.
    pub const WORKSPACE: &str = "one.ever.co/workspace";
    /// The project's id.
    pub const PROJECT: &str = "one.ever.co/project";
    /// The environment's id.
    pub const ENVIRONMENT: &str = "one.ever.co/environment";
    /// The resource's id.
    pub const RESOURCE: &str = "one.ever.co/resource";
    /// A per-ref instance of the resource.
    pub const REF: &str = "one.ever.co/ref";
    /// The process's name.
    pub const PROCESS: &str = "one.ever.co/process";
    /// The route's name.
    pub const ROUTE: &str = "one.ever.co/route";
    /// The release that last applied the object (object metadata only, never a pod template: a
    /// new release must not restart a process whose definition did not change).
    pub const RELEASE: &str = "one.ever.co/release";
    /// Who may reach the pod, on a helper only its app reaches (spec 089 / H68 decision 12):
    /// `app`. The namespace's policy leaves such pods to their app's own policy.
    pub const REACH: &str = "one.ever.co/reach";
}

/// Annotation keys.
pub mod annotation {
    /// The hash of a process's whole definition (`Workload::process_hashes`).
    pub const SPEC_HASH: &str = "one.ever.co/spec-hash";
    /// The hash of a process's definition without its replica count. It is also on the pod
    /// template, so the template changes exactly when the definition does.
    pub const TEMPLATE_HASH: &str = "one.ever.co/template-hash";
    /// The image digest of the definition.
    pub const IMAGE_DIGEST: &str = "one.ever.co/image-digest";
    /// The hash of a route's or a volume's definition.
    pub const PART_HASH: &str = "one.ever.co/part-hash";
    /// The workload's hash, on the object that holds its export copy.
    pub const WORKLOAD_HASH: &str = "one.ever.co/workload-hash";
    /// The replica count the workload asks for (with an autoscaler, where it starts).
    pub const REPLICAS: &str = "one.ever.co/replicas";
    /// Set to `true` by a person to stop Ever One from correcting drift on an object.
    pub const PAUSED: &str = "one.ever.co/paused";
}

/// The longest name a namespace or a label value may have.
const DNS_LABEL_MAX: usize = 63;

/// The longest name given to a Deployment: its pods append a hash and a suffix, and a pod's name
/// is also its host name.
const WORKLOAD_NAME_MAX: usize = 52;

/// `text` as the characters a DNS label may hold: lowercase letters, digits and single hyphens,
/// no hyphen at either end.
#[must_use]
pub fn dns_safe(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_owned()
}

/// Six hexadecimal characters that tell two cut names apart.
fn short_hash(text: &str) -> String {
    sha256(text)
        .trim_start_matches("sha256:")
        .chars()
        .take(6)
        .collect()
}

/// `name` when it fits in `max` characters; otherwise its start, a hyphen and a hash of the
/// whole name, so two long names never collide after the cut.
fn fitted(name: &str, max: usize) -> String {
    if name.len() <= max {
        return name.to_owned();
    }
    let keep = max.saturating_sub(7);
    let head: String = name.chars().take(keep).collect();
    format!("{}-{}", head.trim_end_matches('-'), short_hash(name))
}

/// The namespace of one project environment on a cluster (decision 10): `ever-<project>-<env>`,
/// each part cut to 24 characters, with a hash of the uncut parts when either was cut (ids end in
/// their random part, so a cut alone could make two namespaces one). A per-ref instance gets
/// `-<ref>` after the environment. `tenant` (a workspace's id) is hashed into the name on a
/// cluster that several workspaces share.
#[must_use]
pub fn namespace_name(
    project: &str,
    environment: &str,
    instance: Option<&str>,
    tenant: Option<&str>,
) -> String {
    let part = |text: &str| -> (String, bool) {
        let safe = dns_safe(text);
        let cut: String = safe.chars().take(24).collect();
        let was_cut = cut.len() < safe.len() || safe != text;
        (cut.trim_end_matches('-').to_owned(), was_cut)
    };
    let (p, p_cut) = part(project);
    let (e, e_cut) = part(environment);
    let mut name = format!("ever-{p}-{e}");
    let mut needs_hash = p_cut || e_cut;
    if let Some(instance) = instance {
        let (i, i_cut) = part(instance);
        let short: String = i.chars().take(8).collect();
        name = format!("{name}-{short}");
        needs_hash |= i_cut || short.len() < i.len();
    }
    let whole = format!(
        "{project}\n{environment}\n{}\n{}",
        instance.unwrap_or_default(),
        tenant.unwrap_or_default()
    );
    if needs_hash || tenant.is_some() {
        name = format!("{}-{}", name.trim_end_matches('-'), short_hash(&whole));
    }
    if name.len() > DNS_LABEL_MAX {
        let head: String = name.chars().take(DNS_LABEL_MAX - 7).collect();
        name = format!("{}-{}", head.trim_end_matches('-'), short_hash(&whole));
    }
    name
}

/// The object name of a resource on a cluster: its slug when the caller knows one, else its id,
/// as a DNS label that starts with a letter (a Service's name must).
#[must_use]
pub fn resource_name(slug_or_id: &str) -> String {
    let safe = dns_safe(slug_or_id);
    let safe = if safe.starts_with(|c: char| c.is_ascii_lowercase()) {
        safe
    } else {
        format!("r-{safe}")
    };
    fitted(&safe, 40)
}

/// `<resource>-<suffix>`, short enough for a Deployment and its pods.
#[must_use]
pub fn child_name(resource: &str, suffix: &str) -> String {
    fitted(
        &format!("{resource}-{}", dns_safe(suffix)),
        WORKLOAD_NAME_MAX,
    )
}

/// `text` as a label value: at most 63 characters of letters, digits, `-`, `_` and `.`, starting
/// and ending with a letter or a digit. An id is one already; anything else is made one.
#[must_use]
pub fn label_value(text: &str) -> String {
    let ok = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    let cleaned: String = text.chars().map(|c| if ok(c) { c } else { '-' }).collect();
    let trimmed = cleaned.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    if trimmed.len() <= DNS_LABEL_MAX {
        return trimmed.to_owned();
    }
    let head: String = trimmed.chars().take(DNS_LABEL_MAX - 7).collect();
    format!(
        "{}-{}",
        head.trim_end_matches(|c: char| !c.is_ascii_alphanumeric()),
        short_hash(text)
    )
}

#[cfg(test)]
mod tests {
    use super::{child_name, dns_safe, label_value, namespace_name, resource_name};

    fn is_dns_label(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= 63
            && !name.starts_with('-')
            && !name.ends_with('-')
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    }

    #[test]
    fn a_namespace_is_named_after_its_project_and_environment() {
        assert_eq!(
            namespace_name("shop", "production", None, None),
            "ever-shop-production"
        );
        assert_eq!(dns_safe("Shop_Front!"), "shop-front");
        // A shared cluster keeps two workspaces' `shop` apart.
        let a = namespace_name("shop", "production", None, Some("ws_a"));
        let b = namespace_name("shop", "production", None, Some("ws_b"));
        assert!(a.starts_with("ever-shop-production-") && a != b);
    }

    #[test]
    fn ids_that_differ_only_in_their_tail_get_different_namespaces() {
        // Two ULIDs of the same millisecond: the same first characters, another random tail.
        let one = namespace_name(
            "prj_01JABCDEFGHJKMNPQRSTVWXYZ0",
            "env_01JABCDEFGHJKMNPQRSTVWXYZ0",
            None,
            None,
        );
        let two = namespace_name(
            "prj_01JABCDEFGHJKMNPQRSTVWXYZ1",
            "env_01JABCDEFGHJKMNPQRSTVWXYZ0",
            None,
            None,
        );
        assert_ne!(one, two);
        assert!(is_dns_label(&one) && is_dns_label(&two), "{one} {two}");
        assert_eq!(
            one,
            namespace_name(
                "prj_01JABCDEFGHJKMNPQRSTVWXYZ0",
                "env_01JABCDEFGHJKMNPQRSTVWXYZ0",
                None,
                None
            ),
            "the same ids always give the same namespace"
        );
        let preview = namespace_name("shop", "preview", Some("feature/login-form"), None);
        assert!(
            is_dns_label(&preview) && preview.starts_with("ever-shop-preview-feature-"),
            "{preview}"
        );
    }

    #[test]
    fn object_names_are_dns_labels_that_start_with_a_letter() {
        assert_eq!(resource_name("web"), "web");
        let from_id = resource_name("res_01JABCDEFGHJKMNPQRSTVWXYZ0");
        assert_eq!(from_id, "res-01jabcdefghjkmnpqrstvwxyz0");
        assert_eq!(resource_name("01abc"), "r-01abc");
        let long = child_name(&from_id, &"p".repeat(41));
        assert!(is_dns_label(&long) && long.len() <= 52, "{long}");
        assert_ne!(
            child_name(&from_id, &format!("{}a", "p".repeat(40))),
            child_name(&from_id, &format!("{}b", "p".repeat(40))),
            "two long names stay apart after the cut"
        );
        assert_eq!(child_name("web", "worker"), "web-worker");
    }

    #[test]
    fn label_values_are_valid_whatever_they_are_given() {
        assert_eq!(label_value("res_01JABC"), "res_01JABC");
        assert_eq!(label_value("feature/login form"), "feature-login-form");
        assert_eq!(label_value("-x-"), "x");
        let long = label_value(&"a".repeat(100));
        assert!(long.len() <= 63 && long.starts_with('a'));
    }
}
