//! `ever-one-build-detect` — what a repository is and how to build it, from a bounded read of its
//! files (spec 083 / H62; spec 032 / H11 decision 8; spec 063 / H42 decisions 18–19).
//!
//! - [`tree`]: the [`FileTree`] a detector reads through, [`MemoryTree`] and [`DirTree`] (a
//!   local folder, read lazily);
//! - [`budget`]: [`BudgetTree`], which bounds any tree to 40 files, 2 MiB, 256 KiB a file and
//!   10 s ([`Budget`]), and reports what was read ([`ReadStats`]);
//! - [`remote`]: [`RemoteTree`], a repository read through the `RepoReader` slot;
//! - [`plan`]: the [`BuildPlan`] (H11 decision 8; `dockerfile` stays `None` until H11's
//!   generator);
//! - [`presets`]: the preset document (H42 decision 18, JSON Schema in `presets/`), its evaluator
//!   (decision 19: `every`, `some`, `match_package`, `match_content`, `supersedes`, `weak`),
//!   [`detect`] and the eleven built-in presets;
//! - [`lang`]: the language modules `node`, `python`, `go`, `static` and `Procfile`;
//! - [`sample_env`]: the sample variables file read for names only (A-H62-6);
//! - [`analyze`]: the whole detection of a repository's root (plan §4);
//! - [`finding`]: what a detection reports ([`Finding`], [`Level`], [`Next`]), in the detector's
//!   own types;
//! - [`generate`]: the Dockerfile of a build plan (H11 decision 8), pinned by a golden corpus;
//! - [`stack`]: the services of a Compose file the `stack` strategy builds or pulls (H11
//!   decision 12).
//!
//! H11 adds the other languages, the Dockerfile generator and its golden corpus; H42's
//! `frameworks` plugin adds the other presets.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod analyze;
pub mod budget;
pub mod finding;
pub mod generate;
pub mod lang;
pub mod manifest;
pub mod plan;
pub mod presets;
pub mod remote;
pub mod sample_env;
pub mod stack;
pub mod tree;
pub mod worker_hints;

pub use analyze::{
    Analysis, Builder, Kind, Options, Root, StackFiles, Variable, VariableSource, Want, analyze,
    keeps_from_ready,
};
pub use budget::{Budget, BudgetTree, ReadStats};
pub use finding::{CHECK, Finding, Level, Next};
pub use generate::GenerateError;
pub use plan::BuildPlan;
pub use presets::{Detection, Evidence, Part, Preset, builtin, detect, evaluate};
pub use remote::RemoteTree;
pub use sample_env::{SampleEnv, SampleVar};
pub use tree::{DirTree, Entry, EntryKind, FileTree, Listing, MemoryTree, Spent, TreeError};
