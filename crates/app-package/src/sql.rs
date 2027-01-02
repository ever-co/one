//! The SQL of a migration read for what an `expand` one may not do (spec 089 decision 47, S6 §3):
//! a statement that removes, renames or tightens what the release before may still use. Only the
//! words of statements are read: comments, strings, quoted names and dollar-quoted bodies are
//! skipped, so a word inside them is never taken for a statement.

/// A statement that an `expand` migration may not hold, at its line.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Removing {
    /// The line of the statement's first word, from 1.
    pub(crate) line: usize,
    /// What it does, in SQL's own words (`DROP COLUMN`, `RENAME`, `SET NOT NULL`): never a name or
    /// a value of the file.
    pub(crate) what: String,
}

/// A word of a statement: an unquoted word in capitals, or `None` for a quoted name or a value.
struct Word {
    text: Option<String>,
    line: usize,
    /// How many commas outside brackets stand before it in its statement: an `ALTER` makes one
    /// change in each part between them.
    part: usize,
}

/// The index after a block comment that starts at `at`; block comments nest in PostgreSQL.
fn after_block(chars: &[char], mut at: usize) -> usize {
    let mut depth = 0usize;
    while at < chars.len() {
        if chars[at] == '/' && chars.get(at + 1) == Some(&'*') {
            depth += 1;
            at += 2;
        } else if chars[at] == '*' && chars.get(at + 1) == Some(&'/') {
            depth -= 1;
            at += 2;
            if depth == 0 {
                return at;
            }
        } else {
            at += 1;
        }
    }
    at
}

/// The index after a quoted text or name that starts at `at`. A doubled quote stands for itself;
/// a backslash does not escape, as in standard SQL, so a statement after `'a\'` is still read,
/// except in PostgreSQL's `E'…'`.
fn after_quoted(chars: &[char], mut at: usize) -> usize {
    let quote = chars[at];
    let is_word = |c: &char| c.is_alphanumeric() || *c == '_';
    let escapes = quote == '\''
        && matches!(chars[..at], [.., 'e' | 'E'])
        && !chars[..at - 1].last().is_some_and(is_word);
    at += 1;
    while at < chars.len() {
        if escapes && chars[at] == '\\' {
            at += 2;
            continue;
        }
        if chars[at] == quote {
            if chars.get(at + 1) == Some(&quote) {
                at += 2;
                continue;
            }
            return at + 1;
        }
        at += 1;
    }
    at.min(chars.len())
}

/// The index after a dollar-quoted body (`$tag$ … $tag$`) that starts at `at`, or `None` when the
/// `$` starts none (`$1` is a parameter).
fn after_dollar(chars: &[char], at: usize) -> Option<usize> {
    let rest = chars.get(at + 1..)?;
    let end = at
        + 1
        + rest
            .iter()
            .position(|c| !(c.is_alphanumeric() || *c == '_'))?;
    if chars[end] != '$' || chars.get(at + 1).is_some_and(char::is_ascii_digit) {
        return None;
    }
    let tag = &chars[at..=end];
    let body = &chars[end + 1..];
    let close = body
        .windows(tag.len())
        .position(|window| window == tag)
        .map_or(chars.len(), |p| end + 1 + p + tag.len());
    Some(close)
}

/// The statements of `sql`, each as its words.
fn statements(sql: &str) -> Vec<Vec<Word>> {
    let chars: Vec<char> = sql.chars().collect();
    let lines = |from: usize, to: usize| chars[from..to].iter().filter(|c| **c == '\n').count();
    let (mut all, mut words) = (Vec::new(), Vec::new());
    let (mut at, mut line) = (0, 1);
    let (mut part, mut depth) = (0, 0_usize);
    while at < chars.len() {
        let c = chars[at];
        let next = chars.get(at + 1).copied();
        let skipped = match c {
            '-' if next == Some('-') => Some(
                at + chars[at..]
                    .iter()
                    .position(|c| *c == '\n')
                    .unwrap_or(chars.len() - at),
            ),
            '/' if next == Some('*') => Some(after_block(&chars, at)),
            '\'' | '"' | '`' => {
                words.push(Word {
                    text: None,
                    line,
                    part,
                });
                Some(after_quoted(&chars, at))
            }
            '$' => after_dollar(&chars, at).inspect(|_| {
                words.push(Word {
                    text: None,
                    line,
                    part,
                });
            }),
            _ => None,
        };
        if let Some(after) = skipped {
            line += lines(at, after);
            at = after;
            continue;
        }
        if c == '\n' {
            line += 1;
        } else if c == ';' {
            if !words.is_empty() {
                all.push(std::mem::take(&mut words));
            }
            (part, depth) = (0, 0);
        } else if matches!(c, '(' | '[') {
            depth += 1;
        } else if matches!(c, ')' | ']') {
            depth = depth.saturating_sub(1);
        } else if c == ',' && depth == 0 {
            part += 1;
        } else if c.is_alphanumeric() || c == '_' {
            let start = at;
            while at + 1 < chars.len() && (chars[at + 1].is_alphanumeric() || chars[at + 1] == '_')
            {
                at += 1;
            }
            let word: String = chars[start..=at].iter().collect();
            words.push(Word {
                text: Some(word.to_uppercase()),
                line,
                part,
            });
        }
        at += 1;
    }
    if !words.is_empty() {
        all.push(words);
    }
    all
}

fn is(word: Option<&Word>, text: &str) -> bool {
    word.and_then(|w| w.text.as_deref()) == Some(text)
}

/// Whether `words` hold `run` as consecutive words anywhere.
fn holds(words: &[Word], run: &[&str]) -> bool {
    words.windows(run.len()).any(|window| {
        window
            .iter()
            .zip(run)
            .all(|(word, text)| word.text.as_deref() == Some(*text))
    })
}

/// What one statement does that an `expand` migration may not, if anything.
fn judged(words: &[Word]) -> Option<String> {
    let first = words.first()?.text.as_deref()?;
    let second = words.get(1).and_then(|w| w.text.as_deref());
    match first {
        "DROP" => Some(
            format!("DROP {}", second.unwrap_or_default())
                .trim_end()
                .to_owned(),
        ),
        "TRUNCATE" => Some("TRUNCATE".to_owned()),
        "RENAME" => Some("RENAME".to_owned()),
        "CREATE" if second == Some("UNIQUE") => Some("CREATE UNIQUE INDEX".to_owned()),
        "ALTER" => altered(words),
        _ => None,
    }
}

/// What an `ALTER` statement does that an `expand` migration may not.
fn altered(words: &[Word]) -> Option<String> {
    let enum_type = is(words.get(1), "TYPE");
    // `TYPE` changes a column's type only in `ALTER [COLUMN] c [SET DATA] TYPE`, not as a name.
    let alters_column = words
        .iter()
        .skip(1)
        .any(|w| w.text.as_deref() == Some("ALTER"));
    for (at, word) in words.iter().enumerate() {
        let next = words.get(at + 1);
        match word.text.as_deref() {
            // `DROP NOT NULL` loosens; every other `DROP` takes something away.
            Some("DROP") if !is(next, "NOT") => {
                let what = next.and_then(|w| w.text.as_deref()).unwrap_or_default();
                return Some(format!("DROP {what}").trim_end().to_owned());
            }
            Some("RENAME") => return Some("RENAME".to_owned()),
            Some("TYPE") if !enum_type && alters_column => {
                return Some("a change of type".to_owned());
            }
            Some("MODIFY" | "CHANGE") if !enum_type => return Some("MODIFY".to_owned()),
            Some("ADD")
                if !enum_type
                    && next.is_some_and(|w| {
                        matches!(
                            w.text.as_deref(),
                            Some(
                                "CONSTRAINT"
                                    | "UNIQUE"
                                    | "PRIMARY"
                                    | "FOREIGN"
                                    | "CHECK"
                                    | "EXCLUDE"
                            )
                        )
                    }) =>
            {
                return Some("a new constraint".to_owned());
            }
            _ => {}
        }
    }
    if enum_type {
        return None;
    }
    if holds(words, &["SET", "NOT", "NULL"]) {
        return Some("SET NOT NULL".to_owned());
    }
    // Each change on its own: a default of another column is not this one's.
    words
        .chunk_by(|a, b| a.part == b.part)
        .any(|change| {
            holds(change, &["ADD"])
                && holds(change, &["NOT", "NULL"])
                && !holds(change, &["DEFAULT"])
        })
        .then(|| "a new NOT NULL column without a default".to_owned())
}

/// The first statement of `sql` that an `expand` migration may not hold.
pub(crate) fn removing(sql: &str) -> Option<Removing> {
    statements(sql).iter().find_map(|words| {
        judged(words).map(|what| Removing {
            line: words.first().map_or(1, |w| w.line),
            what,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::removing;

    fn what(sql: &str) -> Option<(usize, String)> {
        removing(sql).map(|found| (found.line, found.what))
    }

    #[test]
    fn statements_that_remove_rename_or_tighten_are_found_at_their_line() {
        let found = |sql: &str, line: usize, text: &str| {
            assert_eq!(what(sql), Some((line, text.to_owned())), "{sql}");
        };
        found("ALTER TABLE notes DROP COLUMN body;", 1, "DROP COLUMN");
        found("CREATE TABLE a (b int);\n\nDROP TABLE a;", 3, "DROP TABLE");
        found("drop index if exists a_b;", 1, "DROP INDEX");
        found("ALTER TABLE a RENAME COLUMN b TO c;", 1, "RENAME");
        found("ALTER TABLE a RENAME TO b;", 1, "RENAME");
        found("RENAME TABLE a TO b;", 1, "RENAME");
        found("TRUNCATE a;", 1, "TRUNCATE");
        found(
            "ALTER TABLE a ALTER COLUMN b SET NOT NULL;",
            1,
            "SET NOT NULL",
        );
        found(
            "ALTER TABLE a ALTER COLUMN b TYPE bigint;",
            1,
            "a change of type",
        );
        found(
            "ALTER TABLE a ALTER b SET DATA TYPE text;",
            1,
            "a change of type",
        );
        found("ALTER TABLE a MODIFY b bigint NOT NULL;", 1, "MODIFY");
        found(
            "ALTER TABLE a ADD CONSTRAINT u UNIQUE (b);",
            1,
            "a new constraint",
        );
        found(
            "ALTER TABLE a ADD COLUMN c int NOT NULL;",
            1,
            "a new NOT NULL column without a default",
        );
        found(
            "CREATE UNIQUE INDEX a_b ON a (b);",
            1,
            "CREATE UNIQUE INDEX",
        );
        found("ALTER TYPE mood RENAME VALUE 'sad' TO 'blue';", 1, "RENAME");
        // The default of another column, or of another change, is not this column's.
        let no_default = "a new NOT NULL column without a default";
        found(
            "ALTER TABLE a ADD COLUMN b int DEFAULT 0, ADD COLUMN c int NOT NULL;",
            1,
            no_default,
        );
        found(
            "ALTER TABLE a ADD c numeric(10, 2) NOT NULL, ALTER COLUMN b SET DEFAULT 1;",
            1,
            no_default,
        );
    }

    #[test]
    fn what_only_adds_or_loosens_is_an_expand_migration() {
        for sql in [
            "CREATE TABLE a (b int NOT NULL);",
            "ALTER TABLE a ADD COLUMN c int;",
            "ALTER TABLE a ADD COLUMN type text;",
            "ALTER TABLE a ADD COLUMN c int NOT NULL DEFAULT 0;",
            "ALTER TABLE a ADD COLUMN c numeric(10, 2) NOT NULL DEFAULT 0;",
            "ALTER TABLE a ADD c int[] NOT NULL DEFAULT ARRAY[1, 2], ADD d text;",
            "ALTER TABLE a ALTER COLUMN b DROP NOT NULL;",
            "ALTER TABLE a ADD COLUMN c int, ALTER COLUMN b DROP NOT NULL;",
            "CREATE INDEX a_b ON a (b);",
            "ALTER TYPE mood ADD VALUE 'calm';",
            "INSERT INTO a VALUES (1); UPDATE a SET b = 2; DELETE FROM a WHERE b = 3;",
            "SELECT 1;",
            "",
        ] {
            assert_eq!(what(sql), None, "{sql}");
        }
    }

    #[test]
    fn words_in_comments_strings_quoted_names_and_bodies_are_not_statements() {
        for sql in [
            "-- DROP TABLE a;\nSELECT 1;",
            "/* DROP TABLE a; /* nested */ still DROP */ SELECT 1;",
            "INSERT INTO a VALUES ('DROP TABLE a; it''s text');",
            "INSERT INTO \"drop\" VALUES (1);",
            "CREATE FUNCTION f() RETURNS void AS $body$ DROP TABLE a; $body$ LANGUAGE sql;",
            "CREATE FUNCTION f() RETURNS void AS $$ TRUNCATE a; $$ LANGUAGE sql;",
        ] {
            assert_eq!(what(sql), None, "{sql}");
        }
        // Lines inside what is skipped still count.
        assert_eq!(
            what("/* one\ntwo */\n'x\ny';\nDROP TABLE a;"),
            Some((5, "DROP TABLE".to_owned()))
        );
        // A backslash escapes nothing in standard SQL: the statement after the text is read.
        assert_eq!(
            what("SELECT $1, 'a\\'; DROP TABLE b; --'"),
            Some((1, "DROP TABLE".to_owned()))
        );
        // It does in a text after a lone `E`: the text goes on after `\'`.
        for sql in [
            "INSERT INTO a VALUES (E'it\\'s; DROP TABLE b;');",
            "INSERT INTO a VALUES (e'\\\\\\'; DROP TABLE b; --');",
        ] {
            assert_eq!(what(sql), None, "{sql}");
        }
        for sql in [
            "SELECT E'a\\'b'; DROP TABLE c;",
            "SELECT E'a\\\\'; DROP TABLE c; --'",
            "SELECT date'a\\'; DROP TABLE c; --'",
        ] {
            assert_eq!(what(sql), Some((1, "DROP TABLE".to_owned())), "{sql}");
        }
    }
}
