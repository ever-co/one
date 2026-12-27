//! What an `IdP` assertion may do (spec 011 §1.8 step 7, rows R1–R9): pure logic, so the table is
//! tested on its own. The invariants it keeps: an assertion never joins an existing account by
//! itself (I2), JIT creates only new accounts for unowned addresses in a verified domain (I3), and
//! a binding is `(config, sub)`, never looked up by email (I1).

use ever_one_core::AccountId;

/// The binding for `(config, sub)`, if there is one (a binding to a deleted account is removed
/// before deciding: R9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Binding {
    /// No account is bound to this identity.
    None,
    /// Bound to `account`; `removed` when the member was removed or left (R8).
    Bound {
        /// The bound account.
        account: AccountId,
        /// No JIT and no sign-in until re-invited.
        removed: bool,
    },
}

/// Which flow the callback finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flow {
    /// A sign-in (signed out, or into a scoped session).
    SignIn,
    /// A link (step-up) started from `account`'s own account-wide session.
    Link {
        /// The account whose session started it.
        account: AccountId,
    },
}

/// Everything the decision reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each is one independent fact the table reads"
)]
pub(crate) struct Inputs {
    pub(crate) binding: Binding,
    pub(crate) flow: Flow,
    /// The account the decision is about is a member of the config's team: the bound account
    /// (R1) or the linking account (R3).
    pub(crate) member: bool,
    /// The linking account already has a binding for this config (R3).
    pub(crate) link_account_bound: bool,
    /// `email_verified`, or `email_trust = 'domain'` inside a verified domain (D4).
    pub(crate) email_trusted: bool,
    /// The address is in a domain this team has verified.
    pub(crate) verified_domain: bool,
    /// An existing account owns the address.
    pub(crate) address_owned: bool,
    /// The config has a JIT role.
    pub(crate) jit: bool,
    /// A pending invitation to this team names the address.
    pub(crate) invited: bool,
}

/// What to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// R1: a scoped session for the bound account.
    SignIn(AccountId),
    /// R2 (same account): add a proof to the linking session.
    Prove,
    /// R3: bind this identity to the linking account and add a proof.
    Link,
    /// R5: create the account (and its personal workspace), bind it, add the membership (JIT or
    /// the invitation), and give it a scoped session.
    Create {
        /// By invitation (accepted in the same transaction) rather than JIT.
        invitation: bool,
    },
    /// Refused, with the reason code for the security log and the message for the person.
    Refuse(Refusal),
}

/// Why an assertion was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// R1: the bound account is not (or no longer) a member of the team.
    NotMember,
    /// R2: the identity is bound to another account than the one linking.
    OtherAccount,
    /// R3: the linking account already has another identity at this `IdP`.
    AlreadyLinked,
    /// R4: an account owns the address; the person must sign in their usual way, then connect.
    AddressOwned,
    /// R6: a new account would need JIT or an invitation.
    AskAdmin,
    /// R7: the address is missing, untrusted, or outside the team's verified domains.
    Untrusted,
    /// R8: the member was removed; re-invite first.
    Removed,
}

impl Refusal {
    /// The reason code (security log only).
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::NotMember => "not_member",
            Self::OtherAccount => "bound_to_other_account",
            Self::AlreadyLinked => "already_linked",
            Self::AddressOwned => "address_owned",
            Self::AskAdmin => "no_jit_no_invitation",
            Self::Untrusted => "untrusted_email",
            Self::Removed => "removed_member",
        }
    }

    /// The code the sign-in page turns into words (no address, no team-controlled text).
    pub(crate) const fn public(self) -> &'static str {
        match self {
            Self::NotMember => "not-member",
            Self::OtherAccount => "other-account",
            Self::AlreadyLinked => "already-linked",
            Self::AddressOwned => "address-owned",
            Self::AskAdmin => "ask-admin",
            Self::Untrusted => "untrusted",
            Self::Removed => "removed",
        }
    }
}

/// The table of §1.8 step 7.
pub(crate) fn decide(i: &Inputs) -> Outcome {
    match (i.binding, i.flow) {
        // R8: a removed member signs in nowhere until re-invited.
        (Binding::Bound { removed: true, .. }, Flow::SignIn) => Outcome::Refuse(Refusal::Removed),
        // R1.
        (Binding::Bound { account, .. }, Flow::SignIn) => {
            if i.member {
                Outcome::SignIn(account)
            } else {
                Outcome::Refuse(Refusal::NotMember)
            }
        }
        // R2.
        (Binding::Bound { account, .. }, Flow::Link { account: linking }) => {
            if account == linking {
                Outcome::Prove
            } else {
                Outcome::Refuse(Refusal::OtherAccount)
            }
        }
        // R3: the email is not used.
        (Binding::None, Flow::Link { .. }) => {
            if i.link_account_bound {
                Outcome::Refuse(Refusal::AlreadyLinked)
            } else if i.member {
                Outcome::Link
            } else {
                Outcome::Refuse(Refusal::NotMember)
            }
        }
        // R4–R7.
        (Binding::None, Flow::SignIn) => {
            if !i.email_trusted || !i.verified_domain {
                Outcome::Refuse(Refusal::Untrusted)
            } else if i.address_owned {
                Outcome::Refuse(Refusal::AddressOwned)
            } else if i.invited {
                Outcome::Create { invitation: true }
            } else if i.jit {
                Outcome::Create { invitation: false }
            } else {
                Outcome::Refuse(Refusal::AskAdmin)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_core::AccountId;

    use super::{Binding, Flow, Inputs, Outcome, Refusal, decide};

    fn base() -> Inputs {
        Inputs {
            binding: Binding::None,
            flow: Flow::SignIn,
            member: false,
            link_account_bound: false,
            email_trusted: true,
            verified_domain: true,
            address_owned: false,
            jit: false,
            invited: false,
        }
    }

    #[test]
    fn resolution_follows_the_table() {
        let a = AccountId::new();
        let b = AccountId::new();
        let bound = |removed| Binding::Bound {
            account: a,
            removed,
        };
        // R1
        let i = Inputs {
            binding: bound(false),
            member: true,
            ..base()
        };
        assert_eq!(decide(&i), Outcome::SignIn(a));
        let i = Inputs {
            binding: bound(false),
            member: false,
            ..base()
        };
        assert_eq!(decide(&i), Outcome::Refuse(Refusal::NotMember));
        // R2
        let i = Inputs {
            binding: bound(false),
            flow: Flow::Link { account: a },
            ..base()
        };
        assert_eq!(decide(&i), Outcome::Prove);
        let i = Inputs {
            binding: bound(false),
            flow: Flow::Link { account: b },
            ..base()
        };
        assert_eq!(decide(&i), Outcome::Refuse(Refusal::OtherAccount));
        // R3: the address does not matter, membership does.
        let link = Inputs {
            flow: Flow::Link { account: b },
            member: true,
            email_trusted: false,
            verified_domain: false,
            address_owned: true,
            ..base()
        };
        assert_eq!(decide(&link), Outcome::Link);
        assert_eq!(
            decide(&Inputs {
                link_account_bound: true,
                ..link
            }),
            Outcome::Refuse(Refusal::AlreadyLinked)
        );
        assert_eq!(
            decide(&Inputs {
                member: false,
                ..link
            }),
            Outcome::Refuse(Refusal::NotMember)
        );
        // R4: an owned address never joins its account (I2), whatever JIT or invitations say.
        let owned = Inputs {
            address_owned: true,
            jit: true,
            invited: true,
            ..base()
        };
        assert_eq!(decide(&owned), Outcome::Refuse(Refusal::AddressOwned));
        // R5
        assert_eq!(
            decide(&Inputs {
                jit: true,
                ..base()
            }),
            Outcome::Create { invitation: false }
        );
        assert_eq!(
            decide(&Inputs {
                invited: true,
                jit: true,
                ..base()
            }),
            Outcome::Create { invitation: true }
        );
        // R6
        assert_eq!(decide(&base()), Outcome::Refuse(Refusal::AskAdmin));
        // R7: untrusted, or outside the verified domains, creates nothing (I3).
        for i in [
            Inputs {
                email_trusted: false,
                jit: true,
                ..base()
            },
            Inputs {
                verified_domain: false,
                jit: true,
                invited: true,
                ..base()
            },
        ] {
            assert_eq!(decide(&i), Outcome::Refuse(Refusal::Untrusted));
        }
        // R8
        let i = Inputs {
            binding: bound(true),
            member: true,
            ..base()
        };
        assert_eq!(decide(&i), Outcome::Refuse(Refusal::Removed));
    }
}
