//! Unit tests of the reader: places in bytes, the two readings, fixes as text changes, the cap on
//! issues and the export.

use super::*;
use std::io::Write as _;

const V2: &str = "kind: app\nname: notes\nspec:\n  appSpecVersion: 2\n";

fn codes(read: &Read) -> Vec<(&'static str, &str)> {
    read.issues
        .iter()
        .map(|issue| (issue.code.as_str(), issue.path.as_str()))
        .collect()
}

#[test]
fn places_are_bytes_though_the_parser_counts_characters() {
    let text = "\u{feff}kind: app\nname: grüße😀\nspec:\n  appSpecVersion: 2\n  x-ä: \"é\"\n  runtim: {}\n";
    let read = read(text);
    let issue = read
        .issues
        .iter()
        .find(|issue| issue.path == "/spec/runtim")
        .unwrap();
    assert_eq!(&text[issue.offset..issue.offset + 6], "runtim");
    assert_eq!((issue.line, issue.column), (6, 3));
    let tree = text::step(text).unwrap();
    let spot = *tree.spots.get("/spec/x-ä").unwrap();
    assert!(text[spot.start..].starts_with("\"é\""));
    assert!(text[spot.key.unwrap().0..].starts_with("x-ä:"));
}

#[test]
fn version_1_keeps_todays_reading() {
    let text = "kind: app\nname: n\nspec:\n  x-n: Null\n  x-t: !!str 1\n";
    let tree = text::step(text).unwrap();
    assert_eq!(tree.reading, text::Reading::Today);
    assert_eq!(tree.value["spec"]["x-n"], "Null");
    assert_eq!(tree.value["spec"]["x-t"], "1");
    let anchored = read("kind: app\nname: &n n\nspec:\n  x-n: *n\n");
    assert_eq!(codes(&anchored), [("yaml_alias_limit", "/name")]);
    // The same in version 2 is read, by S1 §1.
    let strict = read(&format!("{V2}  x-n: Null\n  x-a: &a 1\n  x-b: *a\n"));
    assert_eq!(
        strict.value.unwrap()["spec"],
        serde_json::json!({ "appSpecVersion": 2, "x-n": null, "x-a": 1, "x-b": 1 })
    );
}

#[test]
fn a_newer_version_is_read_but_not_in_force() {
    let read = read("kind: app\nname: n\nspec:\n  appSpecVersion: 3\n  x-v: 1\n");
    assert_eq!(read.version, Some(3));
    assert!(read.value.is_some());
    assert!(codes(&read).contains(&("newer_version_not_effective", "/spec/appSpecVersion")));
    assert!(!read.is_clean());
}

#[test]
fn a_version_2_field_in_version_1_gets_the_version_written() {
    let text = "kind: app\nname: notes\nspec:\n  runtime:\n    form: container\n# the end\n";
    let first = read(text);
    let issue = first
        .issues
        .iter()
        .find(|issue| issue.code.as_str() == "needs_spec_version_2")
        .unwrap();
    let fix = issue.fix.as_ref().expect("a text change");
    let fixed = fix.apply(text);
    assert_eq!(
        fixed,
        "kind: app\nname: notes\nspec:\n  runtime:\n    form: container\n  appSpecVersion: 2\n# the end\n"
    );
    assert!(
        read(&fixed)
            .issues
            .iter()
            .all(|issue| issue.code.as_str() != "needs_spec_version_2")
    );
    // A flow block gets the key before its brace, and a value in place keeps its quotes.
    let flow = read("kind: app\nname: notes\nspec: { runtime: { form: container } }\n");
    let issue = flow
        .issues
        .iter()
        .find(|issue| issue.code.as_str() == "needs_spec_version_2")
        .unwrap();
    assert!(
        issue
            .fix
            .as_ref()
            .unwrap()
            .apply("kind: app\nname: notes\nspec: { runtime: { form: container } }\n")
            .contains("appSpecVersion: 2")
    );
}

#[test]
fn an_unknown_key_is_renamed_where_it_is_written() {
    let text = format!("{V2}  runtim:\n    form: container # a comment\n");
    let read = read(&text);
    let issue = read
        .issues
        .iter()
        .find(|issue| issue.path == "/spec/runtim")
        .unwrap();
    assert_eq!(issue.code.as_str(), "unknown_field");
    let fixed = issue.fix.as_ref().unwrap().apply(&text);
    assert_eq!(
        fixed,
        format!("{V2}  runtime:\n    form: container # a comment\n")
    );
}

#[test]
fn at_most_200_issues_are_reported() {
    let wrong: Vec<String> = (0..201).map(|at| format!("  wrong{at}: 1")).collect();
    let text = format!("{V2}{}\n", wrong.join("\n"));
    let read = read(&text);
    assert_eq!(read.issues.len(), ISSUES_MAX);
    assert!(read.issues.iter().all(|issue| issue.line > 3));
}

#[test]
fn the_limits_refuse_with_their_own_codes() {
    let too_large = format!("{V2}  x-v: \"{}\"\n", "a".repeat(ever_one_yaml::BYTES_MAX));
    assert_eq!(codes(&read(&too_large)), [("file_too_large", "")]);
    let mut aliases = format!("{V2}  x-a: &a 1\n  x-l: [");
    aliases.push_str(&vec!["*a"; 101].join(", "));
    aliases.push_str("]\n");
    assert_eq!(
        codes(&read(&aliases)),
        [("yaml_alias_limit", "/spec/x-l/100")]
    );
    let deep = format!("{V2}  x-v: {}{}\n", "[".repeat(130), "]".repeat(130));
    assert_eq!(read(&deep).issues[0].code.as_str(), "out_of_range");
}

#[test]
fn the_export_is_canonical() {
    let read = read(&format!(
        "{V2}  x-b: 0.5\n  x-a: [1e-7, \"\\ud83d\\ude00\"]\n"
    ));
    assert_eq!(
        export(&read),
        r#"{"issues":[],"read":{"kind":"app","name":"notes","spec":{"appSpecVersion":2,"x-a":[1e-7,"😀"],"x-b":0.5}}}"#
    );
    assert_eq!(
        export(&super::read("kind: app\nx: [\n")),
        r#"{"refused":{"code":"yaml_syntax","path":""}}"#
    );
}

#[test]
fn every_one_code_is_distinct_from_the_shared_ones() {
    let shared: Vec<&str> = ever_app_spec::app_rules()
        .iter()
        .map(|rule| rule.code.as_str())
        .collect();
    for code in OneCode::ALL {
        assert!(
            !shared.contains(&code.as_str()),
            "{} is a shared code",
            code.as_str()
        );
    }
}

/// Reads that are timed run one at a time, so that none is slowed by another of this process.
pub(crate) static TIMED: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Reads `text` within more than five times the slowest such read seen on a loaded machine: 1 s
/// optimised (slowest 177 ms), 5 s unoptimised (slowest about 1 s). The time is written to the
/// process's own stderr, which the test harness does not hold back, so every run shows the room.
fn read_in_time(what: &str, text: &str) -> Read {
    let _alone = TIMED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let bound = std::time::Duration::from_secs(if cfg!(debug_assertions) { 5 } else { 1 });
    let started = std::time::Instant::now();
    let read = read(text);
    let took = started.elapsed();
    let _ = writeln!(
        std::io::stderr(),
        "{what}: read in {took:?} (bound {bound:?})"
    );
    assert!(took < bound, "{what} took {took:?}");
    read
}

/// Version 2 has the limits of S1 alone: a text that Ever Works reads, Ever One reads too.
#[test]
fn version_2_has_only_the_limits_of_its_contract() {
    let head = format!("{V2}  x-l: [");
    let items = (ever_one_yaml::BYTES_MAX - head.len() - "1]\n".len()) / 5;
    let text = format!("{head}{}1]\n", "7777,".repeat(items));
    assert!(text.len() == ever_one_yaml::BYTES_MAX && items > 50_000);
    let read = read_in_time("256 KiB of version 2", &text);
    let value = read.value.expect("read");
    assert_eq!(
        value["spec"]["x-l"].as_array().map(Vec::len),
        Some(items + 1)
    );
    // Version 1 keeps every limit of `ever_one_yaml`, and its sentence.
    let today = super::read(&text.replace("appSpecVersion: 2", "appSpecVersion: 1"));
    assert_eq!(codes(&today), [("file_too_large", "")]);
    let said = ever_one_yaml::Refused::TooManyNodes;
    assert_eq!(today.issues[0].message, format!("The file {said}."));
}

/// Nested anchors keep no copies: each alias reads its value where it stands.
#[test]
fn nested_anchors_copy_nothing_until_an_alias_asks() {
    let open = (0..120)
        .map(|at| format!("&a{at} ["))
        .collect::<Vec<_>>()
        .concat();
    let numbers = vec!["1"; 20_000].join(",");
    let text = format!(
        "{V2}  x-n: {open}{numbers}{}\n  x-b: *a119\n",
        "]".repeat(120)
    );
    let read = read_in_time("120 nested anchors", &text);
    assert_eq!(codes(&read), [("yaml_alias_limit", "/spec/x-b")]);
    let small =
        format!("{V2}  x-n: &a [&b [1, 2], {{c: &c 3}}]\n  x-b: *b\n  x-a: *a\n  x-c: *c\n");
    let value = super::read(&small).value.expect("read");
    assert_eq!(value["spec"]["x-b"], serde_json::json!([1, 2]));
    assert_eq!(value["spec"]["x-a"], serde_json::json!([[1, 2], {"c": 3}]));
    assert_eq!(value["spec"]["x-c"], 3);
}

/// S1 §1: the whole text first, then the places in the order of the text.
#[test]
fn a_broken_syntax_anywhere_comes_before_every_place() {
    let deep = format!("{}{}", "[".repeat(129), "]".repeat(129));
    let block_deep = (0..130)
        .map(|level| format!("{}- \n", "  ".repeat(level + 1)))
        .collect::<Vec<_>>()
        .concat();
    for (text, path) in [
        (
            format!("{V2}  x-d: {deep}\n"),
            "/spec/x-d".to_owned() + &"/0".repeat(126),
        ),
        (format!("{V2}  x-a: *nothing\n"), "/spec/x-a".to_owned()),
        (format!("{V2}  x-a: 1\n  x-a: 2\n"), "/spec/x-a".to_owned()),
    ] {
        let alone = read(&text);
        assert_eq!(alone.issues[0].path, path, "{text}");
        let broken = read(&format!("{text}  x-z: [1,\n"));
        assert_eq!(codes(&broken), [("yaml_syntax", "")], "{text}");
    }
    let block = format!("{V2}  x-d:\n{block_deep}");
    assert_eq!(read(&block).issues[0].code.as_str(), "out_of_range");
    assert_eq!(
        codes(&read(&format!("{block}x: [\n"))),
        [("yaml_syntax", "")]
    );
}

/// A flow nested past the 256 levels at which `yaml-rust2` stops on its own is YAML: the answer is
/// the place on level 129, unless a syntax is broken before the stop. A stop that is no place of
/// S1 (an escape that YAML does not have, text that is no YAML) is the whole text, `""`.
#[test]
fn a_stopped_scan_is_the_whole_text_unless_it_is_a_place() {
    let deep = |levels: usize| format!("{}{}", "[".repeat(levels), "]".repeat(levels));
    let level_129 = "/spec/x-d".to_owned() + &"/0".repeat(126);
    for levels in [200, 255, 256, 300, 1_000] {
        let read = read(&format!("{V2}  x-d: {}\n", deep(levels)));
        assert_eq!(
            codes(&read),
            [("out_of_range", level_129.as_str())],
            "{levels}"
        );
    }
    let mixed = read(&format!("{V2}  x-d: [1, {{a: {}}}]\n", deep(300)));
    let in_mapping = "/spec/x-d/1/a".to_owned() + &"/0".repeat(124);
    assert_eq!(codes(&mixed), [("out_of_range", in_mapping.as_str())]);
    let broken_before = read(&format!("{V2}  x-d: [[1, , 2], {}]\n", deep(300)));
    assert_eq!(codes(&broken_before), [("yaml_syntax", "")]);
    let twice_before = read(&format!("{V2}  x-d: [{{a: 1, a: 2}}, {}]\n", deep(300)));
    assert_eq!(codes(&twice_before), [("duplicate_key", "/spec/x-d/0/a")]);
    let unknown_escape = read(&format!("{V2}  x-v: \"\\q\"\n"));
    assert_eq!(codes(&unknown_escape), [("yaml_syntax", "")]);
}

/// Version 1 refuses as today: the limits of the whole file first, its sentences, and for an anchor
/// only the hint added.
#[test]
fn version_1_refuses_as_today() {
    let anchored = read("kind: app\nname: &n n\nspec:\n  x-n: *n\n");
    let said = ever_one_yaml::Refused::Anchors;
    let hint = "Version 2 of the format reads them: write `appSpecVersion: 2` to use them.";
    assert_eq!(
        anchored.issues[0].message,
        format!("The file {said}. {hint}")
    );
    let twice = read("kind: app\nname: n\nspec:\n  x-a: 1\n  x-a: 2\n");
    assert_eq!(codes(&twice), [("duplicate_key", "/spec/x-a")]);
    let said = ever_one_yaml::Refused::twice(Some("x-a"));
    assert_eq!(twice.issues[0].message, format!("The file {said}."));
    // `load` reads the whole file before it builds, so a later syntax error comes first.
    let both = "kind: app\nname: n\nspec:\n  x-a: 1\n  x-a: 2\n  x-z: [1,\n";
    assert!(matches!(
        ever_one_yaml::load(both),
        Err(ever_one_yaml::Refused::Syntax(_))
    ));
    assert_eq!(codes(&read(both)), [("yaml_syntax", "")]);
}

/// A-H68-4: a document of version 1 reads as `ever_one_yaml::load` reads it.
#[test]
fn version_1_reads_as_load_does() {
    fn json_of(yaml: &ever_one_yaml::Yaml) -> Option<Value> {
        use ever_one_yaml::Yaml;
        Some(match yaml {
            Yaml::Null => Value::Null,
            Yaml::Boolean(b) => Value::Bool(*b),
            Yaml::Integer(i) => Value::from(*i),
            Yaml::Real(_) => Value::Number(serde_json::Number::from_f64(yaml.as_f64()?)?),
            Yaml::String(text) => Value::String(text.clone()),
            Yaml::Array(items) => Value::Array(items.iter().map(json_of).collect::<Option<_>>()?),
            Yaml::Hash(entries) => Value::Object(
                entries
                    .iter()
                    .map(|(key, value)| Some((key.as_str()?.to_owned(), json_of(value)?)))
                    .collect::<Option<_>>()?,
            ),
            _ => return None,
        })
    }
    for text in [
        "kind: app\nname: notes\nspec:\n  appSpecVersion: 1\n",
        "kind: app\nname: n\nspec:\n  x-a: Null\n  x-b: ~\n  x-c: yes\n  x-d: 0x1F\n  x-e: 0o17\n  x-f: .5\n  x-g: 1e3\n",
        "kind: app\nname: n\nspec:\n  x-a: !!str 12\n  x-b: '1'\n  x-c: \"\\u00e9\"\n  x-d: |\n    two\n    lines\n  x-e: >-\n    folded\n    text\n",
        "kind: app\nname: n\nspec: {x-a: [1, 2.5, -3, true, FALSE, null], x-b: {}, x-c: [], x-d: }\n",
        "%YAML 1.1\n---\nkind: app\nname: n\nspec:\r\n  x-a: 1\r\n",
    ] {
        let loaded = ever_one_yaml::load(text).unwrap().unwrap();
        let read = read(text);
        assert_eq!(read.reading, Some(text::Reading::Today), "{text}");
        assert_eq!(read.value, json_of(&loaded), "{text}");
    }
    for refused in ["a: 1\na: 2\n", "a: &x 1\nb: *x\n"] {
        assert!(ever_one_yaml::load(refused).is_err());
        assert!(read(refused).value.is_none());
    }
}

/// A-H68-3: each of these is refused quickly with its own code: within the spec's 100 ms in an
/// optimised build. An unoptimised one (tests by default) gets 500 ms, a guard against gross
/// slowness only, since its slowest case leaves too little room under 100 ms on a loaded machine.
/// What the reader loads on first use (the shared rules, the schema) is loaded once before, as a
/// running server has long done before a push, and each case counts the fastest of three reads,
/// so a moment's load on a shared test machine is not taken for slowness (CI measured 825 ms for
/// the first, cold read).
#[test]
fn the_limits_answer_quickly() {
    let bound = if cfg!(debug_assertions) { 500 } else { 100 };
    let wrong: Vec<String> = (0..201).map(|at| format!("  wrong{at}: 1")).collect();
    let deep = format!(
        "{V2}  x-deep: {}{{}}{}\n",
        "{a: ".repeat(12),
        "}".repeat(12)
    );
    let aliases = format!("{V2}  x-a: &a 1\n  x-l: [{}]\n", vec!["*a"; 101].join(", "));
    let filler = "a".repeat(ever_one_yaml::BYTES_MAX + 1 - V2.len() - "  x-v: \"\"\n".len());
    let large = format!("{V2}  x-v: \"{filler}\"\n");
    assert_eq!(large.len(), ever_one_yaml::BYTES_MAX + 1);
    assert!(!read(&format!("{V2}  runtim: {{}}\n")).is_clean());
    for (text, code) in [
        (format!("{V2}{}\n", wrong.join("\n")), "unknown_field"),
        (large, "file_too_large"),
        (deep, "out_of_range"),
        (aliases, "yaml_alias_limit"),
    ] {
        let mut took = std::time::Duration::MAX;
        let mut answer = None;
        for _ in 0..3 {
            let alone = TIMED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let started = std::time::Instant::now();
            let now = read(&text);
            took = took.min(started.elapsed());
            drop(alone);
            answer = Some(now);
        }
        let read = answer.expect("read three times");
        let _ = writeln!(
            std::io::stderr(),
            "A-H68-3 {code}: answered in {took:?} (bound {bound} ms)"
        );
        assert!(took.as_millis() < bound, "{code} took {took:?}");
        assert!(!read.is_clean());
        let issue = &read.issues[0];
        assert_eq!(issue.code.as_str(), code);
        assert!(issue.line > 0 && issue.column > 0);
        if code == "unknown_field" {
            assert_eq!(read.issues.len(), ISSUES_MAX);
        }
    }
    let hinted = read(&format!("{V2}  runtim: {{}}\n"));
    let closest = hinted.issues[0].params.get("closest");
    assert!(matches!(closest, Some(AppParam::Text(name)) if name == "runtime"));
    assert_eq!((hinted.issues[0].line, hinted.issues[0].column), (5, 3));
}

#[test]
fn a_value_is_written_over_in_place() {
    let text = "kind: app\nname: n\nspec:\n  dependencies:\n    postgres:\n      version: 17 # pinned\n    redis: { version: 7 }\n";
    let read = read(text);
    let fixed: Vec<String> = read
        .issues
        .iter()
        .filter(|issue| issue.code.as_str() == "invalid_enum")
        .map(|issue| issue.fix.as_ref().unwrap().apply(text))
        .collect();
    assert_eq!(fixed.len(), 2);
    assert!(
        fixed[0].contains("      version: \"17\" # pinned\n"),
        "{}",
        fixed[0]
    );
    assert!(
        fixed[1].contains("    redis: { version: \"7\" }\n"),
        "{}",
        fixed[1]
    );
}

#[test]
fn bytes_that_are_not_utf8_are_refused_at_the_first_one() {
    let mut bytes = b"kind: app\nname: sh\xc3\xa9".to_vec();
    bytes.extend_from_slice(b"\xff\xfeop\n");
    let refused = read_bytes(&bytes);
    assert!(refused.value.is_none());
    assert_eq!(codes(&refused), [("yaml_syntax", "")]);
    let issue = &refused.issues[0];
    assert_eq!((issue.line, issue.column, issue.offset), (2, 10, 20));
    assert!(
        issue
            .message
            .ends_with("The text holds a byte that is not UTF-8."),
        "{}",
        issue.message
    );
    assert_eq!(refused.hash, hex::encode(Sha256::digest(&bytes)));

    // Text that is UTF-8 is read as `read` reads it.
    let text = read_bytes(V2.as_bytes());
    assert!(text.is_clean());
    assert_eq!(text.hash, read(V2).hash);
}

/// A key in plain text is an error wherever the document says what a process or a build gets, and
/// the value is never repeated. The same text elsewhere, and a plain value, are none.
#[test]
fn a_value_that_looks_like_a_secret_is_an_error_in_a_setting() {
    let key = ["sk", "live", &"a1B2c3D4".repeat(3)].join("_");
    for (rest, code, path) in [
        (
            format!("  env:\n    - name: REGION\n      value: {key}\n"),
            "secret_in_document",
            "/spec/env/0/value",
        ),
        (
            format!(
                "  env:\n    - name: REGION\n      prompt:\n        label: Region\n        example: {key}\n"
            ),
            "prompt_example_secret",
            "/spec/env/0/prompt/example",
        ),
        (
            format!("  build:\n    args:\n      - name: REGION\n        value: {key}\n"),
            "literal_secret_in_build_args",
            "/spec/build/args/0/value",
        ),
    ] {
        let read = read(&format!("{V2}{rest}"));
        let found = read.issues.iter().find(|issue| issue.code.as_str() == code);
        let found = found.unwrap_or_else(|| panic!("{code}: {:?}", codes(&read)));
        assert_eq!(
            (found.path.as_str(), found.level),
            (path, AppIssueLevel::Error)
        );
        let told = serde_json::to_string(&read.issues).unwrap();
        assert!(!told.contains("a1B2"), "never the value: {told}");
    }
    let plain = read(&format!(
        "{V2}  env:\n    - name: REGION\n      value: eu-central-1\n  x-note: {key}\n"
    ));
    assert!(plain.is_clean(), "{:?}", codes(&plain));
}
