//! A stack's services, read at detection (spec 083 / H62): what each service runs,
//! publishes and mounts, the service a deploy routes to (its primary), and what stops or worries a
//! deploy of it, as `stack.*` findings.
//!
//! The stack file, its `.env` and its sample file are read here, within what is left of the
//! detection's budget, so the two reads stay within one (40 files, 2 MiB, 10 s). The file is read
//! once, off the runtime's threads, by `ever_one_formats::compose` with the person's values for its
//! `ports` entries ([`PortValues`]) and the repository's `.env` and sample texts, in this order
//! (given, `.env`, the file's default, the sample); `compose::stack` turns it into the services,
//! names only. The interpolation's inputs and the primary's choice are this module's; the shape is
//! the reader's.
//!
//! No value leaves: the person's values are never serialized or shown, the `.env` and sample texts
//! are read for this one call, a service's `environment` gives its names only, and a refusal of
//! the file never quotes a value of it. What reaches the detection document is
//! each published and container port, and which source gave each variable. What the document
//! holds is bounded whatever the file: at most [`SERVICES_MAX`] services, each
//! with at most [`PORTS_MAX`] ports and [`LIST_MAX`] of any other list, and at most
//! [`FINDINGS_MAX`] `stack.*` findings and [`FINDINGS_BYTES_MAX`] of them, each said once, then how
//! many more; a service's name is one Compose reads, and every key path and word of the file a
//! finding shows is shown as a refusal shows the file's text ([`ever_one_formats::shown`]).
//! Every other text of the file a service keeps is at most [`NAME_MAX`] bytes (a name) or
//! [`TEXT_MAX`] (a path, a reference), and none holds a control, format or invisible character, so
//! what stores and shows the document never escapes it; a
//! text whose grammar is ASCII (an image reference, a name) is printable ASCII;
//! a build's context and Dockerfile, a bind mount's source and an `env_file` are paths in the
//! repository, else not kept, and an image is a reference in
//! the registries' grammar; a text that would need cutting is not kept, since a
//! part of it would name something else. All the services' values kept and the
//! records below are at most [`KEPT_BYTES_MAX`] as the document writes them, the
//! records' worst case taken off the values' budget up front, and the primary's
//! image, build and ports counted first. What a service
//! declares and the detection does not keep is recorded at it (its image, its build, mounts, its
//! `tmpfs` mounts, `volumes_from`, `extends`), and what the file declares at `services` (a service
//! not kept) and `include` (other files), never cut (`stack.*_dropped`), so a deploy's plan can
//! block on it; a service left with neither an image nor a build is said and is never the primary.
//! The plan takes these findings and plans the stack from these services (`plan::stack`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use ever_one_build_detect::sample_env::SAMPLE_MAX_BYTES;
use ever_one_build_detect::{Analysis, Budget, BudgetTree, CHECK, FileTree, ReadStats, TreeError};
use ever_one_core::OneError;
use ever_one_formats::compose::{self, MountKind, Stack, StackService, Variables};
use ever_one_formats::{FindingKind, ReadError, holds_hidden, shown};
use ever_one_preflight_api::{Finding, Next};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::errors::from_host;

/// The most services a stack's detection reads, in the file's order.
pub(crate) const SERVICES_MAX: usize = 64;
/// The most ports (and port variables) of one service it keeps.
pub(crate) const PORTS_MAX: usize = 64;
/// The most of any other list of one service it keeps (mounts, dependencies, the names its
/// `environment` sets, its `env_file`s).
pub(crate) const LIST_MAX: usize = 256;
/// The most `stack.*` findings it says, then one that says how many more. The records of what
/// the file declares and the detection does not keep whole ([`not_kept_whole`], at most six a
/// service and two for the file) come on top, never cut, within a reserve of their own
/// ([`records_reserve`]).
pub(crate) const FINDINGS_MAX: usize = 64;
/// The most bytes of `stack.*` findings it says, each counted as the detection document writes it
/// (its JSON), then one that says how many more.
const FINDINGS_BYTES_MAX: usize = 48 * 1024;
/// The longest service name it reads, and the longest name a service keeps (a name its
/// `environment` sets, a port variable's) or host address or protocol a port keeps, in bytes: a
/// longer one is not kept.
const NAME_MAX: usize = 64;
/// The longest path or reference a service keeps (its image, its build context and Dockerfile, a
/// mount's source and target, an `env_file`), in bytes: a longer
/// one is not kept, since a part of it would name something else.
const TEXT_MAX: usize = 1024;
/// The most bytes of values the services keep and of the records of what the detection does not
/// keep whole, in all, each counted as the detection document writes it (its JSON, and a comma).
/// The records' worst case ([`records_reserve`]) is taken off it up front, and the values get what
/// is left ([`values_budget`]): past it, no further value is kept. With the services' names and
/// keys and the other findings ([`FINDINGS_BYTES_MAX`], and the one that says how many more), the
/// stack's part of the document stays under 320 KiB, whatever the file.
pub(crate) const KEPT_BYTES_MAX: usize = 256 * 1024;
/// The most segments of a key path a finding shows, then `…`.
const SEGMENTS_MAX: usize = 8;
/// The most services, ports or entries a finding lists, then how many more.
const LISTED_MAX: usize = 8;

/// What a stack's port step asks (`set_port_values`): the variables'
/// values in `port_values`, which the person gives (a create's `values` are another field).
const GIVE_PORT_VALUES: &str = "Give the variables a value in `port_values`, at detect or at a \
     plan of the flow (the person gives them: an assistant is not offered them)";

/// Why `port_values` is refused: the rule, never a value.
const PORT_VALUES_RULE: &str = "`port_values` are at most 32 variables by name (a letter or `_` \
     first, then letters, digits or `_`), each value text of at most 255 bytes";

/// The person's values for the variables a stack's `ports` entries take (`"${WEB_PORT}:8080"`),
/// by name: the answer to a stack's `set_port_values`. Read for the one detection that is given
/// them and never kept: never serialized (neither the flow's stored input, its identity, a create's
/// request hash nor the audit holds them), shown by name only, and never in the detection
/// document, a finding or the plan, where only the resulting port is. Only the names a `ports`
/// entry uses reach the Compose reader, each one filled in ([`PortValues::for_ports`]): any other
/// name is dropped, and so is an empty value (an empty `IP` binds every interface, where leaving
/// it out does not).
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct PortValues(BTreeMap<String, String>);

impl fmt::Debug for PortValues {
    /// The names given, never a value.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

impl<'de> Deserialize<'de> for PortValues {
    /// A map of names to text, or `null` for none: what MCP clients send for a property they
    /// leave out, which the host's validator lets through as absent. At most
    /// [`super::PORT_VALUES_MAX`] names, each a variable's name, each value at most
    /// [`super::PORT_VALUE_MAX`] bytes: checked here, since the validator does not check
    /// `maxProperties`. A refusal names the rule, never a value or a name.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let refused = || D::Error::custom(PORT_VALUES_RULE);
        let given = Option::<BTreeMap<String, Value>>::deserialize(deserializer)
            .map_err(|_| refused())?
            .unwrap_or_default();
        if given.len() > super::PORT_VALUES_MAX {
            return Err(refused());
        }
        given
            .into_iter()
            .map(|(name, value)| match value {
                Value::String(text)
                    if crate::plan::valid_variable_name(&name)
                        && text.len() <= super::PORT_VALUE_MAX =>
                {
                    Ok((name, text))
                }
                _ => Err(refused()),
            })
            .collect::<Result<_, _>>()
            .map(Self)
    }
}

impl PortValues {
    /// The values of `names` (the variables the stack's `ports` entries take) that were filled
    /// in, each without the spaces around it: no other name, and no value
    /// that is empty or only spaces.
    fn for_ports(&self, names: &BTreeSet<String>) -> BTreeMap<String, String> {
        self.0
            .iter()
            .filter(|(name, _)| names.contains(*name))
            .map(|(name, value)| (name.clone(), value.trim().to_owned()))
            .filter(|(_, value)| !value.is_empty())
            .collect()
    }
}

/// What a stack's detection adds to the document.
#[derive(Debug, Default)]
pub(crate) struct StackRead {
    /// Its services, in the file's order, names only.
    pub(crate) services: Vec<StackService>,
    /// The service a deploy routes to: the one that publishes the port asked for, else the one
    /// that listens on it, else the only one that publishes a port.
    pub(crate) primary: Option<String>,
    /// What stops or worries a deploy of it (`stack.*`): at most [`FINDINGS_MAX`], then one that
    /// says how many more.
    pub(crate) findings: Vec<Finding>,
    /// What reading its files took from the detection's budget, which the document's `read`
    /// counts with the detector's own reads ([`read_in_all`]).
    pub(crate) read: ReadStats,
}

/// The stack `analysis` found, read from `tree` within what is left of `budget` (the one the
/// detection ran with), with the person's `values` for its `ports` entries,
/// and its primary for `port`; `None` when the detection is not a stack.
///
/// # Errors
/// The host's failures, as the detection's own reads report them. A file that is not read (past
/// the budget, too large, not UTF-8) is a `stack.unsupported` finding instead.
pub(crate) async fn read(
    tree: &dyn FileTree,
    analysis: &Analysis,
    budget: Budget,
    values: &PortValues,
    port: Option<u16>,
) -> Result<Option<StackRead>, OneError> {
    let Some(files) = &analysis.stack_files else {
        return Ok(None);
    };
    let left = budget.left(&analysis.read);
    let reader = BudgetTree::new(tree, left);
    let mut findings = Vec::new();
    let text = text_of(&reader, &files.compose, left.per_file, &mut findings).await?;
    let dotenv = match &files.dotenv {
        Some(path) => text_of(&reader, path, SAMPLE_MAX_BYTES, &mut findings).await?,
        None => None,
    };
    let sample = match &files.sample {
        Some(path) => text_of(&reader, path, SAMPLE_MAX_BYTES, &mut findings).await?,
        None => None,
    };
    let Some(text) = text else {
        return Ok(Some(StackRead {
            findings: capped(findings),
            read: reader.stats(),
            ..StackRead::default()
        }));
    };
    // Parsing and reading the file is the CPU's work, up to what the YAML limits allow: off the
    // runtime's threads.
    let (file, values) = (files.compose.clone(), values.clone());
    let mut read =
        tokio::task::spawn_blocking(move || read_text(&file, &text, &values, dotenv, sample, port))
            .await
            .map_err(OneError::internal)?;
    findings.append(&mut read.findings);
    read.findings = capped(findings);
    read.read = reader.stats();
    Ok(Some(read))
}

/// What the detection read in all: the detector's reads and the stack's, within one budget. A
/// part of the budget that ran out, a file skipped and a cut listing count from either.
pub(crate) fn read_in_all(detector: &ReadStats, stack: &ReadStats) -> ReadStats {
    let mut skipped = detector.skipped.clone();
    skipped.extend(
        stack
            .skipped
            .iter()
            .filter(|path| !detector.skipped.contains(path))
            .cloned(),
    );
    ReadStats {
        files: detector.files.saturating_add(stack.files),
        bytes: detector.bytes.saturating_add(stack.bytes),
        ms: detector.ms.saturating_add(stack.ms),
        truncated: detector.truncated || stack.truncated,
        skipped,
        spent: detector.spent.or(stack.spent),
    }
}

/// The codes of what the stack's blockers ask for next (`pick_port`, `set_port_values`), each once,
/// in order: the detection document says them in its `next_actions`, never `ready` beside a
/// blocker.
pub(crate) fn blockers_next(findings: &[Finding]) -> Vec<&'static str> {
    let mut out = Vec::new();
    for next in findings
        .iter()
        .filter(|f| f.is_blocker())
        .filter_map(|f| f.next)
    {
        if !out.contains(&next.as_str()) {
            out.push(next.as_str());
        }
    }
    out
}

/// The text of the file at `path`, at most `max` bytes, within the budget `reader` reads under;
/// `None` with a `stack.unsupported` finding when it is not read.
async fn text_of(
    reader: &BudgetTree<'_>,
    path: &str,
    max: u64,
    findings: &mut Vec<Finding>,
) -> Result<Option<String>, OneError> {
    let why = match reader.read(path, max).await {
        Ok(Some(bytes)) => match String::from_utf8(bytes) {
            Ok(text) => return Ok(Some(text)),
            Err(_) => "it is not UTF-8 text".to_owned(),
        },
        Ok(None) => "the repository does not have it at this commit".to_owned(),
        Err(TreeError::Source(e)) => return Err(from_host(e)),
        Err(e) => e.to_string(),
    };
    let path = shown_file(path);
    findings.push(unsupported(
        path.clone(),
        format!("`{path}` is not read ({why}): the stack's services are read without it."),
    ));
    Ok(None)
}

/// The stack in `text` (its stack file, at `file`): read with the person's `values` for its
/// `ports` entries and the repository's `.env` and sample texts, then its services, its primary
/// for `port`, and its findings, at most [`FINDINGS_MAX`] of them: [`read`]'s, without the files.
#[cfg(test)]
pub(super) fn of_text(
    file: &str,
    text: &str,
    values: &PortValues,
    dotenv: Option<String>,
    sample: Option<String>,
    port: Option<u16>,
) -> StackRead {
    let mut read = read_text(file, text, values, dotenv, sample, port);
    read.findings = capped(std::mem::take(&mut read.findings));
    read
}

/// [`of_text`], every finding kept. They come in the order a person answers them: the primary's
/// (a blocker), the entries whose variables gave no port, what the detection leaves out of the
/// stack, then what the reader does not map.
fn read_text(
    file: &str,
    text: &str,
    values: &PortValues,
    dotenv: Option<String>,
    sample: Option<String>,
    port: Option<u16>,
) -> StackRead {
    // Parsed once: the reader asks for the values of the variables a `ports` entry takes, known
    // before any value is looked up, and only these of the person's values reach it.
    let read = match compose::read_yaml_asking(text, |names| Variables {
        given: values.for_ports(names),
        dotenv,
        sample,
    }) {
        Ok(read) => read,
        Err(e) => return refused(file, &e),
    };
    let mut stack = compose::stack(&read);
    // What the file declares, before any of it is left out ([`not_kept_whole`]).
    let declared = Declared::of(&stack.services);
    // The stack file's directory, as deep as its path from the repository's root: a path the
    // file names may climb that far and no further.
    let left_out = kept(&mut stack, file.matches('/').count());
    // The primary is chosen from what is kept, among the services that run, before the budget,
    // which counts its image, build and ports first: a file past the budget never loses the port
    // a deploy routes to, nor what runs there.
    let (primary, chosen) = primary(&stack.services, port);
    let spent = budgeted(&mut stack.services, primary.as_deref());
    // Once every drop is made.
    let idle = nothing_to_run(&stack.services);
    let whole = not_kept_whole(&stack, &declared);
    let (unresolved, unmapped) = findings_of(&stack);
    let mut findings = chosen;
    findings.extend(spent);
    findings.extend(unresolved);
    findings.extend(left_out);
    findings.extend(idle);
    findings.extend(whole);
    findings.extend(unmapped);
    StackRead {
        services: stack.services,
        primary,
        findings,
        read: ReadStats::default(),
    }
}

/// A stack file the reader refuses: said, and nothing else read from it. Its words name the rule
/// the file breaks and never quote a value of it (`ever-one-yaml`'s refusals).
fn refused(file: &str, why: &ReadError) -> StackRead {
    StackRead {
        findings: vec![unsupported(
            shown_file(file),
            format!("The stack file is not read ({why}): its services are not known until it is."),
        )],
        ..StackRead::default()
    }
}

/// The services a detection keeps, each said when left out: a service whose name Compose does not
/// read (letters, digits, `.`, `_` and `-`) or longer than [`NAME_MAX`], every service past
/// [`SERVICES_MAX`], and every port past [`PORTS_MAX`] and item past [`LIST_MAX`] of a service's
/// lists. A build whose context or Dockerfile is not a path in the repository
/// is not kept, nor a bind mount's source or an `env_file` that is not one ([`repository_paths`]);
/// an image is read as a reference with the other texts ([`texts`]). A service left with neither an
/// image nor a build is said once every drop is made ([`nothing_to_run`]). `depth` is how deep the
/// stack file's directory is in the repository.
fn kept(stack: &mut Stack, depth: usize) -> Vec<Finding> {
    let mut said = Vec::new();
    let mut services: Vec<StackService> = std::mem::take(&mut stack.services)
        .into_iter()
        .filter(|service| {
            let read = service_name(&service.name);
            if !read {
                said.push(unsupported(
                    format!("services.{}", shown(&service.name)),
                    format!(
                        "The service's name is not one Compose reads (letters, digits, `.`, `_` \
                         and `-`) or is longer than {NAME_MAX} bytes: the service is not \
                         read. Rename it."
                    ),
                ));
            }
            read
        })
        .collect();
    if services.len() > SERVICES_MAX {
        said.push(unsupported(
            "services",
            format!(
                "The stack has {} services: the first {SERVICES_MAX} in the file are read, and \
                 the other {} are not.",
                services.len(),
                services.len() - SERVICES_MAX
            ),
        ));
        services.truncate(SERVICES_MAX);
    }
    for service in &mut services {
        let at = format!("services.{}", service.name);
        cut(&mut service.ports, PORTS_MAX, &at, "ports", &mut said);
        cut(
            &mut service.expose,
            PORTS_MAX,
            &at,
            "exposed ports",
            &mut said,
        );
        cut(
            &mut service.port_variables,
            PORTS_MAX,
            &at,
            "port variables",
            &mut said,
        );
        cut(&mut service.volumes, LIST_MAX, &at, "mounts", &mut said);
        cut(
            &mut service.depends_on,
            LIST_MAX,
            &at,
            "dependencies",
            &mut said,
        );
        cut(
            &mut service.environment,
            LIST_MAX,
            &at,
            "`environment` names",
            &mut said,
        );
        cut(
            &mut service.env_files,
            LIST_MAX,
            &at,
            "`env_file`s",
            &mut said,
        );
        repository_paths(service, &at, depth, &mut said);
    }
    let read: BTreeSet<String> = services.iter().map(|s| s.name.clone()).collect();
    for service in &mut services {
        texts(service, &read, &mut said);
    }
    stack.services = services;
    said
}

/// A service's paths in the repository (an allow-list, in place of reading
/// remote addresses): its build is kept only when
/// its context is a path in the repository, from the stack file's directory (`depth` deep), and
/// its Dockerfile one from the context ([`within`]); a bind mount's source only when it is one
/// too, else the mount is kept without its source, so a deploy still sees a bind mount; an
/// `env_file` only when it is one, from the stack file's directory as Compose reads it. Anything
/// else (a remote address, the scp-like form, an absolute or a Windows path, a `@`, a `:`, a `..`
/// past the repository's root) is not kept, since a part of it may be a credential, and is said at
/// `at`'s key.
fn repository_paths(service: &mut StackService, at: &str, depth: usize, said: &mut Vec<Finding>) {
    if let Some(build) = &service.build {
        let kept = within(depth, &build.context).is_some_and(|context| {
            build
                .dockerfile
                .as_deref()
                .is_none_or(|file| within(context, file).is_some())
        });
        if !kept {
            service.build = None;
            said.push(unsupported(
                format!("{at}.build"),
                format!(
                    "The build's context or Dockerfile is not a path in this repository \
                     ({PATH_GRAMMAR}): the build is not kept, since a part of it may be a \
                     credential. A stack is built from the repository's directories: give one as \
                     the context."
                ),
            ));
        }
    }
    let mut sources = 0;
    for mount in &mut service.volumes {
        if mount.kind == MountKind::Bind
            && mount
                .source
                .as_deref()
                .is_some_and(|source| within(depth, source).is_none())
        {
            mount.source = None;
            sources += 1;
        }
    }
    if sources > 0 {
        said.push(unsupported(
            format!("{at}.volumes"),
            format!(
                "{sources} of the service's bind mounts have a source that is not a path in this \
                 repository ({PATH_GRAMMAR}): their source is not kept, since a part of it may be \
                 a credential."
            ),
        ));
    }
    let before = service.env_files.len();
    service
        .env_files
        .retain(|file| within(depth, file).is_some());
    let files = before - service.env_files.len();
    if files > 0 {
        said.push(unsupported(
            format!("{at}.env_file"),
            format!(
                "{files} of the service's `env_file`s are not a path in this repository \
                 ({PATH_GRAMMAR}): they are not kept, since a part of one may be a credential."
            ),
        ));
    }
}

/// The file's text a service keeps, bounded: a text that holds a character that hides in a line
/// ([`holds_hidden`]: a control or format character, a separator, a default-ignorable code point,
/// one that shows nothing) is not kept, so what stores and shows the document never escapes it; nor
/// is a text whose grammar is ASCII (an image reference, a name its `environment` sets, a port
/// variable's, a port's protocol or host address) with a character outside printable ASCII; nor a
/// name longer than [`NAME_MAX`] bytes or a path or a reference longer than [`TEXT_MAX`], since a
/// part of it would name something else. A build whose context or Dockerfile is not kept is not
/// kept, a mount whose source or target is not, a port whose protocol or host address is not, nor a
/// port whose protocol is not `tcp` or `udp` or whose host address is not an IP address, nor an
/// image that is not an image reference ([`an_image`]). A dependency that is not a service the
/// detection reads (`read`) is not kept, so a dependency, as a service's name, is ASCII too. Each
/// is said, at the service's key.
fn texts(service: &mut StackService, read: &BTreeSet<String>, said: &mut Vec<Finding>) {
    let at = format!("services.{}", service.name);
    let mut keep = Keep { at: &at, said };
    keep.optional(&mut service.image, "image", "image reference", REFERENCE);
    // An image reference in the registries' grammar, else not kept; a `$` is a
    // variable's only where the reader kept the image as written.
    let interpolates = service.image_interpolates;
    if service
        .image
        .as_deref()
        .is_some_and(|image| !an_image(image, interpolates))
    {
        service.image = None;
        keep.said.push(unsupported(
            format!("{at}.image"),
            format!(
                "The image is not an image reference ({IMAGE_GRAMMAR}): it is not kept, since a \
                 part of it may be a credential. Name the registry and the image only, and give \
                 the registry's credentials to the workspace."
            ),
        ));
    }
    let build_kept = service.build.as_ref().is_none_or(|b| {
        keep.keeps("build", "build (its context)", &b.context, PATH)
            && b.dockerfile
                .as_deref()
                .is_none_or(|d| keep.keeps("build", "build (its Dockerfile)", d, PATH))
    });
    if !build_kept {
        service.build = None;
    }
    keep.list(
        &mut service.volumes,
        "volumes",
        "mounts (a source or a target)",
        PATH,
        |m| [Some(m.target.as_str()), m.source.as_deref()],
    );
    keep.list(
        &mut service.ports,
        "ports",
        "ports (a protocol or a host address)",
        ASCII_NAME,
        |p| [Some(p.protocol.as_str()), p.host_ip.as_deref()],
    );
    // As an interpolated one is read: `tcp` or `udp`, and an IP address or none.
    let before = service.ports.len();
    service.ports.retain(|p| {
        compose::a_protocol(&p.protocol) && p.host_ip.as_deref().is_none_or(compose::a_host)
    });
    let gone = before - service.ports.len();
    if gone > 0 {
        keep.said.push(unsupported(
            format!("{at}.ports"),
            format!(
                "{gone} of the service's ports have a protocol other than `tcp` or `udp`, or a \
                 host address that is not an IP address, so they are not kept: write them as \
                 Compose reads them."
            ),
        ));
    }
    keep.list(
        &mut service.port_variables,
        "ports",
        "port variables",
        ASCII_NAME,
        |v| [Some(v.variable.as_str()), None],
    );
    keep.list(
        &mut service.environment,
        "environment",
        "`environment` names",
        ASCII_NAME,
        |name| [Some(name.as_str()), None],
    );
    keep.list(
        &mut service.env_files,
        "env_file",
        "`env_file`s",
        PATH,
        |file| [Some(file.as_str()), None],
    );
    let before = service.depends_on.len();
    service.depends_on.retain(|d| read.contains(&d.service));
    let gone = before - service.depends_on.len();
    if gone > 0 {
        keep.said.push(unsupported(
            format!("{at}.depends_on"),
            format!(
                "{gone} of the service's dependencies are not services the detection reads: they \
                 are not kept."
            ),
        ));
    }
}

/// What a text a service keeps may be ([`Keep`]): at most `max` bytes, and printable ASCII only
/// when its grammar is ASCII (`ascii`).
#[derive(Clone, Copy)]
struct Bound {
    /// The most bytes it may be.
    max: usize,
    /// Whether it is printable ASCII only (U+0020-U+007E).
    ascii: bool,
}

/// A path: a build's context and Dockerfile, a mount's source and target, an `env_file`.
const PATH: Bound = Bound {
    max: TEXT_MAX,
    ascii: false,
};
/// An image reference, whose grammar is ASCII.
const REFERENCE: Bound = Bound {
    max: TEXT_MAX,
    ascii: true,
};
/// A name its `environment` sets, a port variable's, a port's protocol or host address, whose
/// grammar is ASCII (for the port's).
const ASCII_NAME: Bound = Bound {
    max: NAME_MAX,
    ascii: true,
};

/// Why a text a service keeps is not kept, if it is not ([`Keep`]): in this order, the first
/// that holds when an item has two texts.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Unkept {
    /// It holds a character that hides in a line ([`holds_hidden`]).
    Hiding,
    /// Its grammar is ASCII and it holds a character outside printable ASCII.
    Foreign,
    /// It is longer than the bound's bytes.
    Long,
}

impl Unkept {
    /// Why `text` is not kept under `bound`, or `None` when it is kept.
    fn of(text: &str, bound: Bound) -> Option<Self> {
        if holds_hidden(text) {
            Some(Self::Hiding)
        } else if bound.ascii && !text.bytes().all(|b| matches!(b, b' '..=b'~')) {
            Some(Self::Foreign)
        } else if text.len() > bound.max {
            Some(Self::Long)
        } else {
            None
        }
    }
}

/// Keeps a service's texts within their bounds, saying each one not kept, at the service's key
/// (`at`) ([`texts`]).
struct Keep<'a> {
    /// `services.<name>`.
    at: &'a str,
    /// The findings it adds to.
    said: &'a mut Vec<Finding>,
}

impl Keep<'_> {
    /// Whether `text` is kept: not when it holds a character that hides in a line, holds a
    /// character outside printable ASCII where its grammar is ASCII, or is longer than its bound,
    /// said at `key`.
    fn keeps(&mut self, key: &str, what: &str, text: &str, bound: Bound) -> bool {
        let why = match Unkept::of(text, bound) {
            None => return true,
            Some(Unkept::Hiding) => format!(
                "The {what} holds a control, format or invisible character, so it is not kept: \
                 write it without one."
            ),
            Some(Unkept::Foreign) => format!(
                "The {what} holds a character outside printable ASCII, which its grammar does not \
                 have, so it is not kept: write it in ASCII."
            ),
            Some(Unkept::Long) => format!(
                "The {what} is longer than {} bytes, so it is not kept: a part of it would name \
                 something else.",
                bound.max
            ),
        };
        self.said
            .push(unsupported(format!("{}.{key}", self.at), why));
        false
    }

    /// `text` not kept when it does not fit ([`Keep::keeps`]).
    fn optional(&mut self, text: &mut Option<String>, key: &str, what: &str, bound: Bound) {
        if text
            .as_deref()
            .is_some_and(|t| !self.keeps(key, what, t, bound))
        {
            *text = None;
        }
    }

    /// The items of `list` whose texts (`texts`) each fit: the others not kept, said by count at
    /// `key`, those holding a character that hides in a line apart from those outside ASCII and
    /// those too long.
    fn list<T>(
        &mut self,
        list: &mut Vec<T>,
        key: &str,
        what: &str,
        bound: Bound,
        texts: impl Fn(&T) -> [Option<&str>; 2],
    ) {
        let (mut hiding, mut foreign, mut long) = (0, 0, 0);
        list.retain(|item| {
            let worst = texts(item)
                .into_iter()
                .flatten()
                .filter_map(|t| Unkept::of(t, bound))
                .min();
            match worst {
                None => return true,
                Some(Unkept::Hiding) => hiding += 1,
                Some(Unkept::Foreign) => foreign += 1,
                Some(Unkept::Long) => long += 1,
            }
            false
        });
        let at = format!("{}.{key}", self.at);
        if hiding > 0 {
            self.said.push(unsupported(
                at.clone(),
                format!(
                    "{hiding} of the service's {what} hold a control, format or invisible \
                     character, so they are not kept: write them without one."
                ),
            ));
        }
        if foreign > 0 {
            self.said.push(unsupported(
                at.clone(),
                format!(
                    "{foreign} of the service's {what} hold a character outside printable ASCII, \
                     which their grammar does not have, so they are not kept: write them in ASCII."
                ),
            ));
        }
        if long > 0 {
            self.said.push(unsupported(
                at,
                format!(
                    "{long} of the service's {what} are longer than {} bytes, so they are not \
                     kept: a part of one would name something else.",
                    bound.max
                ),
            ));
        }
    }
}

/// The services' values within [`values_budget`]: each value counted as the detection document
/// writes it, the `primary`'s image, build and ports first (at most [`PORTS_MAX`] ports, so always
/// kept, so the primary never loses what it runs), then in the file's order of the
/// services and, in each, its image, its build, its ports, the ports it exposes, its probe, its
/// port variables, its mounts, its dependencies, its `environment` names, its `env_file`s, its
/// replicas, limits and restart policy, and the keys it does not carry. Once a value does not fit,
/// neither it nor any value after it is kept, and one record says how many were not
/// ([`values_record`]): a deploy's plan blocks on it, since what is dropped may change what runs.
fn budgeted(services: &mut [StackService], primary: Option<&str>) -> Option<Finding> {
    let budget = values_budget();
    let mut purse = Purse::new(budget);
    let is_primary = |service: &StackService| primary == Some(service.name.as_str());
    if let Some(first) = services.iter_mut().find(|s| is_primary(s)) {
        purse.runs(first);
        purse.list(&mut first.ports);
    }
    for service in services.iter_mut() {
        if !is_primary(service) {
            purse.runs(service);
            purse.list(&mut service.ports);
        }
        purse.list(&mut service.expose);
        purse.option("probe", &mut service.probe);
        purse.list(&mut service.port_variables);
        purse.list(&mut service.volumes);
        purse.list(&mut service.depends_on);
        purse.list(&mut service.environment);
        purse.list(&mut service.env_files);
        purse.option("replicas", &mut service.replicas);
        purse.option("cpu_millis", &mut service.cpu_millis);
        purse.option("memory_mib", &mut service.memory_mib);
        purse.option("restart", &mut service.restart);
        purse.list(&mut service.not_carried);
    }
    (purse.dropped > 0).then(|| values_record(budget, purse.dropped))
}

/// The record of the `dropped` values [`budgeted`] did not keep within `budget` bytes
/// ([`VALUES_DROPPED`] at `stack`): never cut, and a deploy's plan blocks on
/// it.
fn values_record(budget: usize, dropped: usize) -> Finding {
    record(
        VALUES_DROPPED,
        "stack",
        format!(
            "The services' values reach {} KiB as the detection writes them (of {} KiB, the rest \
             kept for the records of what it does not keep whole): the {dropped} values after \
             that are not kept (images, builds, ports, mounts, names, files and what a service \
             runs with, in the file's order, the primary's image, build and ports first). A \
             stack file this large is not detected whole.",
            budget / 1024,
            KEPT_BYTES_MAX / 1024,
        ),
    )
}

/// The bytes the services' values may take: [`KEPT_BYTES_MAX`], less the records' worst case
/// ([`records_reserve`]), taken off up front.
fn values_budget() -> usize {
    KEPT_BYTES_MAX.saturating_sub(records_reserve())
}

/// What [`budgeted`] may spend and has spent, whether it is spent, and how many values it did
/// not keep.
struct Purse {
    /// The bytes it may spend.
    budget: usize,
    /// The bytes kept so far.
    spent: usize,
    /// A value did not fit: no further one is kept.
    full: bool,
    /// The values not kept.
    dropped: usize,
}

impl Purse {
    /// A purse of `budget` bytes, none spent.
    fn new(budget: usize) -> Self {
        Self {
            budget,
            spent: 0,
            full: false,
            dropped: 0,
        }
    }

    /// Whether `value` is kept: its JSON and a comma fit in what is left.
    fn keeps<T: Serialize>(&mut self, value: &T) -> bool {
        self.fits(written(value))
    }

    /// Whether a value of `size` bytes is kept: it fits in what is left, and no value before it
    /// did not.
    fn fits(&mut self, size: usize) -> bool {
        if !self.full {
            if self.spent.saturating_add(size) <= self.budget {
                self.spent += size;
                return true;
            }
            self.full = true;
        }
        self.dropped += 1;
        false
    }

    /// The items of `list` that are kept ([`Purse::keeps`]).
    fn list<T: Serialize>(&mut self, list: &mut Vec<T>) {
        list.retain(|item| self.keeps(item));
    }

    /// `value`, the value of `key`, kept or not: the document writes the key only with a value,
    /// so its key (`"key":`), its JSON and a comma must fit in what is left.
    fn option<T: Serialize>(&mut self, key: &str, value: &mut Option<T>) {
        if value
            .as_ref()
            .is_some_and(|v| !self.fits(written(v).saturating_add(key.len() + 3)))
        {
            *value = None;
        }
    }

    /// `service`'s image and build, each kept or not ([`Purse::keeps`]).
    fn runs(&mut self, service: &mut StackService) {
        if service.image.as_ref().is_some_and(|i| !self.keeps(i)) {
            service.image = None;
        }
        if service.build.as_ref().is_some_and(|b| !self.keeps(b)) {
            service.build = None;
        }
    }
}

/// The bytes `value` takes as the detection document writes it in a list: its JSON and a comma.
fn written<T: Serialize>(value: &T) -> usize {
    serde_json::to_vec(value)
        .map_or(usize::MAX, |json| json.len())
        .saturating_add(1)
}

/// Whether Compose reads `name` as a service's (`^[a-zA-Z0-9._-]+$`), and it is at most
/// [`NAME_MAX`] bytes.
fn service_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= NAME_MAX
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Keeps the first `max` of `list`, saying how many of the service at `at`'s `what` are left out.
fn cut<T>(list: &mut Vec<T>, max: usize, at: &str, what: &str, said: &mut Vec<Finding>) {
    if list.len() > max {
        said.push(unsupported(
            at.to_owned(),
            format!(
                "The service has {} {what}: the first {max} are read, and the other {} are not.",
                list.len(),
                list.len() - max
            ),
        ));
        list.truncate(max);
    }
}

/// What an image reference is, in a finding's words ([`an_image`]).
const IMAGE_GRAMMAR: &str = "an optional registry host and port, then lowercase path parts \
     joined by `/`, an optional tag and an optional digest, as a registry reads it, with a \
     variable by its name, or with a default that leaves one in its place; a scheme, a user, a \
     token, any other modifier or a literal `$` is not one";

/// Whether `image` is an image reference (an allow-list, not a
/// check for credentials): the registries contract's grammar
/// ([`super::is_reference`]: `[host[:port]/]path[:tag][@algorithm:hex]`, lowercase path parts, no
/// scheme, and no `@` but a digest's), in printable ASCII with no space. A variable stays as the
/// file writes it: the reader keeps the image as written because it
/// interpolates (`interpolates`, and the reader says so). It is one read both ways ([`shapes`]):
/// each `${NAME}` or `$NAME` as a letter, and each default (`${NAME:-…}`, `${NAME-…}`) in its
/// variable's place, so a default that is not a reference (one with a user and a
/// token) drops it, as written literally; any other modifier (`:?`, `:+`) drops it too. In any
/// other image a `$` is a literal one, the file's `$$` read, which no reference holds.
fn an_image(image: &str, interpolates: bool) -> bool {
    if interpolates {
        shapes(image).is_some_and(|(letters, defaults)| {
            super::is_reference(&letters) && super::is_reference(&defaults)
        })
    } else {
        super::is_reference(image)
    }
}

/// `text` read two ways: each variable it names (`${NAME}`, `$NAME`) as `x`, then each as its
/// default (`${NAME:-default}`, `${NAME-default}`; `x` when it has none), each `$$` as the literal
/// `$` it writes in both. `None` when a variable is not a name alone or with a default (a `:?`,
/// `?`, `:+` or `+` modifier), when a default holds a `$` or a `{` (a nested variable), or when a
/// `$` starts none: [`an_image`].
fn shapes(text: &str) -> Option<(String, String)> {
    let mut letters = String::with_capacity(text.len());
    let mut defaults = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('$') {
        letters.push_str(&rest[..at]);
        defaults.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        // Compose's escape first: `$$` writes a literal `$`, never a variable.
        if let Some(next) = after.strip_prefix('$') {
            letters.push('$');
            defaults.push('$');
            rest = next;
            continue;
        }
        let (name, default, next) = if let Some(braced) = after.strip_prefix('{') {
            let end = braced.find('}')?;
            let (name, default) = match braced[..end].split_once('-') {
                Some((name, default)) => (name.strip_suffix(':').unwrap_or(name), Some(default)),
                None => (&braced[..end], None),
            };
            (name, default, &braced[end + 1..])
        } else {
            let end = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            (&after[..end], None, &after[end..])
        };
        let mut bytes = name.bytes();
        let named = bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !named || default.is_some_and(|d| d.contains(['$', '{'])) {
            return None;
        }
        letters.push('x');
        defaults.push_str(default.unwrap_or("x"));
        rest = next;
    }
    letters.push_str(rest);
    defaults.push_str(rest);
    Some((letters, defaults))
}

/// What a path in the repository is, in a finding's words ([`within`]).
const PATH_GRAMMAR: &str = "letters, digits, `.`, `_`, `-` and `/`, relative, with no `//` and \
     no `..` past the repository's root; a remote address, an absolute path, a `@` or a `:` is not \
     one";

/// How deep `path` ends in the repository, from a directory `depth` deep, when it is a path in
/// the repository: `[A-Za-z0-9._/-]+`, not starting with `/`,
/// with no `//`, and no `..` segment that climbs past the repository's root; `None` otherwise, so
/// a remote address, the scp-like form, an absolute or a Windows path, and any `@`, `:` or `\`
/// are not one.
fn within(depth: usize, path: &str) -> Option<usize> {
    let grammar = !path.is_empty()
        && !path.starts_with('/')
        && !path.contains("//")
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'));
    if !grammar {
        return None;
    }
    path.split('/')
        .try_fold(depth, |deep, segment| match segment {
            "" | "." => Some(deep),
            ".." => deep.checked_sub(1),
            _ => Some(deep + 1),
        })
}

/// The reader's findings as the detection's, each at its key path as a refusal shows the file's
/// text: a `ports` entry whose variables gave no port is `stack.port_unresolved` (its message
/// names the variable and the source, never a value), apart; what the reader does not map is
/// `stack.unsupported`. What it leaves out on purpose (`ignored`) is not said, nor what it says of
/// an `environment`, whose names the variables step reads.
fn findings_of(stack: &Stack) -> (Vec<Finding>, Vec<Finding>) {
    let (mut unresolved, mut unmapped) = (Vec::new(), Vec::new());
    for service in &stack.services {
        let own = format!("services.{}", service.name);
        let environment = format!("{own}.environment");
        for f in &service.findings {
            let in_environment = f
                .path
                .strip_prefix(&environment)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'));
            if f.kind == FindingKind::Ignored || in_environment {
                continue;
            }
            // Read in this service, so its path is the service's, then its own keys.
            let subject = f.path.strip_prefix(&own).map_or_else(
                || shown_keys(&f.path),
                |rest| format!("{own}{}", shown_keys(rest)),
            );
            if service.unresolved_ports.contains(&f.path) {
                unresolved.push(
                    Finding::warning(
                        CHECK,
                        "stack.port_unresolved",
                        subject,
                        format!(
                            "{}. {GIVE_PORT_VALUES}, or choose the service to reach with `port`.",
                            f.message
                        ),
                    )
                    .with_next(Next::SetPortValues),
                );
            } else {
                unmapped.push(unsupported(subject, f.message.clone()));
            }
        }
    }
    for f in &stack.findings {
        if f.kind != FindingKind::Ignored {
            unmapped.push(unsupported(shown_keys(&f.path), f.message.clone()));
        }
    }
    (unresolved, unmapped)
}

/// The service a deploy routes to, from the ports `services` publish and listen on. With a port
/// asked for: the service that publishes it (a range counts each of its ports), else the one that
/// listens on it (a container range counts each of its ports: the platform reaches the
/// container's port, and does not bind the host's); several are the first in the file, said.
/// Without: the only one that publishes a port, else, none publishing, the only one with a port
/// ([`unpublished`]). When none can be chosen, the finding that says why:
/// `stack.port_not_published` (no service takes the port asked for; `set_port_values` first when an
/// entry's variables gave no port) and `stack.no_primary` (several publish and none was chosen, a
/// blocker; none publishes, a warning: the stack gets no address). Only a service that runs (an
/// image or a build, once kept) is one: a service with neither that takes a port is named in the
/// finding, or, when a primary is chosen with nothing said, in a warning of its own that names the
/// primary, so the address never moves to another service unsaid.
fn primary(services: &[StackService], port: Option<u16>) -> (Option<String>, Vec<Finding>) {
    let (running, idle): (Vec<&StackService>, Vec<&StackService>) =
        services.iter().partition(|s| runs(s));
    let (chosen, mut said) = choose(&running, port);
    let idle: Vec<&StackService> = idle.into_iter().filter(|s| !s.ports.is_empty()).collect();
    if !idle.is_empty() {
        let mut unreached = String::from(
            " A service with neither an `image` nor a `build` that the detection keeps is not \
             reached: ",
        );
        unreached.push_str(&names(&idle));
        unreached.push('.');
        if let Some(first) = said.first_mut() {
            first.fix.push_str(&unreached);
        } else {
            let mut fix = String::from("The stack is reached at ");
            match chosen.as_deref() {
                Some(name) => fix.push_str(&shown(name)),
                None => fix.push_str("no service"),
            }
            fix.push_str(", among the services that run.");
            fix.push_str(&unreached);
            said.push(unsupported("stack", fix));
        }
    }
    (chosen, said)
}

/// Whether `service` runs: it has an image or a build.
fn runs(service: &StackService) -> bool {
    service.image.is_some() || service.build.is_some()
}

/// [`primary`] among the services that run.
fn choose(services: &[&StackService], port: Option<u16>) -> (Option<String>, Vec<Finding>) {
    let publishing: Vec<&StackService> = services
        .iter()
        .copied()
        .filter(|s| s.ports.iter().any(|p| p.published.is_some()))
        .collect();
    let Some(port) = port else {
        return match publishing.as_slice() {
            [] => unpublished(services),
            [only] => (Some(only.name.clone()), Vec::new()),
            _ => (
                None,
                vec![
                    Finding::blocker(
                        CHECK,
                        "stack.no_primary",
                        "stack",
                        format!(
                            "Several services publish a port: {}. Choose the one to reach with \
                             `port`.",
                            listed(&publishing)
                        ),
                    )
                    .with_next(Next::PickPort),
                ],
            ),
        };
    };
    let publishes = |s: &&StackService| {
        s.ports.iter().any(|p| {
            p.published
                .is_some_and(|first| (first..=p.published_last.unwrap_or(first)).contains(&port))
        })
    };
    // A container range counts each of its ports.
    let listens = |s: &&StackService| {
        s.ports
            .iter()
            .any(|p| (p.target..=p.target_last.unwrap_or(p.target)).contains(&port))
    };
    let mut taking: Vec<&StackService> = services.iter().copied().filter(publishes).collect();
    if taking.is_empty() {
        taking = services.iter().copied().filter(listens).collect();
    }
    match taking.as_slice() {
        [] => (None, vec![not_taken(services, &publishing, port)]),
        [only] => (Some(only.name.clone()), Vec::new()),
        [first, ..] => (
            Some(first.name.clone()),
            vec![Finding::warning(
                CHECK,
                "stack.port_shared",
                format!("port {port}"),
                format!(
                    "Several services take port {port}: {}. `{}`, the first in the file, is the \
                     one a deploy reaches: take the port in one service only, or choose another \
                     with `port`.",
                    names(&taking),
                    first.name
                ),
            )],
        ),
    }
}

/// The primary of a stack none of whose services publishes a port, with no port asked for: the only
/// service with a port (it listens on it, or an entry's variables gave no published port); else
/// none, a warning (the stack gets no address) that asks for the variables' values when an entry's
/// gave no port (`set_port_values`).
fn unpublished(services: &[&StackService]) -> (Option<String>, Vec<Finding>) {
    let listening: Vec<&StackService> = services
        .iter()
        .copied()
        .filter(|s| !s.ports.is_empty())
        .collect();
    if let [only] = listening.as_slice() {
        return (Some(only.name.clone()), Vec::new());
    }
    let mut fix =
        "No service of the stack publishes a port: it gets no address. Publish the one to \
         reach in the stack file (`ports: [\"8080:8080\"]`)"
            .to_owned();
    if !listening.is_empty() {
        fix.push_str(", or choose one that listens on a port with `port`: ");
        fix.push_str(&names(&listening));
    }
    fix.push('.');
    if services.iter().any(|s| !s.unresolved_ports.is_empty()) {
        fix.push_str(" Some `ports` entries gave no port: ");
        fix.push_str(GIVE_PORT_VALUES);
        fix.push('.');
        let finding = Finding::warning(CHECK, "stack.no_primary", "stack", fix);
        return (None, vec![finding.with_next(Next::SetPortValues)]);
    }
    (
        None,
        vec![Finding::warning(CHECK, "stack.no_primary", "stack", fix)],
    )
}

/// Why no service takes `port`: the entries whose variables gave no port, when there are some (a
/// value may publish it: `set_port_values`), else the ports the services publish (`pick_port`).
fn not_taken(services: &[&StackService], publishing: &[&StackService], port: u16) -> Finding {
    let unresolved: Vec<&String> = services
        .iter()
        .flat_map(|s| s.unresolved_ports.iter())
        .collect();
    let (fix, next) = if !unresolved.is_empty() {
        let mut entries: Vec<String> = unresolved
            .iter()
            .take(LISTED_MAX)
            .map(|path| format!("`{path}`"))
            .collect();
        if unresolved.len() > LISTED_MAX {
            entries.push(format!("{} more", unresolved.len() - LISTED_MAX));
        }
        (
            format!(
                "No service of the stack publishes or listens on port {port}, and some `ports` \
                 entries gave no port ({}). {GIVE_PORT_VALUES}, or choose another port with \
                 `port`.",
                entries.join(", ")
            ),
            Next::SetPortValues,
        )
    } else if publishing.is_empty() {
        (
            format!(
                "No service of the stack publishes or listens on port {port}: publish it in the \
                 stack file (`ports: [\"{port}:{port}\"]`), or choose a port a service listens \
                 on with `port`."
            ),
            Next::PickPort,
        )
    } else {
        (
            format!(
                "No service of the stack publishes or listens on port {port}: give one it \
                 publishes as `port`: {}.",
                listed(publishing)
            ),
            Next::PickPort,
        )
    };
    Finding::blocker(
        CHECK,
        "stack.port_not_published",
        format!("port {port}"),
        fix,
    )
    .with_next(next)
}

/// The services that publish a port, each with the ports it publishes (`web (8080→3000)`): the
/// first [`LISTED_MAX`] services and ports, then how many more.
fn listed(publishing: &[&StackService]) -> String {
    let mut out: Vec<String> = publishing
        .iter()
        .take(LISTED_MAX)
        .map(|s| {
            let ports: Vec<String> = s
                .ports
                .iter()
                .filter_map(|p| {
                    let published = p.published?;
                    let target = p.target_last.map_or_else(
                        || p.target.to_string(),
                        |last| format!("{}-{last}", p.target),
                    );
                    Some(match p.published_last {
                        Some(last) => format!("{published}-{last}→{target}"),
                        None => format!("{published}→{target}"),
                    })
                })
                .collect();
            let mut shown_ports: Vec<String> = ports.iter().take(LISTED_MAX).cloned().collect();
            if ports.len() > LISTED_MAX {
                shown_ports.push(format!("{} more", ports.len() - LISTED_MAX));
            }
            format!("{} ({})", shown(&s.name), shown_ports.join(", "))
        })
        .collect();
    if publishing.len() > LISTED_MAX {
        out.push(format!("{} more", publishing.len() - LISTED_MAX));
    }
    out.join(", ")
}

/// The names of `services`: the first [`LISTED_MAX`], then how many more.
fn names(services: &[&StackService]) -> String {
    let mut out: Vec<String> = services
        .iter()
        .take(LISTED_MAX)
        .map(|s| shown(&s.name))
        .collect();
    if services.len() > LISTED_MAX {
        out.push(format!("{} more", services.len() - LISTED_MAX));
    }
    out.join(", ")
}

/// A key path of the file as a finding shows it: each segment as a refusal
/// shows the file's text (escaped, at most 64 characters), at most [`SEGMENTS_MAX`] of them, then
/// `…`. A path that starts with its `.` (the rest of a service's) keeps it.
fn shown_keys(path: &str) -> String {
    let (lead, rest) = path
        .strip_prefix('.')
        .map_or(("", path), |rest| (".", rest));
    let segments: Vec<&str> = rest.split('.').collect();
    let mut out: Vec<String> = segments
        .iter()
        .take(SEGMENTS_MAX)
        .map(|segment| shown(segment))
        .collect();
    if segments.len() > SEGMENTS_MAX {
        out.push("…".to_owned());
    }
    format!("{lead}{}", out.join("."))
}

/// A file's path in the repository as a finding shows it: each directory and the name as a
/// refusal shows the file's text.
fn shown_file(path: &str) -> String {
    path.split('/').map(shown).collect::<Vec<_>>().join("/")
}

/// `findings`, at most [`FINDINGS_MAX`] of them and [`FINDINGS_BYTES_MAX`] of their JSON, then one
/// that says how many more. The records of what the file
/// declares and the detection does not keep whole ([`not_kept_whole`], [`RECORDS`]) are kept on
/// top, in their place, and never cut: a deploy's plan blocks on them. Their bytes are reserved
/// apart ([`records_reserve`]).
fn capped(findings: Vec<Finding>) -> Vec<Finding> {
    let total = findings.len();
    let mut listed = Vec::new();
    let (mut counted, mut bytes, mut full) = (0usize, 0usize, false);
    for finding in findings {
        if RECORDS.contains(&finding.code.as_str()) {
            listed.push(finding);
            continue;
        }
        let size = serde_json::to_vec(&finding).map_or(usize::MAX, |json| json.len());
        full = full || counted == FINDINGS_MAX || bytes.saturating_add(size) > FINDINGS_BYTES_MAX;
        if !full {
            bytes += size;
            counted += 1;
            listed.push(finding);
        }
    }
    if listed.len() < total {
        let more = total - listed.len();
        listed.push(unsupported(
            "stack",
            format!(
                "{more} more findings of the stack file are not listed: the first {counted} are, \
                 and every record of what the detection does not keep whole (`stack.*_dropped`)."
            ),
        ));
    }
    listed
}

/// The code of a service's image the file declares and the detection does not keep
/// ([`not_kept_whole`]).
pub(crate) const IMAGE_DROPPED: &str = "stack.image_dropped";
/// The code of a build a service declares and the detection does not keep ([`not_kept_whole`]).
pub(crate) const BUILD_DROPPED: &str = "stack.build_dropped";
/// The code of the mounts a service declares and the detection does not keep
/// ([`not_kept_whole`]).
pub(crate) const MOUNT_DROPPED: &str = "stack.mount_dropped";
/// The code of the `tmpfs` mounts a service declares, which the detection does not keep
/// ([`not_kept_whole`]).
pub(crate) const TMPFS_DROPPED: &str = "stack.tmpfs_dropped";
/// The code of a service's `volumes_from`, which the detection does not keep
/// ([`not_kept_whole`]).
pub(crate) const VOLUMES_FROM_DROPPED: &str = "stack.volumes_from_dropped";
/// The code of a service's `extends`, which the detection does not apply ([`not_kept_whole`]).
pub(crate) const EXTENDS_DROPPED: &str = "stack.extends_dropped";
/// The code of the services the file declares and the detection does not keep
/// ([`not_kept_whole`]).
pub(crate) const SERVICES_DROPPED: &str = "stack.services_dropped";
/// The code of the other Compose files the file includes, whose services the detection does not
/// read ([`not_kept_whole`]).
pub(crate) const INCLUDE_DROPPED: &str = "stack.include_dropped";
/// The code of the values the budget did not keep ([`values_record`]).
pub(crate) const VALUES_DROPPED: &str = "stack.values_dropped";
/// The codes of the records [`capped`] never cuts: six a service can have, then three of the
/// file.
const RECORDS: [&str; 9] = [
    IMAGE_DROPPED,
    BUILD_DROPPED,
    MOUNT_DROPPED,
    TMPFS_DROPPED,
    VOLUMES_FROM_DROPPED,
    EXTENDS_DROPPED,
    SERVICES_DROPPED,
    INCLUDE_DROPPED,
    VALUES_DROPPED,
];

/// What the file declares, before the detection leaves any of it out ([`not_kept_whole`]): how
/// many services, and those that declare an image and those that declare a build.
struct Declared {
    /// How many services the file declares.
    services: usize,
    /// The services that declare an image.
    imaged: BTreeSet<String>,
    /// The services that declare a build.
    built: BTreeSet<String>,
}

impl Declared {
    /// What `services`, as the reader reads them, declare.
    fn of(services: &[StackService]) -> Self {
        let named = |has: fn(&StackService) -> bool| -> BTreeSet<String> {
            services
                .iter()
                .filter(|s| has(s))
                .map(|s| s.name.clone())
                .collect()
        };
        Self {
            services: services.len(),
            imaged: named(|s| s.image.is_some()),
            built: named(|s| s.build.is_some()),
        }
    }
}

/// The services left with neither an image nor a build once every drop is made (the reader's, a
/// text not kept, the budget), each said at its key: a deploy does not run one, nor does Compose
/// when the file declares neither (which moved it after
/// the budget).
fn nothing_to_run(services: &[StackService]) -> Vec<Finding> {
    services
        .iter()
        .filter(|s| !runs(s))
        .map(|s| {
            unsupported(
                format!("services.{}", s.name),
                "The service has neither an `image` nor a `build` that the detection keeps, so a \
                 deploy does not run it (nor does Compose, when the file declares neither): give \
                 it one.",
            )
        })
        .collect()
}

/// What the file declares and the detection does not keep whole, whatever left it out (a name
/// Compose does not read, a path not in the repository, a text not kept, the reader, a cap, the
/// budget; other findings say why): the file's own ([`file_records`]: the services not kept, the
/// files it includes) and each kept service's ([`service_records`]). A deploy reads the stack file
/// whole, so it would run the stack without what is not kept: a warning here, which a deploy's plan
/// blocks on. They are never cut ([`capped`]), within the bytes [`records_reserve`] keeps for them.
fn not_kept_whole(stack: &Stack, declared: &Declared) -> Vec<Finding> {
    let mut said = file_records(
        declared.services.saturating_sub(stack.services.len()),
        declared.services,
        stack.include,
    );
    for service in &stack.services {
        said.extend(service_records(
            service,
            declared.imaged.contains(&service.name),
            declared.built.contains(&service.name),
        ));
    }
    said
}

/// The file's records: `gone` of the `declared` services not kept, as [`SERVICES_DROPPED`] at
/// `services` with how many and never a name; the other Compose files it includes (`include`), as
/// [`INCLUDE_DROPPED`] at `include`.
fn file_records(gone: usize, declared: usize, include: bool) -> Vec<Finding> {
    let mut said = Vec::new();
    if gone > 0 {
        said.push(record(
            SERVICES_DROPPED,
            "services",
            format!(
                "{gone} of the {declared} services the file declares are not kept (other \
                 findings say why): a deploy of what is kept would run the stack without them."
            ),
        ));
    }
    if include {
        said.push(record(
            INCLUDE_DROPPED,
            "include",
            "The file includes other Compose files (`include`), whose services the detection \
             does not read: a deploy of what is kept would run the stack without them.",
        ));
    }
    said
}

/// `service`'s records, at it: its image the file declares (`imaged`) and the detection does not
/// keep, as [`IMAGE_DROPPED`] at its `image`; its build (`built`), as
/// [`BUILD_DROPPED`] at its `build`; mounts, as [`MOUNT_DROPPED`] at its `volumes` with how many;
/// its `tmpfs` mounts, as [`TMPFS_DROPPED`] at its `tmpfs`; its `volumes_from` and its `extends`,
/// as [`VOLUMES_FROM_DROPPED`] and [`EXTENDS_DROPPED`] at the service.
fn service_records(service: &StackService, imaged: bool, built: bool) -> Vec<Finding> {
    let at = format!("services.{}", service.name);
    let mut said = Vec::new();
    if imaged && service.image.is_none() {
        said.push(record(
            IMAGE_DROPPED,
            format!("{at}.image"),
            "The service declares an image that the detection does not keep (another finding \
             says why): a deploy of what is kept cannot run it.",
        ));
    }
    if built && service.build.is_none() {
        said.push(record(
            BUILD_DROPPED,
            format!("{at}.build"),
            "The service declares a build that the detection does not keep (another finding \
             says why): a deploy of what is kept cannot build it.",
        ));
    }
    let gone = service
        .volumes_declared
        .saturating_sub(service.volumes.len());
    if gone > 0 {
        said.push(record(
            MOUNT_DROPPED,
            format!("{at}.volumes"),
            format!(
                "{gone} of the {} mounts the service declares are not kept (other findings say \
                 why): a deploy of what is kept would run the service without them.",
                service.volumes_declared
            ),
        ));
    }
    if service.tmpfs_declared > 0 {
        said.push(record(
            TMPFS_DROPPED,
            format!("{at}.tmpfs"),
            format!(
                "{0} of the {0} `tmpfs` mounts the service declares are not kept: a deploy of \
                 what is kept would run the service without them.",
                service.tmpfs_declared
            ),
        ));
    }
    if service.volumes_from {
        said.push(record(
            VOLUMES_FROM_DROPPED,
            at.clone(),
            "The service mounts other services' volumes (`volumes_from`), which the detection \
             does not keep: a deploy of what is kept would run the service without them.",
        ));
    }
    if service.extends {
        said.push(record(
            EXTENDS_DROPPED,
            at,
            "The service extends another (`extends`), which the detection does not apply: a \
             deploy of what is kept would run the service without what it takes from it.",
        ));
    }
    said
}

/// A record of what the detection does not keep whole: a warning, which a deploy's plan blocks
/// on.
fn record(code: &str, subject: impl Into<String>, fix: impl Into<String>) -> Finding {
    Finding::warning(CHECK, code, subject, fix)
}

/// The most bytes the records take as the detection document writes them (each its JSON and a
/// comma): [`SERVICES_MAX`] services, each with every record a
/// service can have, at its largest (a name of [`NAME_MAX`] bytes, which needs no escape, and the
/// largest counts), and every record of the file, the budget's own ([`values_record`]) with the
/// largest count. [`values_budget`] takes it off [`KEPT_BYTES_MAX`] up front, so the records never
/// take the document past its bound.
fn records_reserve() -> usize {
    fn bytes(records: &[Finding]) -> usize {
        records.iter().map(written).fold(0, usize::saturating_add)
    }
    let largest = StackService {
        name: "n".repeat(NAME_MAX),
        volumes_declared: usize::MAX,
        tmpfs_declared: usize::MAX,
        volumes_from: true,
        extends: true,
        ..StackService::default()
    };
    bytes(&service_records(&largest, true, true))
        .saturating_mul(SERVICES_MAX)
        .saturating_add(bytes(&file_records(usize::MAX, usize::MAX, true)))
        .saturating_add(bytes(&[values_record(KEPT_BYTES_MAX, usize::MAX)]))
}

/// What the reader does not map, or a file not read: a warning, nothing to answer.
fn unsupported(subject: impl Into<String>, fix: impl Into<String>) -> Finding {
    Finding::warning(CHECK, "stack.unsupported", subject, fix)
}

#[cfg(test)]
mod tests;
