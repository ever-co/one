//! Who may subscribe to a plugin's real-time topics.
//!
//! The SSE/WS endpoint is one route for every plugin. Before it attaches a subscriber to a topic it
//! finds the rule whose prefix matches, and applies that rule's access level. A topic no rule
//! matches is refused — a plugin that forgot to declare its topics publishes into the void rather
//! than to everyone.

/// Who may subscribe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopicAccess {
    /// Anyone, signed in or not. Only for genuinely public facts (the reference plugin's demo).
    Public,
    /// The account named in the topic itself: `{prefix}{account_id}…`.
    OwnAccount,
    /// Members of the workspace named in the topic, holding the given permission:
    /// `{prefix}{workspace_id}…`.
    Workspace {
        /// The permission token required, e.g. `projects:read`.
        permission: &'static str,
    },
}

/// A topic namespace and its access rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TopicRule {
    /// The prefix, including its separator, e.g. `ws:` or `hello:`.
    pub prefix: &'static str,
    /// Who may subscribe.
    pub access: TopicAccess,
}

impl TopicRule {
    /// The id segment that follows the prefix (up to the next `:`), if the topic matches.
    #[must_use]
    pub fn subject<'t>(&self, topic: &'t str) -> Option<&'t str> {
        let rest = topic.strip_prefix(self.prefix)?;
        Some(rest.split(':').next().unwrap_or(rest))
    }
}

#[cfg(test)]
mod tests {
    use super::{TopicAccess, TopicRule};

    const WS: TopicRule = TopicRule {
        prefix: "ws:",
        access: TopicAccess::Workspace {
            permission: "projects:read",
        },
    };

    #[test]
    fn the_subject_is_the_segment_after_the_prefix() {
        assert_eq!(WS.subject("ws:01J9ABC:projects"), Some("01J9ABC"));
        assert_eq!(WS.subject("ws:01J9ABC"), Some("01J9ABC"));
        assert_eq!(WS.subject("user:01J9ABC"), None);
    }
}
