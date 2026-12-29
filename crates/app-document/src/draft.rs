//! A minimal private draft. Keep provider settings, source commands and
//! application rights out of the document. Detection belongs to the caller.
use crate::read_bytes;

/// One proposed S1 runtime. All paths refer to build output.
#[derive(Clone, Copy)]
pub enum DraftRuntime<'a> {
    /// Dedicated output folder. Do not select the root of a repository.
    Static(&'a str),
    /// An already built JavaScript module and optional static assets.
    Worker {
        /// Entry in the worker bundle.
        entry: &'a str,
        /// Reviewed compatibility date.
        date: &'a str,
        /// Assets shipped alongside the module.
        assets: Option<&'a str>,
    },
    /// A separately built and pinned image is required at packaging time.
    Container,
}

fn path(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && s.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !part.ends_with('.')
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        })
}

/// Return validated S1 text, or no proposal for an ambiguous or unsafe input.
/// The default is private. Granting access requires a separate decision.
#[must_use]
pub fn draft(name: &str, runtime: DraftRuntime<'_>) -> Option<String> {
    if name.len() > 32
        || !name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        || name.ends_with('-')
        || !name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    {
        return None;
    }
    let body = match runtime {
        DraftRuntime::Static(dir) if path(dir) => {
            format!("    form: static\n    static:\n      dir: '{dir}'\n      notFound: 404\n")
        }
        DraftRuntime::Worker {
            entry,
            date,
            assets,
        } if path(entry)
            && entry.contains('/')
            && (matches!(entry.rsplit_once('.'), Some((_, "js" | "mjs"))))
            && assets.is_none_or(path)
            && date.len() == 10
            && date.bytes().enumerate().all(|(i, c)| {
                if matches!(i, 4 | 7) {
                    c == b'-'
                } else {
                    c.is_ascii_digit()
                }
            }) =>
        {
            let mut worker = format!(
                "    form: worker\n    worker:\n      entry: '{entry}'\n      compatibilityDate: '{date}'\n      nodeCompatibility: false\n"
            );
            if let Some(dir) = assets {
                worker.push_str("      assets:\n        dir: '");
                worker.push_str(dir);
                worker.push_str("'\n");
            }
            worker
        }
        DraftRuntime::Container => "    form: container\n".to_owned(),
        _ => return None,
    };
    let text = format!(
        "version: 2\nkind: app\nname: '{name}'\nspec:\n  appSpecVersion: 2\n  runtime:\n{body}"
    );
    read_bytes(text.as_bytes()).is_clean().then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_valid_private_document_can_be_returned() {
        for runtime in [
            DraftRuntime::Static("public"),
            DraftRuntime::Container,
            DraftRuntime::Worker {
                entry: "dist/index.js",
                date: "2026-01-01",
                assets: Some("public"),
            },
        ] {
            let text = draft("notes", runtime).unwrap();
            let read = read_bytes(text.as_bytes());
            assert!(read.is_clean());
            assert_eq!(read.version, Some(2));
            assert!(read.value.unwrap()["spec"]["access"].is_null());
        }
        for dir in [
            ".",
            "../public",
            "public/../other",
            "a'\n  access: public",
            "C:/data",
            ".git",
        ] {
            assert!(draft("paper", DraftRuntime::Static(dir)).is_none());
        }
        assert!(draft("paper\n", DraftRuntime::Container).is_none());
    }
}
