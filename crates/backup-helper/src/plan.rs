//! What the helper reads on its standard input: a preamble line with the password, then the plan as
//! one JSON document. Nothing comes from argv or the environment.
//!
//! ```text
//! password <40 letters and digits>      (or `password -` when the plan needs none)
//! {"engine":"postgres","host":…,"parts":[{"number":1,"url":"https://…"}],…}
//! ```

use serde::Deserialize;

/// 16 MiB: a dump's stream is cut into entries of this size (decision 11).
pub const DEFAULT_CHUNK: usize = 16 * 1024 * 1024;

/// S3's smallest part but the last.
pub const MIN_PART: u64 = 5 * 1024 * 1024;

/// The largest part the helper holds in memory.
pub const MAX_PART: u64 = 512 * 1024 * 1024;

fn default_chunk() -> usize {
    DEFAULT_CHUNK
}

/// One presigned part URL.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PartUrl {
    /// From 1.
    pub number: u32,
    /// Where a `PUT` of the part's bytes goes.
    pub url: String,
}

/// A dump's plan.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DumpPlan {
    /// `postgres`.
    pub engine: String,
    /// The database's host on the environment's network.
    pub host: String,
    /// Its port.
    pub port: u16,
    /// The role the dump connects as.
    pub user: String,
    /// The logical databases, each dumped on its own (`dump/<db>`).
    pub databases: Vec<String>,
    /// Also the roles and other globals, without their passwords (`dump/globals.sql`).
    #[serde(default)]
    pub globals: bool,
    /// The age recipients the archive is encrypted to.
    pub recipients: Vec<String>,
    /// A dump's entry size.
    #[serde(default = "default_chunk")]
    pub chunk: usize,
    /// Each ciphertext part's size but the last.
    pub part_size: u64,
    /// Every part URL the upload may use, numbered from 1.
    pub parts: Vec<PartUrl>,
    /// `meta/backup.json` (decision 15).
    pub meta: serde_json::Value,
}

/// What the standard input held.
pub struct Input {
    /// The password, shape-checked (`None`: `password -`).
    pub password: Option<String>,
    /// The plan.
    pub plan: DumpPlan,
}

impl std::fmt::Debug for Input {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Input")
            .field("password", &self.password.as_ref().map(|_| "[redacted]"))
            .field("plan", &self.plan)
            .finish()
    }
}

/// A name the dump's argv carries: letters, digits, `_`, `-`, `.`, not starting with `-`, at
/// most 253 bytes, so it can be neither an option nor anything a shell or `pgpass` reads
/// specially.
fn safe_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Reads and checks the standard input of a dump of Postgres, the one engine the helper dumps.
///
/// # Errors
/// What is wrong with it, never repeating the password.
pub fn parse(stdin: &str) -> Result<Input, String> {
    parse_for(stdin, &["postgres"])
}

/// [`parse`] for a plan of one of `engines`: the fake dump also reads the fake engine's plans.
pub(crate) fn parse_for(stdin: &str, engines: &[&str]) -> Result<Input, String> {
    let (first, rest) = stdin
        .split_once('\n')
        .ok_or("the input is a password line, then the plan")?;
    let password = match first.trim_end_matches('\r').strip_prefix("password ") {
        Some("-") => None,
        Some(value) if ever_one_op_secrets::password_shaped(value) => Some(value.to_owned()),
        Some(_) => {
            return Err(
                "op_secret_shape: the password is not a password's shape (40 letters and digits)"
                    .into(),
            );
        }
        None => return Err("the first line is `password <value>` or `password -`".into()),
    };
    let plan: DumpPlan =
        serde_json::from_str(rest).map_err(|e| format!("the plan does not parse: {e}"))?;
    check(&plan, engines)?;
    Ok(Input { password, plan })
}

fn check(plan: &DumpPlan, engines: &[&str]) -> Result<(), String> {
    if !engines.contains(&plan.engine.as_str()) {
        return Err(format!("no dump for engine `{}` here", plan.engine));
    }
    for (what, name) in [("host", &plan.host), ("user", &plan.user)] {
        if !safe_name(name) {
            return Err(format!("the {what} is not a plain name"));
        }
    }
    if let Some(db) = plan.databases.iter().find(|d| !safe_name(d)) {
        return Err(format!("database `{db}` is not a plain name"));
    }
    if plan.databases.is_empty() && !plan.globals {
        return Err("the plan dumps nothing".into());
    }
    if plan.recipients.is_empty()
        || !plan
            .recipients
            .iter()
            .all(|r| ever_one_workspace_export::valid_recipient(r))
    {
        return Err("the plan's recipients are age X25519 recipients, at least one".into());
    }
    if !(1024 * 1024..=64 * 1024 * 1024).contains(&plan.chunk) {
        return Err("a chunk is 1 to 64 MiB".into());
    }
    if !(MIN_PART..=MAX_PART).contains(&plan.part_size) {
        return Err("a part is 5 to 512 MiB".into());
    }
    if plan.parts.is_empty()
        || plan
            .parts
            .iter()
            .zip(1_u32..)
            .any(|(p, n)| p.number != n || !p.url.starts_with("http"))
    {
        return Err("the part URLs are numbered from 1, in order".into());
    }
    Ok(())
}
