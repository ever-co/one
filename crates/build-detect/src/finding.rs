//! What a detection reports: a [`Finding`] with its [`Level`] and, when the caller can act on it,
//! the [`Next`] thing to do (spec 083 / H62).
//!
//! The detector's own types, so the builds (spec 032 / H11) and the resource model (H42) use the
//! detector without the deploy flow's pre-flight contract. They read on the wire as that
//! contract's findings do (the same keys, codes and levels), and `deploy-flow` maps them to it
//! where it reads a detection. The tier check keeps this crate apart from the contract.

use serde::{Deserialize, Serialize};

/// The check id the detector's own findings carry.
pub const CHECK: &str = "detect";

/// Declares a field-less enum and its `ALL`, every variant in declaration order, from one list: a
/// variant added to the enum is in `ALL` by construction, so a loop over `ALL` meets it (a list
/// written beside the enum by hand could leave it out).
macro_rules! listed {
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            $($(#[$variant_meta:meta])* $variant:ident,)+
        }
    ) => {
        $(#[$meta])*
        pub enum $name {
            $($(#[$variant_meta])* $variant,)+
        }

        impl $name {
            /// Every variant, in declaration order.
            pub const ALL: [Self; [$(stringify!($variant)),+].len()] = [$(Self::$variant),+];
        }
    };
}

listed! {
    /// How much a finding matters.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Level {
        /// The detection cannot be deployed as it is: a deploy refuses while one is listed.
        Blocker,
        /// It may work, but something is off or could not be read.
        Warning,
        /// Worth knowing.
        Info,
    }
}

listed! {
    /// What the caller supplies or does next: the codes a console, the CLI and an agent act on
    /// without reading prose. The detector asks for no connection, target, name or domain; the
    /// deploy flow does.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Next {
        /// Give a variable a value.
        SetVariable,
        /// Choose the port the app listens on.
        PickPort,
        /// Choose the directory to deploy in a repository with several.
        PickRoot,
        /// Give build and start commands, or add a Dockerfile.
        SetBuild,
        /// Nothing is missing.
        Ready,
    }
}

impl Next {
    /// The wire code (`set_variable`, `pick_port`, …).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SetVariable => "set_variable",
            Self::PickPort => "pick_port",
            Self::PickRoot => "pick_root",
            Self::SetBuild => "set_build",
            Self::Ready => "ready",
        }
    }
}

/// One thing the detection found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    /// A stable code (`detect.unknown_layout`, `detect.several_roots`).
    pub code: String,
    /// How much it matters.
    pub level: Level,
    /// What it is about: a file, a port, `repository`.
    pub subject: String,
    /// What to do about it, in words a person acts on.
    pub fix: String,
    /// The action code the caller offers for it, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<Next>,
    /// [`CHECK`], as a pre-flight finding names the check that reported it.
    #[serde(default)]
    pub check: String,
}

impl Finding {
    /// A finding at `level`.
    #[must_use]
    pub fn new(
        code: impl Into<String>,
        level: Level,
        subject: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            level,
            subject: subject.into(),
            fix: fix.into(),
            next: None,
            check: CHECK.to_owned(),
        }
    }

    /// A [`Level::Blocker`].
    #[must_use]
    pub fn blocker(
        code: impl Into<String>,
        subject: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self::new(code, Level::Blocker, subject, fix)
    }

    /// A [`Level::Warning`].
    #[must_use]
    pub fn warning(
        code: impl Into<String>,
        subject: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self::new(code, Level::Warning, subject, fix)
    }

    /// A [`Level::Info`].
    #[must_use]
    pub fn info(
        code: impl Into<String>,
        subject: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self::new(code, Level::Info, subject, fix)
    }

    /// The same finding with the action code the caller offers for it.
    #[must_use]
    pub fn with_next(mut self, next: Next) -> Self {
        self.next = Some(next);
        self
    }

    /// Whether it stops a deploy.
    #[must_use]
    pub fn is_blocker(&self) -> bool {
        self.level == Level::Blocker
    }
}

#[cfg(test)]
mod tests {
    use super::{CHECK, Finding, Level, Next};

    /// A detection's findings keep the wire they had as pre-flight findings: the same keys, codes
    /// in lower case with underscores, `next` left out when there is none, and the check `detect`.
    #[test]
    fn findings_read_on_the_wire_as_before() {
        let f = Finding::blocker("detect.several_roots", "repository", "pick one")
            .with_next(Next::PickRoot);
        assert_eq!(
            serde_json::to_value(&f).unwrap(),
            serde_json::json!({ "check": "detect", "code": "detect.several_roots",
                                "fix": "pick one", "level": "blocker", "next": "pick_root",
                                "subject": "repository" })
        );
        let back: Finding = serde_json::from_value(serde_json::to_value(&f).unwrap()).unwrap();
        assert_eq!(back, f);
        let plain = Finding::info("detect.tree_truncated", "repository", "smaller");
        let wire = serde_json::to_value(&plain).unwrap();
        assert!(wire.get("next").is_none(), "{wire}");
        assert_eq!(wire["level"], "info");
        assert_eq!(plain.check, CHECK);
        assert_eq!(
            serde_json::to_value(Finding::warning("c", "s", "f").level).unwrap(),
            "warning"
        );
        assert!(f.is_blocker() && !plain.is_blocker());
        assert_eq!(Level::Blocker, f.level);
        for next in Next::ALL {
            assert_eq!(serde_json::to_value(next).unwrap(), next.as_str());
        }
    }

    /// `Next::ALL` and `Level::ALL` are declared with their enums, from one list (`listed!`): a
    /// variant added to either is in its list, so every loop over the list meets it. Each list
    /// holds each variant once, and reads on the wire as the variant does.
    #[test]
    fn the_lists_hold_every_variant() {
        let codes: Vec<&str> = Next::ALL.into_iter().map(Next::as_str).collect();
        assert_eq!(
            codes,
            [
                "set_variable",
                "pick_port",
                "pick_root",
                "set_build",
                "ready"
            ]
        );
        let levels: Vec<serde_json::Value> = Level::ALL
            .into_iter()
            .map(|l| serde_json::to_value(l).unwrap())
            .collect();
        assert_eq!(levels, ["blocker", "warning", "info"]);
    }
}
