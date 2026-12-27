//! `ever-one-staff-api` — "is this request elevated staff with this scope?" for any plugin
//! (spec 005/006). The `admin` plugin fills the slot; without it, nobody is staff, so staff-only
//! surfaces (flag management, lead review, analytics summaries) stay closed.

use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use ever_one_core::{OneError, Principal};

/// Where a principal stands for a staff scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaffStanding {
    /// Not staff with that scope (staff surfaces answer as if they did not exist).
    None,
    /// Staff with the scope, on a session that has not stepped up (TOTP).
    NeedsStepUp,
    /// Staff with the scope on an elevated session.
    Elevated,
}

/// Answers staff checks.
#[async_trait]
pub trait StaffDirectory: Send + Sync {
    /// Where `principal` stands for `scope`.
    ///
    /// # Errors
    /// Storage failures.
    async fn standing(&self, principal: &Principal, scope: &str)
    -> Result<StaffStanding, OneError>;
}

/// The slot `admin` fills.
#[derive(Clone, Default)]
pub struct Staff {
    inner: ever_one_core::BoundSlot<dyn StaffDirectory>,
}

ever_one_core::single_provider_slot!(Staff, inner, dyn StaffDirectory);

impl std::fmt::Debug for Staff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Staff").finish_non_exhaustive()
    }
}

impl Staff {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the directory.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(
        &self,
        directory: Arc<dyn StaffDirectory>,
    ) -> Result<(), ever_one_core::OneError> {
        self.inner.install(directory)
    }

    /// `Ok` for elevated staff with `scope`; [`OneError::NotFound`] otherwise (staff surfaces do
    /// not reveal that they exist), [`OneError::Forbidden`] for staff who must step up first.
    ///
    /// # Errors
    /// The refusal, or storage failures.
    pub async fn require(&self, principal: &Principal, scope: &str) -> Result<(), OneError> {
        let directory = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let standing = match directory {
            Some(d) => d.standing(principal, scope).await?,
            None => StaffStanding::None,
        };
        match standing {
            StaffStanding::Elevated => Ok(()),
            StaffStanding::NeedsStepUp => Err(OneError::forbidden(format!(
                "step-up required: the `{scope}` staff scope needs an elevated session \
                 (POST /v1/admin/elevate)"
            ))),
            StaffStanding::None => Err(OneError::not_found("not found")),
        }
    }
}
