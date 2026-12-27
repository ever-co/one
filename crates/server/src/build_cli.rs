//! `ever-one build detect|eject` (spec 032 / H11): what the detector makes of a folder on this
//! machine and the Dockerfile the `detect` strategy writes for it, printed or written into the
//! folder. Offline: it reads the folder (dependencies and build output skipped, within the
//! detector's read budget) and nothing else.

use std::io::Write;
use std::path::{Path, PathBuf};

use clap::Subcommand;
use ever_one_build_detect::generate;
use ever_one_build_detect::{
    Budget, DirTree, FileTree, Listing, Options, TreeError, analyze, builtin,
};
use serde_json::json;

/// `ever-one build …`.
#[derive(Debug, Subcommand)]
pub(crate) enum BuildAction {
    /// What the detector makes of a folder (language, framework, commands, port) and the
    /// Dockerfile it writes. Exit codes: 0 a Dockerfile, 1 none (the reason is printed), 2 an
    /// error.
    Detect {
        /// The folder (default: the current one).
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// The directory to deploy, relative to the folder (a monorepo's app).
        #[arg(long)]
        root: Option<String>,
        /// Print the analysis and the Dockerfile as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Write the Dockerfile the detector makes of a folder, and a `.dockerignore`, into it (into
    /// `--root` for a monorepo's app). The detection's warnings and findings are printed. Exit
    /// codes: 0 written, 1 nothing written (the reason is printed: the files are there already,
    /// no Dockerfile can be made, the detection is not ready because a file could not be read,
    /// or it did not read all it asked for), 2 an error.
    Eject {
        /// The folder (default: the current one).
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// The directory to deploy, relative to the folder (a monorepo's app).
        #[arg(long)]
        root: Option<String>,
        /// Replace a Dockerfile or `.dockerignore` that is there already.
        #[arg(long)]
        force: bool,
    },
}

/// Runs `action`; the exit code.
pub(crate) async fn build(action: BuildAction) -> i32 {
    match action {
        BuildAction::Detect { dir, root, json } => detect(dir, root, json).await,
        BuildAction::Eject { dir, root, force } => eject(dir, root, force).await,
    }
}

/// The files `build eject` writes, in its target folder.
const WRITTEN: [&str; 2] = ["Dockerfile", ".dockerignore"];

/// The folder's analysis (without the `hidden` files) within `budget`, and its Dockerfile (or why
/// none), or the exit code and why not. The folder's walk and reads stop at the budget's time
/// themselves (as `deploy --dir` does): they are plain file calls, which the budget's own timeout
/// cannot stop.
async fn analysis_of(
    dir: &Path,
    root: Option<String>,
    hidden: &[String],
    budget: Budget,
) -> Result<
    (
        ever_one_build_detect::Analysis,
        Result<String, ever_one_build_detect::GenerateError>,
    ),
    (i32, String),
> {
    let deadline = std::time::Instant::now() + budget.time;
    analysis_until(dir, root, hidden, budget, deadline).await
}

/// [`analysis_of`] with the walk's own deadline: the folder is walked and read until `deadline`
/// only. The tests' seam for a walk cut short while the read budget has time left: with no time at
/// all the detection itself refuses, before any walk.
async fn analysis_until(
    dir: &Path,
    root: Option<String>,
    hidden: &[String],
    budget: Budget,
    deadline: std::time::Instant,
) -> Result<
    (
        ever_one_build_detect::Analysis,
        Result<String, ever_one_build_detect::GenerateError>,
    ),
    (i32, String),
> {
    let presets = builtin().map_err(|e| (2, format!("the detector's presets: {e}")))?;
    let tree = Hiding {
        tree: DirTree::new(dir).until(deadline),
        hidden,
    };
    let analysis = analyze(
        &tree,
        &presets,
        &Options {
            root,
            budget,
            ..Options::default()
        },
    )
    .await
    .map_err(|e| (2, format!("{}: {e}", dir.display())))?;
    let generated = generate::for_analysis(&analysis, &presets);
    Ok((analysis, generated))
}

/// A folder without some of its files: `eject --force` detects as if the files it writes were not
/// there yet (a Dockerfile would make the detector build from it instead).
struct Hiding<'a> {
    tree: DirTree,
    hidden: &'a [String],
}

#[async_trait::async_trait]
impl FileTree for Hiding<'_> {
    async fn list(&self, limit: usize) -> Result<Listing, TreeError> {
        let mut listing = self.tree.list(limit).await?;
        listing.entries.retain(|e| !self.hidden.contains(&e.path));
        Ok(listing)
    }

    async fn read(&self, path: &str, max_bytes: u64) -> Result<Option<Vec<u8>>, TreeError> {
        if self.hidden.iter().any(|h| h == path) {
            return Ok(None);
        }
        self.tree.read(path, max_bytes).await
    }
}

async fn eject(dir: PathBuf, root: Option<String>, force: bool) -> i32 {
    eject_to(
        &dir,
        root,
        force,
        Budget::default(),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    )
    .await
}

/// The plan's warnings and the detection's findings, one a line, as `build detect` prints them.
fn notes(analysis: &ever_one_build_detect::Analysis, out: &mut dyn Write) {
    for warning in &analysis.plan.warnings {
        let _ = writeln!(out, "warning         {warning}");
    }
    for finding in &analysis.findings {
        let _ = writeln!(
            out,
            "finding         {}",
            serde_json::to_string(finding).unwrap_or_default()
        );
    }
}

/// `build eject` within `budget`, into `out` and `err`; the exit code. The detection's warnings and
/// findings are printed first (an unreadable file among them). Nothing is written, and it exits 1
/// as every "nothing written" does (the command ran; its answer is no), when the detection is not
/// sure of what it read: not ready by the detector's own rule (a blocker, or a manifest or file it
/// could not read: [`ever_one_build_detect::keeps_from_ready`]), or it did not read all it asked
/// for (the budget spent, or a file skipped as too large:
/// [`ever_one_build_detect::Analysis::read_short`]), or it looked at only part of the folder
/// (`detect.tree_truncated`: more entries than it looks at, or the walk or the marker search cut at
/// its cap or its deadline). A Dockerfile made from such a reading may build something other than
/// the folder. The other things a detection asks before a deploy (`set_variable`, `pick_port`) are
/// not about the Dockerfile: it is written, and they are said.
async fn eject_to(
    dir: &Path,
    root: Option<String>,
    force: bool,
    budget: Budget,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let target = match &root {
        Some(r) => dir.join(r.trim_matches('/')),
        None => dir.to_path_buf(),
    };
    if !force && let Some(name) = WRITTEN.iter().find(|name| target.join(name).exists()) {
        let _ = writeln!(
            out,
            "{} is there already: nothing written (--force replaces it)",
            target.join(name).display()
        );
        return 1;
    }
    let prefix = root
        .as_deref()
        .map(|r| r.trim_matches('/'))
        .filter(|r| !r.is_empty() && *r != ".")
        .map(|r| format!("{r}/"))
        .unwrap_or_default();
    let hidden: Vec<String> = WRITTEN
        .iter()
        .map(|name| format!("{prefix}{name}"))
        .collect();
    let (analysis, generated) = match analysis_of(dir, root, &hidden, budget).await {
        Ok(a) => a,
        Err((code, why)) => {
            let _ = writeln!(err, "{why}");
            return code;
        }
    };
    notes(&analysis, out);
    let not_ready = analysis.not_ready();
    if !not_ready.is_empty() {
        let _ = writeln!(
            out,
            "nothing written: the detection is not ready: {}; free or fix what it says and run it again (`ever-one build detect` prints the Dockerfile it would write)",
            not_ready.join(", ")
        );
        return 1;
    }
    // A listing cut short is a short reading here too: a manifest past the cut, unseen, may decide
    // otherwise than what the detection planned. A deploy flow shows the finding in its plan to the
    // person who confirms it; eject writes without a review.
    let short: Vec<String> = analysis
        .read_short()
        .into_iter()
        .chain(
            analysis
                .findings
                .iter()
                .filter(|f| f.code == "detect.tree_truncated")
                .map(|f| format!("{} ({})", f.code, f.subject)),
        )
        .collect();
    if !short.is_empty() {
        let _ = writeln!(
            out,
            "nothing written: the detection did not read all it asked for: {}; make the folder smaller or the file shorter and run it again (`ever-one build detect` prints the Dockerfile it would write)",
            short.join(", ")
        );
        return 1;
    }
    let dockerfile = match generated {
        Ok(text) => text,
        Err(e) => {
            let _ = writeln!(out, "no Dockerfile: {e}");
            return 1;
        }
    };
    let files = [
        (WRITTEN[0], dockerfile),
        (WRITTEN[1], generate::dockerignore(&analysis.plan)),
    ];
    for (name, text) in &files {
        let path = target.join(name);
        if let Err(e) = std::fs::write(&path, text) {
            let _ = writeln!(err, "{}: {e}", path.display());
            return 2;
        }
        let _ = writeln!(out, "wrote {}", path.display());
    }
    let asks: Vec<&str> = analysis
        .next_actions
        .iter()
        .map(|n| n.as_str())
        .filter(|n| *n != "ready")
        .collect();
    if !asks.is_empty() {
        let _ = writeln!(out, "a deploy of it asks first: {}", asks.join(", "));
    }
    0
}

#[allow(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "a command line answer is printed"
)]
async fn detect(dir: PathBuf, root: Option<String>, json: bool) -> i32 {
    let (analysis, generated) = match analysis_of(&dir, root, &[], Budget::default()).await {
        Ok(a) => a,
        Err((code, why)) => {
            eprintln!("{why}");
            return code;
        }
    };
    if json {
        let (dockerfile, why) = match &generated {
            Ok(text) => (Some(text.clone()), None),
            Err(e) => (None, Some(e.to_string())),
        };
        let out =
            json!({ "analysis": analysis, "dockerfile": dockerfile, "dockerfile_error": why });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    } else {
        let plan = &analysis.plan;
        let line = |label: &str, value: Option<&str>| {
            if let Some(v) = value {
                println!("{label:<16}{v}");
            }
        };
        line("language", plan.language.as_deref());
        line("framework", plan.framework.as_deref());
        line("package manager", plan.package_manager.as_deref());
        line("install", plan.install.as_deref());
        line("build", plan.build.as_deref());
        line("start", plan.start.as_deref());
        if let Some(port) = analysis.port.or(plan.port) {
            println!("{:<16}{port}", "port");
        }
        notes(&analysis, &mut std::io::stdout());
        match &generated {
            Ok(text) => println!("\n{text}"),
            Err(e) => println!("\nno Dockerfile: {e}"),
        }
    }
    i32::from(generated.is_err())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use ever_one_build_detect::Budget;

    use super::{analysis_of, analysis_until, eject_to};

    /// A new empty folder of its own.
    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ever-one-eject-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A Node app the detector reads whole: a start script and its file.
    fn node_app(dir: &Path) {
        std::fs::write(
            dir.join("package.json"),
            r#"{ "name": "shop", "scripts": { "start": "node index.js" } }"#,
        )
        .unwrap();
        std::fs::write(dir.join("index.js"), "console.log('up');").unwrap();
    }

    /// `build eject` of `dir`: the exit code, what it printed and what it said as an error.
    async fn ejected(dir: &Path) -> (i32, String, String) {
        ejected_within(dir, Budget::default()).await
    }

    /// `build eject` of `dir` within `budget`.
    async fn ejected_within(dir: &Path, budget: Budget) -> (i32, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = eject_to(dir, None, false, budget, &mut out, &mut err).await;
        (
            code,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    }

    fn written(dir: &Path) -> [bool; 2] {
        [
            dir.join("Dockerfile").exists(),
            dir.join(".dockerignore").exists(),
        ]
    }

    /// A manifest the detection could not read (larger than a read allows) makes it not ready:
    /// `build eject` prints the finding, writes nothing and exits 1 (nothing written, the reason
    /// printed), never 0 in silence. The control: the same folder with a manifest it reads is
    /// written, exit 0, and says nothing more.
    #[tokio::test]
    async fn eject_writes_nothing_when_a_manifest_could_not_be_read() {
        let dir = scratch("g-manifest");
        node_app(&dir);
        let large = format!(
            r#"{{ "name": "shop", "scripts": {{ "start": "node index.js" }}, "description": "{}" }}"#,
            "x".repeat(300 * 1024)
        );
        std::fs::write(dir.join("package.json"), large).unwrap();
        let (code, out, err) = ejected(&dir).await;
        assert_eq!(code, 1, "{out}\n{err}");
        assert!(
            out.contains("finding         {") && out.contains("\"detect.manifest_unreadable\""),
            "the finding is printed: {out}"
        );
        assert!(
            out.contains("nothing written: the detection is not ready: detect.manifest_unreadable (package.json)"),
            "{out}"
        );
        assert_eq!(written(&dir), [false, false], "nothing written");
        // The control.
        node_app(&dir);
        let (code, out, err) = ejected(&dir).await;
        assert_eq!(code, 0, "{out}\n{err}");
        assert_eq!(written(&dir), [true, true], "{out}");
        assert!(
            !out.contains("finding") && !out.contains("asks first"),
            "{out}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A file the folder lists and the detection reads (`.nvmrc`), held by another program without
    /// sharing, is said (`detect.file_unreadable`), and nothing is written (exit 1). The control:
    /// once it is free, the Dockerfile is written.
    #[cfg(windows)]
    #[tokio::test]
    async fn eject_writes_nothing_when_a_file_it_reads_is_held() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let dir = scratch("g-held");
        node_app(&dir);
        std::fs::write(dir.join(".nvmrc"), "22").unwrap();
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(dir.join(".nvmrc"))
            .unwrap();
        let (code, out, err) = ejected(&dir).await;
        drop(held);
        assert_eq!(code, 1, "{out}\n{err}");
        assert!(out.contains("\"detect.file_unreadable\""), "{out}");
        assert!(
            out.contains(
                "nothing written: the detection is not ready: detect.file_unreadable (.nvmrc)"
            ),
            "{out}"
        );
        assert_eq!(written(&dir), [false, false]);
        let (code, out, err) = ejected(&dir).await;
        assert_eq!(code, 0, "the control: {out}\n{err}");
        assert_eq!(written(&dir), [true, true]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// What a deploy asks first (a required variable without a value, here) does not change the
    /// Dockerfile: it is written (exit 0), and the command says what a deploy asks, with the
    /// finding, never in silence.
    #[tokio::test]
    async fn eject_says_what_a_deploy_of_it_asks_first() {
        let dir = scratch("g-asks");
        node_app(&dir);
        std::fs::write(dir.join(".env.example"), "API_TOKEN=\n").unwrap();
        let (code, out, err) = ejected(&dir).await;
        assert_eq!(code, 0, "{out}\n{err}");
        assert_eq!(written(&dir), [true, true]);
        assert!(
            out.contains("a deploy of it asks first: set_variable"),
            "{out}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A detection that ran out of its read budget did not read all it asked for, so `build eject`
    /// writes nothing (exit 1) and says what ran out. The budget here allows one file fewer than
    /// the folder's detection reads. The control: the whole budget, written.
    #[tokio::test]
    async fn eject_writes_nothing_when_the_read_budget_ran_out() {
        let dir = scratch("n3-spent");
        node_app(&dir);
        std::fs::write(dir.join(".env.example"), "PORT=3000\n").unwrap();
        let (whole, _) = analysis_of(&dir, None, &[], Budget::default())
            .await
            .unwrap();
        let budget = Budget {
            files: whole.read.files - 1,
            ..Budget::default()
        };
        let (code, out, err) = ejected_within(&dir, budget).await;
        assert_eq!(code, 1, "{out}\n{err}");
        assert!(
            out.contains("nothing written: the detection did not read all it asked for: detect.budget_spent (files)"),
            "{out}"
        );
        assert_eq!(written(&dir), [false, false]);
        let (code, out, err) = ejected(&dir).await;
        assert_eq!(code, 0, "the control: {out}\n{err}");
        assert_eq!(written(&dir), [true, true]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A file the detection asked for (`.nvmrc`, the Node version) skipped as larger than a read
    /// allows makes `build eject` write nothing (exit 1), naming the file: the Dockerfile would pin
    /// a Node version the folder does not ask for. The control: a short `.nvmrc`, written.
    #[tokio::test]
    async fn eject_writes_nothing_when_a_file_it_asked_for_was_skipped() {
        let dir = scratch("n3-skipped");
        node_app(&dir);
        std::fs::write(dir.join(".nvmrc"), format!("22{}", " ".repeat(300 * 1024))).unwrap();
        let (code, out, err) = ejected(&dir).await;
        assert_eq!(code, 1, "{out}\n{err}");
        assert!(
            out.contains("nothing written: the detection did not read all it asked for: read.skipped (.nvmrc)"),
            "{out}"
        );
        assert_eq!(written(&dir), [false, false]);
        std::fs::write(dir.join(".nvmrc"), "22").unwrap();
        let (code, out, err) = ejected(&dir).await;
        assert_eq!(code, 0, "the control: {out}\n{err}");
        assert_eq!(written(&dir), [true, true]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `build detect` and `build eject` walk the folder only until the read budget's time: with its
    /// deadline passed the listing is cut at once (`detect.tree_truncated`), though the detection's
    /// own budget has time left. The control: the whole budget lists the folder whole.
    #[tokio::test]
    async fn the_folder_is_walked_only_within_the_budgets_time() {
        let dir = scratch("n1-deadline");
        node_app(&dir);
        let truncated = |a: &ever_one_build_detect::Analysis| {
            a.findings.iter().any(|f| f.code == "detect.tree_truncated")
        };
        let passed = std::time::Instant::now();
        let (cut, _) = analysis_until(&dir, None, &[], Budget::default(), passed)
            .await
            .unwrap();
        assert!(truncated(&cut), "{:?}", cut.findings);
        let (whole, _) = analysis_of(&dir, None, &[], Budget::default())
            .await
            .unwrap();
        assert!(!truncated(&whole), "the control: {:?}", whole.findings);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A listing cut short (`detect.tree_truncated`) is a short reading for `build eject`: it
    /// writes nothing and exits 1. Otherwise only the info finding would be printed and the
    /// Dockerfile written, though the detection saw part of the folder: a manifest past the cut
    /// (behind more entries than a marker search lists, on a disk that ignores letter case; or in a
    /// first-level folder the walk never reached, cut while still listing the root) would never be
    /// seen, and a root that decides without reading anything (an `index.html`, so static) would be
    /// planned. Here the folder holds an `index.html` and as many other files as the detection
    /// looks at, all sorting after it: the listing keeps the `index.html` and is cut. The control:
    /// without them, the same folder is written.
    #[tokio::test]
    async fn eject_writes_nothing_from_a_listing_cut_short() {
        let dir = scratch("nit2-truncated");
        std::fs::write(dir.join("index.html"), "<h1>up</h1>").unwrap();
        let padding = dir.join("zz-padding");
        std::fs::create_dir_all(&padding).unwrap();
        for i in 0..ever_one_build_detect::analyze::TREE_LIMIT {
            std::fs::write(padding.join(format!("{i:05}")), "").unwrap();
        }
        let (code, out, err) = ejected(&dir).await;
        assert_eq!(code, 1, "{out}\n{err}");
        assert!(
            out.contains("nothing written: the detection did not read all it asked for: detect.tree_truncated (repository)"),
            "{out}"
        );
        assert_eq!(written(&dir), [false, false]);
        std::fs::remove_dir_all(&padding).unwrap();
        let (code, out, err) = ejected(&dir).await;
        assert_eq!(code, 0, "the control: {out}\n{err}");
        assert_eq!(written(&dir), [true, true]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
