//! `secrets_mode: rewrite` (decision 7): every `RUN` of a Dockerfile gets every build secret mounted
//! as an environment variable of its own name (`--mount=type=secret,id=<NAME>,env=<NAME>`), so a
//! Dockerfile that reads `$NAME` works unchanged and the value is never a build argument or a file
//! of the context.
//!
//! The Dockerfile is read the way `BuildKit` reads it: parser directives (`# escape=`), comments and
//! blank lines, instructions continued by the escape character (comments inside them included), and
//! here-documents (`RUN <<EOF` … `EOF`), whose lines are never instructions. Only the first line of
//! a `RUN` changes; a secret the instruction already mounts (`id=<NAME>`) is not mounted twice.

/// `dockerfile` with every `RUN` mounting `secrets` (names), or unchanged without secrets.
#[must_use]
pub fn rewrite(dockerfile: &str, secrets: &[&str]) -> String {
    if secrets.is_empty() {
        return dockerfile.to_owned();
    }
    let lines: Vec<&str> = dockerfile.split_inclusive('\n').collect();
    let escape = escape_of(&lines);
    let mut out = String::with_capacity(dockerfile.len() + 256);
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if blank_or_comment(line) {
            out.push_str(line);
            i += 1;
            continue;
        }
        // One instruction: this line and the lines it continues to (a comment or a blank line
        // inside it keeps it going).
        let start = i;
        let mut end = i;
        let mut open = continues(line, escape);
        while open && end + 1 < lines.len() {
            end += 1;
            if !blank_or_comment(lines[end]) {
                open = continues(lines[end], escape);
            }
        }
        let instruction = &lines[start..=end];
        let keyword = keyword(instruction[0]);
        if keyword.eq_ignore_ascii_case("run") {
            let text: String = instruction.concat();
            let missing: Vec<&str> = secrets
                .iter()
                .copied()
                .filter(|name| !mounts(&text, name))
                .collect();
            out.push_str(&with_mounts(instruction[0], &missing));
            for rest in &instruction[1..] {
                out.push_str(rest);
            }
        } else {
            for part in instruction {
                out.push_str(part);
            }
        }
        i = end + 1;
        // The here-documents the instruction opened follow it, in order.
        if matches!(
            keyword.to_ascii_lowercase().as_str(),
            "run" | "copy" | "add"
        ) {
            for (word, strip_tabs) in heredocs(&instruction.concat()) {
                while i < lines.len() {
                    let body = lines[i];
                    out.push_str(body);
                    i += 1;
                    let trimmed = body.trim_end_matches(['\n', '\r']);
                    let trimmed = if strip_tabs {
                        trimmed.trim_start_matches('\t')
                    } else {
                        trimmed
                    };
                    if trimmed == word {
                        break;
                    }
                }
            }
        }
    }
    out
}

/// The escape character: `\`, or what a leading `# escape=` directive names.
fn escape_of(lines: &[&str]) -> char {
    for line in lines {
        let text = line.trim();
        let Some(directive) = text.strip_prefix('#') else {
            // Directives are only at the very top.
            return '\\';
        };
        let Some((key, value)) = directive.split_once('=') else {
            return '\\';
        };
        let key = key.trim().to_ascii_lowercase();
        if key == "escape" {
            return if value.trim() == "`" { '`' } else { '\\' };
        }
        if key != "syntax" && key != "check" {
            return '\\';
        }
    }
    '\\'
}

fn blank_or_comment(line: &str) -> bool {
    let text = line.trim();
    text.is_empty() || text.starts_with('#')
}

/// Whether `line` ends with the escape character (the instruction goes on).
fn continues(line: &str, escape: char) -> bool {
    line.trim_end().ends_with(escape)
}

fn keyword(line: &str) -> &str {
    line.trim_start()
        .split(|c: char| c.is_whitespace())
        .next()
        .unwrap_or_default()
}

/// Whether the instruction already mounts the secret `name`.
fn mounts(text: &str, name: &str) -> bool {
    let needle = format!("id={name}");
    text.match_indices(&needle).any(|(at, _)| {
        let after = text[at + needle.len()..].chars().next();
        after.is_none_or(|c| c == ',' || c.is_whitespace() || c == '"' || c == '\'')
    })
}

/// The first line of a `RUN` with the mounts after its keyword.
fn with_mounts(line: &str, secrets: &[&str]) -> String {
    if secrets.is_empty() {
        return line.to_owned();
    }
    let indent = line.len() - line.trim_start().len();
    let (lead, rest) = line.split_at(indent);
    let word = keyword(rest);
    let after = &rest[word.len()..];
    let mounts: Vec<String> = secrets
        .iter()
        .map(|name| format!("--mount=type=secret,id={name},env={name}"))
        .collect();
    let after = after.trim_start_matches([' ', '\t']);
    format!("{lead}{word} {} {after}", mounts.join(" "))
}

/// The here-documents an instruction opens: `<<WORD`, `<<-WORD` (leading tabs stripped from its
/// lines), with the word quoted or not; never `<<<`.
fn heredocs(text: &str) -> Vec<(String, bool)> {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'<' && bytes[i + 1] == b'<' && (i == 0 || bytes[i - 1] != b'<') {
            let mut j = i + 2;
            if bytes.get(j) == Some(&b'<') {
                i += 3;
                continue;
            }
            let strip = bytes.get(j) == Some(&b'-');
            if strip {
                j += 1;
            }
            let quote = bytes.get(j).copied().filter(|b| *b == b'"' || *b == b'\'');
            if quote.is_some() {
                j += 1;
            }
            let from = j;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            if j > from && !bytes[from].is_ascii_digit() {
                found.push((text[from..j].to_owned(), strip));
            }
            i = j.max(i + 2);
        } else {
            i += 1;
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::rewrite;

    const M: &str = "--mount=type=secret,id=NPM_TOKEN,env=NPM_TOKEN";

    #[test]
    fn every_run_mounts_every_secret_and_nothing_else_changes() {
        let file = "# syntax=docker/dockerfile:1\nFROM node:22 AS deps\n\n# install\nRUN npm ci\n  run --network=none npm test\nCOPY . .\nENV RUN=1\n";
        let out = rewrite(file, &["NPM_TOKEN", "SENTRY_KEY"]);
        assert_eq!(
            out,
            format!(
                "# syntax=docker/dockerfile:1\nFROM node:22 AS deps\n\n# install\nRUN {M} --mount=type=secret,id=SENTRY_KEY,env=SENTRY_KEY npm ci\n  run {M} --mount=type=secret,id=SENTRY_KEY,env=SENTRY_KEY --network=none npm test\nCOPY . .\nENV RUN=1\n"
            )
        );
        assert_eq!(rewrite(file, &[]), file);
    }

    #[test]
    fn a_continued_run_changes_on_its_first_line_only() {
        let file = "RUN apt-get update \\\n  # a comment inside\n\n  && echo RUN not an instruction \\\n  && true\nRUN [\"npm\", \"ci\"]\r\n";
        let out = rewrite(file, &["NPM_TOKEN"]);
        assert_eq!(
            out,
            format!(
                "RUN {M} apt-get update \\\n  # a comment inside\n\n  && echo RUN not an instruction \\\n  && true\nRUN {M} [\"npm\", \"ci\"]\r\n"
            )
        );
        // `RUN \` alone on its line.
        assert_eq!(
            rewrite("RUN \\\n  make\n", &["NPM_TOKEN"]),
            format!("RUN {M} \\\n  make\n")
        );
    }

    #[test]
    fn here_documents_are_never_instructions() {
        let file = "RUN <<EOF bash\nset -e\nRUN this is a script line\nEOF\nCOPY <<-'CONF' /etc/app.conf\n\tRUN = yes\n\tCONF\nRUN cat <<<\"not a heredoc\"\n";
        let out = rewrite(file, &["NPM_TOKEN"]);
        assert_eq!(
            out,
            format!(
                "RUN {M} <<EOF bash\nset -e\nRUN this is a script line\nEOF\nCOPY <<-'CONF' /etc/app.conf\n\tRUN = yes\n\tCONF\nRUN {M} cat <<<\"not a heredoc\"\n"
            )
        );
    }

    #[test]
    fn the_escape_directive_is_honoured() {
        let file = "# escape=`\nFROM mcr.microsoft.com/windows/servercore\nRUN dir c:\\ `\n  && echo RUN next\nRUN echo done\n";
        let out = rewrite(file, &["NPM_TOKEN"]);
        assert_eq!(
            out,
            format!(
                "# escape=`\nFROM mcr.microsoft.com/windows/servercore\nRUN {M} dir c:\\ `\n  && echo RUN next\nRUN {M} echo done\n"
            )
        );
        // Without the directive a trailing backslash continues.
        assert!(rewrite("RUN dir c:\\\n  RUN x\n", &["NPM_TOKEN"]).ends_with("  RUN x\n"));
    }

    #[test]
    fn a_secret_the_run_mounts_already_is_not_mounted_twice() {
        let file = "RUN --mount=type=secret,id=NPM_TOKEN,target=/root/.npmrc \\\n  npm ci\nRUN --mount=type=secret,id=NPM_TOKEN_OLD npm ci\n";
        let out = rewrite(file, &["NPM_TOKEN"]);
        assert_eq!(
            out,
            format!(
                "RUN --mount=type=secret,id=NPM_TOKEN,target=/root/.npmrc \\\n  npm ci\nRUN {M} --mount=type=secret,id=NPM_TOKEN_OLD npm ci\n"
            )
        );
    }
}
