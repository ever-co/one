//! Compose's own tags, read as Compose reads them in one file ([`build_compose`]), for the two
//! Compose readers: the Compose reader (`crates/formats`) and the stack's (`crates/build-detect`).
//! Both build through here, so they read the tags alike.
//!
//! - `!override X` is `X` (it replaces an earlier file's value where Compose merges files; in one
//!   file it is the value itself).
//! - `!reset X` is no value: the key it stands under is absent.
//! - Any other local tag is refused, naming it. So are a merge (`<<`) of a tagged value, which
//!   `serde_norway`'s merge refuses, one of these tags on a key, and a reset that resets nothing
//!   (a list item, the whole file).
//! - A reset key is refused in a mapping that merges (`<<`), whatever the merge holds, since the
//!   reader merges once the reset entry is left out and a merge may give the key back; and beside
//!   the same key written again, which the reader's own check of a key written twice no longer sees
//!   once the reset entry is left out. Keys compare as written here (`1` and `0x1` are two keys),
//!   where the Compose reader's own check compares their values.
//!
//! The reader's builder sees no local tag: each node is built as if untagged, and an entry whose
//! value is reset is left out of its mapping.

use std::collections::HashMap;

use yaml_rust2::parser::Tag;
use yaml_rust2::scanner::TScalarStyle;

use crate::{Aliases, Build, Refused, build};

/// `text`'s one document, built by `builder` as [`build`] builds it, with Compose's own tags read
/// as Compose reads them in one file (see the module's doc).
///
/// # Errors
/// What [`build`] refuses; [`Refused::UnknownTag`], [`Refused::TaggedMerge`],
/// [`Refused::TaggedKey`], [`Refused::ResetsNothing`], [`Refused::ResetBesideMerge`] and
/// [`Refused::Twice`] (a reset key written again); then what `builder` refuses.
pub fn build_compose<B: Build>(
    text: &str,
    aliases: Aliases,
    builder: &mut B,
) -> Result<Option<B::Node>, B::Error> {
    match build(text, aliases, &mut Tags { inner: builder })? {
        Some(Kept {
            tag: Some(Compose::Reset),
            ..
        }) => Err(Refused::ResetsNothing("the whole file").into()),
        root => Ok(root.map(|kept| kept.node)),
    }
}

/// A tag Compose defines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Compose {
    /// `!override`: the value itself.
    Override,
    /// `!reset`: no value.
    Reset,
}

impl Compose {
    const fn name(self) -> &'static str {
        match self {
            Self::Override => "!override",
            Self::Reset => "!reset",
        }
    }
}

/// What `tag` is: one of Compose's (the builder sees no tag), or no local tag (the builder sees
/// it, a core tag such as `!!str`, or none). Any other local tag is refused.
fn compose(tag: Option<&Tag>) -> Result<(Option<Compose>, Option<&Tag>), Refused> {
    let Some(tag) = tag else {
        return Ok((None, None));
    };
    let name = format!("{}{}", tag.handle, tag.suffix);
    if !name.starts_with('!') {
        return Ok((None, Some(tag)));
    }
    match name.as_str() {
        "!override" => Ok((Some(Compose::Override), None)),
        "!reset" => Ok((Some(Compose::Reset), None)),
        _ => Err(Refused::UnknownTag(crate::shown(&name))),
    }
}

/// A node the reader's builder built, with what Compose's tags say of it.
struct Kept<N> {
    node: N,
    /// The Compose tag it is written with.
    tag: Option<Compose>,
    /// For a sequence: the Compose tag one of its items is written with.
    item: Option<Compose>,
    /// For a scalar: its text, which a mapping reads when it is a key (`<<`, or a key reset and
    /// written again). The mapping drops it with the node; the pass bounds it.
    text: Option<String>,
}

impl<N> Kept<N> {
    /// Whether it is the scalar `<<`, which merges the value it is the key of.
    fn merges(&self) -> bool {
        self.text.as_deref() == Some("<<")
    }
}

/// A reset entry is left out of its mapping, so nothing else in the mapping may give its key back:
/// a merge (`<<`), or the same key written again.
fn resets_stand<N>(entries: &[(Kept<N>, Kept<N>)]) -> Result<(), Refused> {
    let reset = |(_, value): &&(Kept<N>, Kept<N>)| value.tag == Some(Compose::Reset);
    let Some((first, _)) = entries.iter().find(reset) else {
        return Ok(());
    };
    if entries.iter().any(|(key, _)| key.merges()) {
        return Err(Refused::reset_beside_merge(first.text.as_deref()));
    }
    let mut written: HashMap<&str, usize> = HashMap::new();
    for text in entries.iter().filter_map(|(key, _)| key.text.as_deref()) {
        *written.entry(text).or_default() += 1;
    }
    for (key, _) in entries.iter().filter(reset) {
        if let Some(text) = key.text.as_deref()
            && written.get(text).is_some_and(|n| *n > 1)
        {
            return Err(Refused::twice(Some(text)));
        }
    }
    Ok(())
}

/// [`Build`] for [`build_compose`]: reads Compose's tags, and hands every node on to `inner`
/// untagged by them.
struct Tags<'b, B> {
    inner: &'b mut B,
}

impl<B: Build> Build for Tags<'_, B> {
    type Node = Kept<B::Node>;
    type Error = B::Error;

    fn scalar(
        &mut self,
        text: &str,
        style: TScalarStyle,
        tag: Option<&Tag>,
    ) -> Result<Self::Node, B::Error> {
        let (compose, tag) = compose(tag)?;
        Ok(Kept {
            node: self.inner.scalar(text, style, tag)?,
            tag: compose,
            item: None,
            text: Some(text.to_owned()),
        })
    }

    fn sequence(
        &mut self,
        items: Vec<Self::Node>,
        tag: Option<&Tag>,
    ) -> Result<Self::Node, B::Error> {
        let (compose, tag) = compose(tag)?;
        if items.iter().any(|item| item.tag == Some(Compose::Reset)) {
            return Err(Refused::ResetsNothing("an item of a list").into());
        }
        let item = items.iter().find_map(|item| item.tag);
        let items = items.into_iter().map(|item| item.node).collect();
        Ok(Kept {
            node: self.inner.sequence(items, tag)?,
            tag: compose,
            item,
            text: None,
        })
    }

    fn mapping(
        &mut self,
        entries: Vec<(Self::Node, Self::Node)>,
        tag: Option<&Tag>,
    ) -> Result<Self::Node, B::Error> {
        let (compose, tag) = compose(tag)?;
        for (key, value) in &entries {
            if let Some(tagged) = key.tag {
                return Err(Refused::TaggedKey(tagged.name()).into());
            }
            if key.merges()
                && let Some(tagged) = value.tag.or(value.item)
            {
                return Err(Refused::TaggedMerge(tagged.name()).into());
            }
        }
        // After the entries' own refusals, so that `<<: !reset …` is a tagged merge.
        resets_stand(&entries)?;
        let kept = entries
            .into_iter()
            .filter(|(_, value)| value.tag != Some(Compose::Reset))
            .map(|(key, value)| (key.node, value.node))
            .collect();
        Ok(Kept {
            node: self.inner.mapping(kept, tag)?,
            tag: compose,
            item: None,
            text: None,
        })
    }
}
