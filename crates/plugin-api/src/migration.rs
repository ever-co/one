//! Per-plugin migrations, as data.
//!
//! **A deliberate refinement of the design document.** Doc 21 has a plugin return a
//! `sqlx::migrate::Migrator`, which would put `sqlx` into the one crate every plugin implements —
//! and the contract is supposed to be nearly dependency-free so that a plugin's logic can be unit
//! tested with no I/O and no database in the build graph.
//!
//! So the contract carries migrations as **pure data**: a schema name and an ordered list of
//! statements. `ever-one-db` turns that into whatever it actually runs, which keeps the choice of
//! migration runner an implementation detail of the tier that owns the database.
//!
//! The rule the design document is right about, and which this preserves: **each plugin owns its
//! own migration set and its own schema.** One shared, ordered set at the repository root cannot
//! work when a plugin can be compiled out — its applied rows become "missing from the resolved
//! set" and the boot fails, which would make the delete-a-plugin test unpassable.

/// One migration statement, versioned within its plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Migration {
    /// Monotonic version, conventionally a UTC timestamp `YYYYMMDDHHMMSS`.
    pub version: i64,
    /// Human-readable name, used in logs and in the tracking table.
    pub name: &'static str,
    /// The SQL. Authored with `include_str!` so the file stays reviewable as SQL.
    pub sql: &'static str,
}

/// A plugin's complete migration set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MigrationSet {
    /// The schema these migrations create and own, always `p_{id}`.
    pub schema: &'static str,
    /// Migrations in ascending version order.
    pub migrations: &'static [Migration],
}

impl MigrationSet {
    /// Whether versions are strictly ascending and unique.
    ///
    /// Checked by the host at boot rather than trusted: two migrations sharing a version apply in
    /// an order that depends on source layout, which is exactly the kind of bug that appears once
    /// in production and never in development.
    #[must_use]
    pub fn is_well_ordered(&self) -> bool {
        self.migrations
            .windows(2)
            .all(|pair| pair[0].version < pair[1].version)
    }
}

#[cfg(test)]
mod tests {
    use super::{Migration, MigrationSet};

    const A: Migration = Migration {
        version: 20_260_829_120_000,
        name: "create",
        sql: "",
    };
    const B: Migration = Migration {
        version: 20_260_829_130_000,
        name: "index",
        sql: "",
    };

    #[test]
    fn ascending_versions_are_well_ordered() {
        assert!(
            MigrationSet {
                schema: "p_hello",
                migrations: &[A, B]
            }
            .is_well_ordered()
        );
        assert!(
            MigrationSet {
                schema: "p_hello",
                migrations: &[]
            }
            .is_well_ordered()
        );
    }

    #[test]
    fn duplicate_or_descending_versions_are_rejected() {
        assert!(
            !MigrationSet {
                schema: "p_hello",
                migrations: &[B, A]
            }
            .is_well_ordered()
        );
        assert!(
            !MigrationSet {
                schema: "p_hello",
                migrations: &[A, A]
            }
            .is_well_ordered()
        );
    }
}
