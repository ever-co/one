//! The destination conformance suite (plan §2, A-H15-1): every [`BackupDestination`] passes it —
//! `backup-fake`, `backup-fs`, the in-repo S3 double and a real S3-compatible server. Each
//! scenario works under its own prefix, so the suite can run against a shared bucket, and cleans
//! up after itself.
//!
//! [`run`] runs them in order and answers each one's outcome; a provider's test asserts that all
//! passed.

use bytes::Bytes;
use futures_util::StreamExt as _;

use crate::{BackupDestination, BackupError, UploadPlan};

/// One mebibyte.
const MIB: usize = 1024 * 1024;

/// A part the multipart scenario uploads: 5 MiB (S3's smallest part but the last).
pub const PART: usize = 5 * MIB;

/// A deterministic byte pattern (xorshift), so every part differs.
#[must_use]
pub fn pattern(len: usize, mut seed: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    seed |= 1;
    while out.len() < len {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        out.extend_from_slice(&seed.to_le_bytes());
    }
    out.truncate(len);
    out
}

async fn read_all(
    d: &dyn BackupDestination,
    key: &str,
    range: Option<(u64, u64)>,
) -> Result<Vec<u8>, String> {
    let mut stream = d.get_range(key, range).await.map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        out.extend_from_slice(&chunk.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

fn ensure(ok: bool, what: impl Into<String>) -> Result<(), String> {
    if ok { Ok(()) } else { Err(what.into()) }
}

fn err(e: &BackupError) -> String {
    e.to_string()
}

/// `check` answers, the probe leaves nothing behind.
async fn probe(d: &dyn BackupDestination, prefix: &str) -> Result<(), String> {
    d.check().await.map_err(|e| format!("check: {e}"))?;
    let left = d.list(prefix).await.map_err(|e| err(&e))?;
    ensure(
        left.is_empty(),
        format!("the probe left {left:?} under {prefix}"),
    )
}

/// Three 5 MiB parts and a tail become one object with every byte in order; its size, a full
/// read and two ranges (one across a part boundary) match.
async fn multipart(d: &dyn BackupDestination, prefix: &str) -> Result<(), String> {
    let key = format!("{prefix}multipart.tar.zst.age");
    let tail = 12_345;
    let parts: Vec<Vec<u8>> = (0..4_u64)
        .map(|i| pattern(if i == 3 { tail } else { PART }, i + 1))
        .collect();
    let plan = d
        .begin_upload(&key, PART as u64)
        .await
        .map_err(|e| err(&e))?;
    if let UploadPlan::PartUrls {
        urls, part_size, ..
    } = &plan
    {
        ensure(*part_size == PART as u64, "the plan's part size")?;
        ensure(
            urls.first().is_some_and(|u| u.number == 1),
            "the plan's first URL is part 1",
        )?;
    }
    let upload = plan.upload_id().to_owned();
    for (n, part) in (1_u32..).zip(&parts) {
        d.upload_part(&key, &upload, n, Bytes::from(part.clone()))
            .await
            .map_err(|e| format!("part {n}: {e}"))?;
    }
    let size = d
        .complete_upload(&key, &upload)
        .await
        .map_err(|e| err(&e))?;
    let whole: Vec<u8> = parts.concat();
    ensure(size == whole.len() as u64, format!("completed size {size}"))?;
    ensure(
        d.head(&key).await.map_err(|e| err(&e))? == Some(whole.len() as u64),
        "head after completion",
    )?;
    ensure(read_all(d, &key, None).await? == whole, "the whole object")?;
    let (a, b) = (PART as u64 - 10, PART as u64 + 9);
    let slice = &whole[usize::try_from(a).unwrap_or(0)..=usize::try_from(b).unwrap_or(0)];
    ensure(
        read_all(d, &key, Some((a, b))).await? == slice,
        "a range across a part boundary",
    )?;
    ensure(
        read_all(d, &key, Some((0, 0))).await? == whole[..1],
        "a one-byte range",
    )?;
    d.delete(&key).await.map_err(|e| err(&e))
}

/// `put`, `list` (sizes, only under the prefix), `delete` (twice is no error), `head` of the
/// absent.
async fn list_and_delete(d: &dyn BackupDestination, prefix: &str) -> Result<(), String> {
    let (a, b) = (format!("{prefix}a/x.json"), format!("{prefix}b.json"));
    d.put(&a, Bytes::from_static(b"{\"a\":1}"))
        .await
        .map_err(|e| err(&e))?;
    d.put(&b, Bytes::from_static(b"{}"))
        .await
        .map_err(|e| err(&e))?;
    let mut listed = d.list(prefix).await.map_err(|e| err(&e))?;
    listed.sort_by(|x, y| x.key.cmp(&y.key));
    ensure(
        listed
            .iter()
            .map(|o| (o.key.as_str(), o.size))
            .collect::<Vec<_>>()
            == [(a.as_str(), 7), (b.as_str(), 2)],
        format!("listed {listed:?}"),
    )?;
    let only_a = d.list(&format!("{prefix}a/")).await.map_err(|e| err(&e))?;
    ensure(only_a.len() == 1, "a narrower prefix lists less")?;
    d.delete(&a).await.map_err(|e| err(&e))?;
    d.delete(&a)
        .await
        .map_err(|e| format!("a second delete: {e}"))?;
    ensure(
        d.head(&a).await.map_err(|e| err(&e))?.is_none(),
        "head of a deleted object",
    )?;
    ensure(
        matches!(
            d.get_range(&a, None).await.map(|_| ()),
            Err(BackupError::NotFound(_))
        ),
        "a read of a deleted object is NotFound",
    )?;
    d.delete(&b).await.map_err(|e| err(&e))
}

/// A copy (server-side or streamed) holds the same bytes.
async fn copy(d: &dyn BackupDestination, prefix: &str) -> Result<(), String> {
    let (from, to) = (format!("{prefix}from.bin"), format!("{prefix}to.bin"));
    let bytes = pattern(70_000, 99);
    d.put(&from, Bytes::from(bytes.clone()))
        .await
        .map_err(|e| err(&e))?;
    d.copy_from(d, &from, &to).await.map_err(|e| err(&e))?;
    ensure(read_all(d, &to, None).await? == bytes, "the copy's bytes")?;
    d.delete(&from).await.map_err(|e| err(&e))?;
    d.delete(&to).await.map_err(|e| err(&e))
}

/// An upload begun and left is listed as incomplete; an aborted one is gone and leaves no
/// object.
async fn incomplete_and_abort(d: &dyn BackupDestination, prefix: &str) -> Result<(), String> {
    let (left, aborted) = (format!("{prefix}left.bin"), format!("{prefix}aborted.bin"));
    let left_id = d
        .begin_upload(&left, PART as u64)
        .await
        .map_err(|e| err(&e))?
        .upload_id()
        .to_owned();
    let aborted_id = d
        .begin_upload(&aborted, PART as u64)
        .await
        .map_err(|e| err(&e))?
        .upload_id()
        .to_owned();
    d.upload_part(&aborted, &aborted_id, 1, Bytes::from(pattern(1024, 5)))
        .await
        .map_err(|e| err(&e))?;
    d.abort_upload(&aborted, &aborted_id)
        .await
        .map_err(|e| err(&e))?;
    let open = d
        .list_incomplete_uploads(prefix)
        .await
        .map_err(|e| err(&e))?;
    ensure(
        open.iter().any(|u| u.key == left && u.upload_id == left_id),
        format!("the left upload is listed: {open:?}"),
    )?;
    ensure(
        !open.iter().any(|u| u.upload_id == aborted_id),
        "the aborted upload is not listed",
    )?;
    ensure(
        d.head(&aborted).await.map_err(|e| err(&e))?.is_none(),
        "an aborted upload leaves no object",
    )?;
    d.abort_upload(&left, &left_id).await.map_err(|e| err(&e))?;
    d.abort_upload(&left, &left_id)
        .await
        .map_err(|e| format!("a second abort: {e}"))
}

/// Every scenario, in order, under `prefix` (it must end with `/` and hold nothing): each one's
/// name and outcome.
pub async fn run(
    d: &dyn BackupDestination,
    prefix: &str,
) -> Vec<(&'static str, Result<(), String>)> {
    vec![
        ("probe", probe(d, prefix).await),
        ("multipart", multipart(d, &format!("{prefix}mp/")).await),
        (
            "list-and-delete",
            list_and_delete(d, &format!("{prefix}ld/")).await,
        ),
        ("copy", copy(d, &format!("{prefix}cp/")).await),
        (
            "incomplete-and-abort",
            incomplete_and_abort(d, &format!("{prefix}ab/")).await,
        ),
    ]
}

/// The scenarios that failed, with why (empty: the destination conforms).
pub async fn failures(d: &dyn BackupDestination, prefix: &str) -> Vec<String> {
    run(d, prefix)
        .await
        .into_iter()
        .filter_map(|(name, outcome)| outcome.err().map(|e| format!("{name}: {e}")))
        .collect()
}
