//! The read budget (spec 083 / H62 decision 2): a detection reads at most 40 files and 2 MiB in
//! all, at most 256 KiB of any one file, within 10 s. [`BudgetTree`] wraps any [`FileTree`] and
//! refuses the read that would go past it; what was read is in its [`ReadStats`].

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::tree::{FileTree, Listing, Spent, TreeError};

/// The most a read may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// Files read (a refused or absent file counts once it reached the source).
    pub files: usize,
    /// Bytes read in all.
    pub bytes: u64,
    /// Bytes of any one file; a larger one is skipped, never read in part.
    pub per_file: u64,
    /// The time from the first call.
    pub time: Duration,
}

impl Default for Budget {
    /// 40 files, 2 MiB, 256 KiB a file, 10 s (spec 083 decision 2).
    fn default() -> Self {
        Self {
            files: 40,
            bytes: 2 * 1024 * 1024,
            per_file: 256 * 1024,
            time: Duration::from_secs(10),
        }
    }
}

impl Budget {
    /// What is left of this budget once `spent` was read: its files, its bytes and its time, the
    /// cap on one file unchanged. A second read of the same source within it keeps the two within
    /// this one budget (the deploy flow reads a stack's files so, after the detection; spec 083 /
    /// H62).
    #[must_use]
    pub fn left(&self, spent: &ReadStats) -> Self {
        Self {
            files: self.files.saturating_sub(spent.files),
            bytes: self.bytes.saturating_sub(spent.bytes),
            per_file: self.per_file,
            time: self.time.saturating_sub(Duration::from_millis(spent.ms)),
        }
    }
}

/// What a [`BudgetTree`] read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadStats {
    /// Files read.
    pub files: usize,
    /// Bytes read.
    pub bytes: u64,
    /// Milliseconds from the first call to the last.
    pub ms: u64,
    /// The tree's listing was cut short.
    pub truncated: bool,
    /// Files skipped because they are larger than a read allows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
    /// The part of the budget that ran out, if one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spent: Option<Spent>,
}

#[derive(Debug, Default)]
struct State {
    files: usize,
    bytes: u64,
    truncated: bool,
    skipped: Vec<String>,
    spent: Option<Spent>,
    sizes: HashMap<String, u64>,
    last: Option<Instant>,
}

/// What the budget says to one read before it is made.
enum Gate {
    /// Refused: this part of the budget is spent.
    Spent(Spent),
    /// Refused: the file is larger than a read allows.
    Skip,
    /// Made, with these bytes reserved (`limited`: by what is left in all, not by the file cap).
    Go { reserved: u64, limited: bool },
}

/// A tree that reads through `inner` within a [`Budget`].
pub struct BudgetTree<'a> {
    inner: &'a dyn FileTree,
    budget: Budget,
    started: Instant,
    state: Mutex<State>,
}

impl std::fmt::Debug for BudgetTree<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BudgetTree")
            .field("budget", &self.budget)
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl<'a> BudgetTree<'a> {
    /// A tree reading through `inner` within `budget`; the clock starts now.
    #[must_use]
    pub fn new(inner: &'a dyn FileTree, budget: Budget) -> Self {
        Self {
            inner,
            budget,
            started: Instant::now(),
            state: Mutex::new(State::default()),
        }
    }

    fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        f(&mut self.state.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// What was read so far.
    #[must_use]
    pub fn stats(&self) -> ReadStats {
        self.with(|s| ReadStats {
            files: s.files,
            bytes: s.bytes,
            ms: s
                .last
                .map(|at| {
                    u64::try_from(at.duration_since(self.started).as_millis()).unwrap_or(u64::MAX)
                })
                .unwrap_or_default(),
            truncated: s.truncated,
            skipped: s.skipped.clone(),
            spent: s.spent,
        })
    }

    /// The time left, or the refusal when there is none.
    fn time_left(&self) -> Result<Duration, TreeError> {
        let left = self.budget.time.saturating_sub(self.started.elapsed());
        if left.is_zero() {
            return Err(self.spend(Spent::Time));
        }
        Ok(left)
    }

    fn spend(&self, what: Spent) -> TreeError {
        self.with(|s| {
            s.spent.get_or_insert(what);
        });
        TreeError::Budget(what)
    }

    fn skip(&self, path: &str, limit: u64) -> TreeError {
        self.with(|s| {
            if !s.skipped.iter().any(|p| p == path) {
                s.skipped.push(path.to_owned());
            }
        });
        TreeError::TooLarge {
            path: path.to_owned(),
            limit,
        }
    }

    fn touch(&self) {
        self.with(|s| s.last = Some(Instant::now()));
    }
}

#[async_trait]
impl FileTree for BudgetTree<'_> {
    async fn list(&self, limit: usize) -> Result<Listing, TreeError> {
        let left = self.time_left()?;
        let listing = tokio::time::timeout(left, self.inner.list(limit))
            .await
            .map_err(|_| self.spend(Spent::Time))??;
        self.with(|s| {
            s.truncated |= listing.truncated;
            for entry in &listing.entries {
                if let Some(size) = entry.size {
                    s.sizes.insert(entry.path.clone(), size);
                }
            }
        });
        self.touch();
        Ok(listing)
    }

    async fn read(&self, path: &str, max_bytes: u64) -> Result<Option<Vec<u8>>, TreeError> {
        let left = self.time_left()?;
        let cap = max_bytes.min(self.budget.per_file);
        // Checked and reserved under one lock, before the call: reads running at the same time
        // never go past the budget together. A size the listing told reserves just that size.
        let gate = self.with(|s| {
            if s.files >= self.budget.files {
                return Gate::Spent(Spent::Files);
            }
            let remaining = self.budget.bytes.saturating_sub(s.bytes);
            let known = s.sizes.get(path).copied();
            if let Some(size) = known {
                if size > cap {
                    return Gate::Skip;
                }
                if size > remaining {
                    return Gate::Spent(Spent::Bytes);
                }
            }
            if remaining == 0 {
                return Gate::Spent(Spent::Bytes);
            }
            let reserved = known.unwrap_or(cap).min(cap).min(remaining);
            s.files += 1;
            s.bytes = s.bytes.saturating_add(reserved);
            Gate::Go {
                reserved,
                limited: remaining < cap,
            }
        });
        let (reserved, limited) = match gate {
            Gate::Spent(what) => return Err(self.spend(what)),
            Gate::Skip => return Err(self.skip(path, cap)),
            Gate::Go { reserved, limited } => (reserved, limited),
        };
        // What was reserved is given back, and what was read charged instead.
        let settle = |used: u64| {
            self.with(|s| s.bytes = s.bytes.saturating_sub(reserved).saturating_add(used));
        };
        let Ok(answer) = tokio::time::timeout(left, self.inner.read(path, reserved)).await else {
            settle(0);
            return Err(self.spend(Spent::Time));
        };
        self.touch();
        match answer {
            Ok(Some(content)) => {
                settle(u64::try_from(content.len()).unwrap_or(u64::MAX));
                Ok(Some(content))
            }
            Ok(None) => {
                settle(0);
                Ok(None)
            }
            // Too large for what was left in all, not for a file: the budget is spent.
            Err(TreeError::TooLarge { .. }) if limited => {
                settle(0);
                Err(self.spend(Spent::Bytes))
            }
            Err(TreeError::TooLarge { .. }) => {
                settle(0);
                Err(self.skip(path, cap))
            }
            // The tree's own refusal for a spent budget (a folder past its deadline, which it
            // checks itself: the timeout above cannot cut a blocking file call) is this budget's
            // too, so the detection says the reading was cut short.
            Err(TreeError::Budget(what)) => {
                settle(0);
                Err(self.spend(what))
            }
            Err(other) => {
                settle(0);
                Err(other)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use async_trait::async_trait;

    use super::{Budget, BudgetTree};
    use crate::tree::{FileTree, Listing, MemoryTree, Spent, TreeError};

    fn files(n: usize, size: usize) -> MemoryTree {
        MemoryTree::from_files((1..=n).map(|i| (format!("f{i:03}.txt"), vec![b'x'; size])))
    }

    /// What is left of a budget once a read spent part of it: its files, bytes and time, never
    /// below nothing; the cap on one file stays.
    #[test]
    fn what_is_left_of_a_budget() {
        let spent = super::ReadStats {
            files: 3,
            bytes: 1_000,
            ms: 2_500,
            ..super::ReadStats::default()
        };
        let left = Budget::default().left(&spent);
        assert_eq!(
            left,
            Budget {
                files: 37,
                bytes: 2 * 1024 * 1024 - 1_000,
                per_file: 256 * 1024,
                time: Duration::from_millis(7_500),
            }
        );
        let over = super::ReadStats {
            files: 41,
            bytes: 3 * 1024 * 1024,
            ms: 11_000,
            ..super::ReadStats::default()
        };
        let none = Budget::default().left(&over);
        assert_eq!((none.files, none.bytes, none.time), (0, 0, Duration::ZERO));
    }

    /// The budget stops at the 41st file (control: 39 files are read whole).
    #[tokio::test]
    async fn the_budget_stops_at_the_41st_file() {
        let tree = files(60, 10);
        let budget = BudgetTree::new(&tree, Budget::default());
        for i in 1..=40 {
            let read = budget.read(&format!("f{i:03}.txt"), 1_000).await.unwrap();
            assert_eq!(read.unwrap().len(), 10, "file {i}");
        }
        assert!(matches!(
            budget.read("f041.txt", 1_000).await,
            Err(TreeError::Budget(Spent::Files))
        ));
        let stats = budget.stats();
        assert_eq!((stats.files, stats.bytes), (40, 400));
        assert_eq!(stats.spent, Some(Spent::Files));

        // The control: 39 files are read whole, and nothing is spent.
        let tree = files(39, 10);
        let budget = BudgetTree::new(&tree, Budget::default());
        for i in 1..=39 {
            assert_eq!(
                budget
                    .read(&format!("f{i:03}.txt"), 1_000)
                    .await
                    .unwrap()
                    .unwrap(),
                vec![b'x'; 10]
            );
        }
        assert_eq!(budget.stats().spent, None);
        assert_eq!(budget.stats().files, 39);
    }

    /// The budget stops at 2 MiB in all (eight files of 256 KiB fit, the ninth does not), whether
    /// or not the listing told the sizes.
    #[tokio::test]
    async fn the_budget_stops_at_2_mib() {
        let tree = files(9, 256 * 1024);
        for listed in [false, true] {
            let budget = BudgetTree::new(&tree, Budget::default());
            if listed {
                budget.list(100).await.unwrap();
            }
            for i in 1..=8 {
                assert!(budget.read(&format!("f{i:03}.txt"), u64::MAX).await.is_ok());
            }
            assert_eq!(budget.stats().bytes, 2 * 1024 * 1024);
            assert!(
                matches!(
                    budget.read("f009.txt", u64::MAX).await,
                    Err(TreeError::Budget(Spent::Bytes))
                ),
                "listed: {listed}"
            );
            assert_eq!(budget.stats().spent, Some(Spent::Bytes));
        }
    }

    #[tokio::test]
    async fn a_file_over_256_kib_is_skipped_and_the_rest_goes_on() {
        let tree = MemoryTree::new()
            .with("big.json", vec![b'{'; 256 * 1024 + 1])
            .with("small.json", "{}");
        let budget = BudgetTree::new(&tree, Budget::default());
        assert!(matches!(
            budget.read("big.json", u64::MAX).await,
            Err(TreeError::TooLarge { .. })
        ));
        assert_eq!(
            budget.read("small.json", 100).await.unwrap().unwrap(),
            b"{}"
        );
        let stats = budget.stats();
        assert_eq!(stats.skipped, ["big.json"]);
        assert_eq!(stats.spent, None);
        // Listed first, the big one is skipped without a call.
        let budget = BudgetTree::new(&tree, Budget::default());
        budget.list(10).await.unwrap();
        assert!(budget.read("big.json", u64::MAX).await.is_err());
        assert_eq!(budget.stats().files, 0, "no call was made");
    }

    /// A tree that yields once before each answer, so reads made together interleave.
    struct Yielding(MemoryTree);

    #[async_trait]
    impl FileTree for Yielding {
        async fn list(&self, limit: usize) -> Result<Listing, TreeError> {
            self.0.list(limit).await
        }
        async fn read(&self, path: &str, max: u64) -> Result<Option<Vec<u8>>, TreeError> {
            tokio::task::yield_now().await;
            self.0.read(path, max).await
        }
    }

    /// Reads made at the same time cannot go past the budget together. Nine reads of 256 KiB at
    /// once: eight fit in 2 MiB and the ninth is refused (without the bound, every one would pass
    /// the check while the others were still reading, and 2.25 MiB would be read).
    #[tokio::test]
    async fn reads_made_together_stay_within_the_budget() {
        let tree = Yielding(files(9, 256 * 1024));
        let budget = BudgetTree::new(&tree, Budget::default());
        let names: Vec<String> = (1..=9).map(|i| format!("f{i:03}.txt")).collect();
        let reads =
            futures_util::future::join_all(names.iter().map(|n| budget.read(n, u64::MAX))).await;
        let read = reads.iter().filter(|r| matches!(r, Ok(Some(_)))).count();
        assert_eq!(read, 8);
        assert!(
            reads
                .iter()
                .any(|r| matches!(r, Err(TreeError::Budget(Spent::Bytes))))
        );
        assert_eq!(budget.stats().bytes, 2 * 1024 * 1024);
        // The control: eight at once all fit.
        let tree = Yielding(files(8, 256 * 1024));
        let budget = BudgetTree::new(&tree, Budget::default());
        let names: Vec<String> = (1..=8).map(|i| format!("f{i:03}.txt")).collect();
        let reads =
            futures_util::future::join_all(names.iter().map(|n| budget.read(n, u64::MAX))).await;
        assert!(reads.iter().all(|r| matches!(r, Ok(Some(_)))));
    }

    struct Slow;

    #[async_trait]
    impl FileTree for Slow {
        async fn list(&self, _limit: usize) -> Result<Listing, TreeError> {
            Ok(Listing::default())
        }
        async fn read(&self, _path: &str, _max: u64) -> Result<Option<Vec<u8>>, TreeError> {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(Some(b"late".to_vec()))
        }
    }

    #[tokio::test]
    async fn the_deadline_cuts_a_slow_read() {
        let budget = BudgetTree::new(
            &Slow,
            Budget {
                time: Duration::from_millis(100),
                ..Budget::default()
            },
        );
        assert!(matches!(
            budget.read("a", 10).await,
            Err(TreeError::Budget(Spent::Time))
        ));
        assert_eq!(budget.stats().spent, Some(Spent::Time));
        // Nothing more is read once the time is spent.
        assert!(matches!(
            budget.read("b", 10).await,
            Err(TreeError::Budget(Spent::Time))
        ));
    }

    /// A tree that lists its files and, when `refusing`, refuses each read as its own time spent,
    /// as a folder past its deadline does (`DirTree::until`).
    struct PastItsDeadline {
        tree: MemoryTree,
        refusing: bool,
    }

    #[async_trait]
    impl FileTree for PastItsDeadline {
        async fn list(&self, limit: usize) -> Result<Listing, TreeError> {
            self.tree.list(limit).await
        }
        async fn read(&self, path: &str, max: u64) -> Result<Option<Vec<u8>>, TreeError> {
            if self.refusing {
                return Err(TreeError::Budget(Spent::Time));
            }
            self.tree.read(path, max).await
        }
    }

    /// A read the tree refuses as its own time spent (a folder past its deadline, whose clock
    /// starts before the budget's and so passes first) is the budget's time spent too, though the
    /// budget still has time, and the detection says its reading was cut short
    /// (`detect.budget_spent (time)`), on which `ever-one build eject` writes nothing. Otherwise
    /// the refusal would pass through unrecorded and the detection would say nothing. The control:
    /// the same tree reading through spends nothing, and nothing is short.
    #[tokio::test]
    async fn a_trees_own_time_refusal_is_the_budgets_time_spent() {
        let node = |refusing| PastItsDeadline {
            tree: MemoryTree::new()
                .with(
                    "package.json",
                    r#"{ "scripts": { "start": "node index.js" } }"#,
                )
                .with(".nvmrc", "22"),
            refusing,
        };
        let presets = crate::builtin().unwrap();
        let refusing = node(true);
        let budget = BudgetTree::new(&refusing, Budget::default());
        assert!(matches!(
            budget.read("package.json", 1_000).await,
            Err(TreeError::Budget(Spent::Time))
        ));
        assert_eq!(budget.stats().spent, Some(Spent::Time));
        let cut = crate::analyze(&refusing, &presets, &crate::Options::default())
            .await
            .unwrap();
        assert_eq!(cut.read.spent, Some(Spent::Time), "{:?}", cut.read);
        assert_eq!(cut.read_short(), ["detect.budget_spent (time)"]);
        // The control: read through, nothing is spent and nothing is short.
        let reading = node(false);
        let budget = BudgetTree::new(&reading, Budget::default());
        assert!(budget.read("package.json", 1_000).await.unwrap().is_some());
        assert_eq!(budget.stats().spent, None);
        let whole = crate::analyze(&reading, &presets, &crate::Options::default())
            .await
            .unwrap();
        assert_eq!(whole.read.spent, None, "{:?}", whole.read);
        assert!(whole.read_short().is_empty(), "{:?}", whole.read_short());
    }
}
