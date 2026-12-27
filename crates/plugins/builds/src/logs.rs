//! A build's log (decision 22): redacted before it is kept, then kept as the first lines (`head`)
//! and a rolling window of the latest ones (`tail`), with a marker between when lines were dropped.
//! At most [`HEAD_LINES`] + [`TAIL_LINES`] lines and [`MAX_BYTES`] bytes per build.
//!
//! The head goes to the `logs` plugin as `build` records as it arrives; the tail and the marker
//! follow when the build ends (only then is it known which lines are the last ones).

use ever_one_core::OneError;
use ever_one_logs_api::{Level, LogEntry, Provenance, Source};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;

use crate::store::pg;

/// Lines kept from the start of a build's output.
pub(crate) const HEAD_LINES: i64 = 5_000;
/// Lines kept from the end.
pub(crate) const TAIL_LINES: i64 = 45_000;
/// Bytes kept per build, head and tail together.
pub(crate) const MAX_BYTES: i64 = 20 * 1024 * 1024;
/// Bytes the head may take of [`MAX_BYTES`].
pub(crate) const HEAD_BYTES: i64 = 2 * 1024 * 1024;
/// Records per write to the `logs` plugin (its batch limit).
pub(crate) const SINK_BATCH: usize = 500;
/// A longer line is cut (and says so).
pub(crate) const MAX_LINE_BYTES: usize = 8 * 1024;

/// A kept line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Kept {
    pub(crate) seq: i64,
    pub(crate) part: &'static str,
    pub(crate) line: String,
}

fn cut(line: &str) -> String {
    if line.len() <= MAX_LINE_BYTES {
        return line.to_owned();
    }
    let mut end = MAX_LINE_BYTES;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{} … [line cut at {MAX_LINE_BYTES} bytes]", &line[..end])
}

/// The marker between head and tail.
pub(crate) fn marker(dropped: i64) -> String {
    format!(
        "… {dropped} lines of this build's output are not kept (only the first {HEAD_LINES} and the last {TAIL_LINES}) …"
    )
}

/// Lines placed after `count` lines (`head_count` of them in the head, of `head_bytes`), with
/// `bytes` printed so far.
#[derive(Debug)]
pub(crate) struct Placed {
    pub(crate) kept: Vec<Kept>,
    pub(crate) count: i64,
    pub(crate) bytes: i64,
}

/// Which lines go to the head (consecutive from line 1, within [`HEAD_LINES`] and
/// [`HEAD_BYTES`]) and which to the tail; lines are cut to [`MAX_LINE_BYTES`].
pub(crate) fn place(
    lines: &[String],
    count: i64,
    head_count: i64,
    head_bytes: i64,
    bytes: i64,
) -> Placed {
    // The head is closed once a line went to the tail.
    let mut head_open = head_count == count;
    let (mut n, mut hb, mut total) = (count, head_bytes, bytes);
    let mut kept = Vec::with_capacity(lines.len());
    for raw in lines {
        let line = cut(raw);
        let len = i64::try_from(line.len()).unwrap_or(i64::MAX);
        n += 1;
        total = total.saturating_add(len);
        let part = if head_open && n <= HEAD_LINES && hb + len <= HEAD_BYTES {
            hb += len;
            "head"
        } else {
            head_open = false;
            "tail"
        };
        kept.push(Kept { seq: n, part, line });
    }
    Placed {
        kept,
        count: n,
        bytes: total,
    }
}

/// Bytes the tail may take.
pub(crate) const TAIL_BYTES: i64 = MAX_BYTES - HEAD_BYTES;
/// Lines read at a time to find where the byte budget cuts the tail.
const SIZE_PAGE: i64 = 1_000;

/// What a build's log holds so far: its row in `p_builds.builds`, read once per batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Counters {
    /// Lines the builder printed.
    pub(crate) lines: i64,
    /// Bytes the builder printed.
    pub(crate) bytes: i64,
    /// Head lines kept (lines 1 to this).
    pub(crate) head_lines: i64,
    /// Bytes of the head.
    pub(crate) head_bytes: i64,
    /// The oldest tail line kept (0: no tail yet); every kept tail line is at or after it.
    pub(crate) tail_from: i64,
    /// Bytes of the kept tail.
    pub(crate) tail_bytes: i64,
}

impl Counters {
    /// The counters after `placed` was added (before the tail rolls).
    pub(crate) fn with(mut self, placed: &Placed) -> Self {
        for k in &placed.kept {
            let len = i64::try_from(k.line.len()).unwrap_or(i64::MAX);
            if k.part == "head" {
                self.head_lines += 1;
                self.head_bytes += len;
            } else {
                if self.tail_from == 0 {
                    self.tail_from = k.seq;
                }
                self.tail_bytes += len;
            }
        }
        self.lines = placed.count;
        self.bytes = placed.bytes;
        self
    }
}

/// The last line to drop so that `excess` bytes go, from the oldest kept tail lines' `(seq,
/// bytes)` in order; `None` when there is no excess. All of `sizes` when they are not enough.
pub(crate) fn byte_cut(sizes: &[(i64, i64)], excess: i64) -> Option<i64> {
    let mut left = excess;
    let mut cut = None;
    for (seq, len) in sizes {
        if left <= 0 {
            break;
        }
        left -= len;
        cut = Some(*seq);
    }
    cut
}

/// Drops the kept tail lines `from..=through`: `(lines, bytes)` dropped. A range of the primary
/// key: it reads only the lines it deletes.
async fn drop_tail(
    conn: &mut PgConnection,
    build: &str,
    from: i64,
    through: i64,
) -> Result<(i64, i64), OneError> {
    sqlx::query_as(
        "WITH gone AS (
           DELETE FROM p_builds.log_lines
            WHERE build_id = $1 AND seq BETWEEN $2 AND $3 AND part = 'tail'
           RETURNING octet_length(line) AS len)
         SELECT count(*), COALESCE(sum(len), 0)::bigint FROM gone",
    )
    .bind(build)
    .bind(from)
    .bind(through)
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)
}

/// Rolls the tail: its oldest lines beyond the line budget go, then beyond the byte budget, by
/// ranges of the primary key; `after` follows. Answers the lines dropped.
async fn roll_tail(
    conn: &mut PgConnection,
    build: &str,
    after: &mut Counters,
) -> Result<i64, OneError> {
    let mut dropped = 0;
    if after.tail_from == 0 {
        return Ok(0);
    }
    let line_cut = after.lines - TAIL_LINES;
    if line_cut >= after.tail_from {
        let (n, bytes) = drop_tail(conn, build, after.tail_from, line_cut).await?;
        dropped += n;
        after.tail_bytes -= bytes;
        after.tail_from = line_cut + 1;
    }
    while after.tail_bytes > TAIL_BYTES {
        let sizes: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT seq, octet_length(line)::bigint FROM p_builds.log_lines
              WHERE build_id = $1 AND seq >= $2 AND part = 'tail' ORDER BY seq LIMIT $3",
        )
        .bind(build)
        .bind(after.tail_from)
        .bind(SIZE_PAGE)
        .fetch_all(&mut *conn)
        .await
        .map_err(pg)?;
        let Some(cut) = byte_cut(&sizes, after.tail_bytes - TAIL_BYTES) else {
            break;
        };
        let (n, bytes) = drop_tail(conn, build, after.tail_from, cut).await?;
        dropped += n;
        after.tail_bytes -= bytes;
        after.tail_from = cut + 1;
    }
    Ok(dropped)
}

/// Keeps `lines` (already redacted) after the ones kept before; answers the lines that went to
/// the head, to forward now.
///
/// It reads the build's counters (one row), inserts the batch, and rolls the tail by ranges of
/// the primary key: the work is the batch and the lines it drops, never the lines kept before
/// (a 60,000-line log in one batch is a few hundred milliseconds).
pub(crate) async fn keep(
    conn: &mut PgConnection,
    build: &str,
    lines: &[String],
) -> Result<Vec<Kept>, OneError> {
    if lines.is_empty() {
        return Ok(Vec::new());
    }
    let row: (i64, i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT log_lines, log_bytes, log_head_lines, log_head_bytes, log_tail_from, log_tail_bytes
           FROM p_builds.builds WHERE id = $1 FOR UPDATE",
    )
    .bind(build)
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)?;
    let before = Counters {
        lines: row.0,
        bytes: row.1,
        head_lines: row.2,
        head_bytes: row.3,
        tail_from: row.4,
        tail_bytes: row.5,
    };
    let placed = place(
        lines,
        before.lines,
        before.head_lines,
        before.head_bytes,
        before.bytes,
    );
    let mut after = before.with(&placed);
    let head: Vec<Kept> = placed
        .kept
        .iter()
        .filter(|k| k.part == "head")
        .cloned()
        .collect();
    let seqs: Vec<i64> = placed.kept.iter().map(|k| k.seq).collect();
    let parts: Vec<String> = placed.kept.iter().map(|k| k.part.to_owned()).collect();
    let texts: Vec<String> = placed.kept.into_iter().map(|k| k.line).collect();
    sqlx::query(
        "INSERT INTO p_builds.log_lines (build_id, seq, part, line)
         SELECT $1, s, p, l FROM UNNEST($2::bigint[], $3::text[], $4::text[]) AS t(s, p, l)
         ON CONFLICT (build_id, seq) DO NOTHING",
    )
    .bind(build)
    .bind(&seqs)
    .bind(&parts)
    .bind(&texts)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    let dropped = roll_tail(conn, build, &mut after).await?;
    let all_dropped: i64 = sqlx::query_scalar(
        "UPDATE p_builds.builds
            SET log_lines = $2, log_bytes = $3, log_dropped = log_dropped + $4,
                log_head_lines = $5, log_head_bytes = $6, log_tail_from = $7, log_tail_bytes = $8
          WHERE id = $1
      RETURNING log_dropped",
    )
    .bind(build)
    .bind(after.lines)
    .bind(after.bytes)
    .bind(dropped)
    .bind(after.head_lines)
    .bind(after.head_bytes)
    .bind(after.tail_from)
    .bind(after.tail_bytes)
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)?;
    if dropped > 0 {
        // The marker takes the number of the first dropped line: the one after the head.
        sqlx::query(
            "INSERT INTO p_builds.log_lines (build_id, seq, part, line) VALUES ($1, $2, 'marker', $3)
             ON CONFLICT (build_id, seq) DO UPDATE SET part = 'marker', line = EXCLUDED.line",
        )
        .bind(build)
        .bind(after.head_lines + 1)
        .bind(marker(all_dropped))
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    }
    Ok(head)
}

/// The kept lines after `after`, in order, at most `limit`: `(lines, next cursor)`.
pub(crate) async fn read(
    pool: &PgPool,
    build: &str,
    after: i64,
    limit: i64,
) -> Result<(Vec<Value>, Option<i64>), OneError> {
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT seq, part, line FROM p_builds.log_lines
          WHERE build_id = $1 AND seq > $2 ORDER BY seq LIMIT $3",
    )
    .bind(build)
    .bind(after)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    let next = rows.last().map(|(seq, _, _)| *seq);
    let lines = rows
        .into_iter()
        .map(|(seq, part, line)| json!({ "seq": seq, "part": part, "line": line }))
        .collect();
    Ok((lines, next))
}

/// The tail and the marker, for the `logs` plugin once the build ended.
pub(crate) async fn rest(conn: &mut PgConnection, build: &str) -> Result<Vec<Kept>, OneError> {
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT seq, part, line FROM p_builds.log_lines
          WHERE build_id = $1 AND part <> 'head' ORDER BY seq",
    )
    .bind(build)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(rows
        .into_iter()
        .map(|(seq, part, line)| Kept {
            seq,
            part: if part == "marker" { "marker" } else { "tail" },
            line,
        })
        .collect())
}

/// Where the records of a build go in the `logs` plugin.
#[derive(Debug, Clone)]
pub(crate) struct Target {
    pub(crate) environment: String,
    pub(crate) deployment: Option<String>,
    pub(crate) build: String,
}

/// `build` records of kept lines.
pub(crate) fn entries(target: &Target, kept: &[Kept]) -> Vec<LogEntry> {
    let now = OffsetDateTime::now_utc();
    kept.iter()
        .map(|k| LogEntry {
            hosting: ever_one_logs_api::Hosting::default(),
            id: None,
            request_id: target.build.clone(),
            route: String::new(),
            tier: String::new(),
            cache_hit: false,
            provenance: Provenance::default(),
            timestamp: now,
            level: if k.part == "marker" {
                Level::Warn
            } else {
                Level::Info
            },
            source: Source::Build,
            deployment_id: target.deployment.clone(),
            env: Some(target.environment.clone()),
            message: Some(k.line.clone()),
            attributes: Some(
                [
                    ("build_id".to_owned(), json!(target.build)),
                    ("seq".to_owned(), json!(k.seq)),
                    ("part".to_owned(), json!(k.part)),
                ]
                .into_iter()
                .collect(),
            ),
            replay: None,
            degradation: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use sqlx::{Connection, PgConnection};

    use super::{
        Counters, HEAD_LINES, MAX_LINE_BYTES, TAIL_LINES, byte_cut, cut, keep, marker, place,
    };

    /// The rows of `p_builds.log_lines` this transaction has read so far, as PostgreSQL counts them.
    async fn rows_read(conn: &mut PgConnection) -> i64 {
        sqlx::query_scalar(
            "SELECT (seq_tup_read + COALESCE(idx_tup_fetch, 0))::bigint
               FROM pg_stat_xact_user_tables WHERE relid = 'p_builds.log_lines'::regclass",
        )
        .fetch_one(conn)
        .await
        .unwrap()
    }

    /// Keeping a page reads the lines it drops and none of the others, however many were kept
    /// before. (It once read the whole log for every page, and held its statement for minutes on a
    /// shared database.) Rows are counted, not seconds: a busy machine reads no more of them.
    ///
    /// Everything happens in one transaction that is rolled back, the tables too.
    #[tokio::test]
    #[expect(clippy::print_stderr, reason = "a skipped test says so")]
    async fn keeping_a_page_reads_none_of_the_lines_kept_before() {
        const PAGE: i64 = 6_000;
        let Ok(url) = std::env::var("DATABASE_URL") else {
            eprintln!("DATABASE_URL not set; skipping");
            return;
        };
        let mut conn = PgConnection::connect(&url).await.unwrap();
        let mut tx = conn.begin().await.unwrap();
        let there: bool = sqlx::query_scalar("SELECT to_regclass('p_builds.builds') IS NOT NULL")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        if !there {
            sqlx::raw_sql("CREATE SCHEMA IF NOT EXISTS p_builds")
                .execute(&mut *tx)
                .await
                .unwrap();
            for m in crate::MIGRATIONS {
                sqlx::raw_sql(m.sql).execute(&mut *tx).await.unwrap();
            }
        }
        let build = format!("bld_keep_{}", std::process::id());
        sqlx::query(
            "INSERT INTO p_builds.builds
                 (id, workspace_id, project_id, environment_id, resource_id, strategy, source,
                  platforms, status)
             VALUES ($1, 'ws', 'prj', 'env', 'res', 'dockerfile', '{}', '{linux/amd64}', 'running')",
        )
        .bind(&build)
        .execute(&mut *tx)
        .await
        .unwrap();

        let (mut before, mut dropped_before) = (rows_read(&mut tx).await, 0_i64);
        for page in 0..12 {
            let lines: Vec<String> = (1..=PAGE)
                .map(|n| format!("line {}", page * PAGE + n))
                .collect();
            keep(&mut tx, &build, &lines).await.unwrap();
            let now = rows_read(&mut tx).await;
            let dropped: i64 =
                sqlx::query_scalar("SELECT log_dropped FROM p_builds.builds WHERE id = $1")
                    .bind(&build)
                    .fetch_one(&mut *tx)
                    .await
                    .unwrap();
            // One more: the marker, which every page that drops lines writes again.
            assert!(
                now - before <= dropped - dropped_before + 1,
                "page {page} read {} of the kept lines and dropped {}",
                now - before,
                dropped - dropped_before
            );
            (before, dropped_before) = (now, dropped);
        }
        assert_eq!(dropped_before, 12 * PAGE - HEAD_LINES - TAIL_LINES);
        tx.rollback().await.unwrap();
    }

    #[test]
    fn the_head_takes_the_first_lines_and_closes_for_good() {
        let lines: Vec<String> = (0..10).map(|i| format!("line {i}")).collect();
        let first = place(&lines, 0, 0, 0, 0);
        assert!(first.kept.iter().all(|k| k.part == "head"));
        assert_eq!(first.count, 10);
        // At the head's last line, the next ones go to the tail.
        let at_edge = place(&lines, HEAD_LINES - 2, HEAD_LINES - 2, 0, 0);
        let parts: Vec<&str> = at_edge.kept.iter().map(|k| k.part).collect();
        assert_eq!(&parts[..3], ["head", "head", "tail"]);
        // A head that closed stays closed.
        let after = place(&lines, 20, 5, 0, 0);
        assert!(after.kept.iter().all(|k| k.part == "tail"));
        assert_eq!(after.kept[0].seq, 21);
    }

    #[test]
    fn long_lines_are_cut_on_a_character_boundary() {
        let long = "é".repeat(MAX_LINE_BYTES);
        let c = cut(&long);
        assert!(c.len() < long.len());
        assert!(c.ends_with("bytes]"));
        assert_eq!(cut("short"), "short");
        assert!(marker(12).contains("12 lines"));
    }

    #[test]
    fn the_counters_follow_the_batch_and_the_byte_cut_drops_the_oldest_lines() {
        let lines: Vec<String> = (0..4).map(|i| format!("line {i}")).collect();
        let zero = Counters {
            lines: 0,
            bytes: 0,
            head_lines: 0,
            head_bytes: 0,
            tail_from: 0,
            tail_bytes: 0,
        };
        let head = zero.with(&place(&lines, 0, 0, 0, 0));
        assert_eq!((head.lines, head.head_lines, head.head_bytes), (4, 4, 24));
        assert_eq!((head.tail_from, head.tail_bytes), (0, 0));
        // Once the head is closed, the tail starts at the first line after it.
        let closed = Counters {
            lines: 20,
            head_lines: 5,
            ..zero
        };
        let tail = closed.with(&place(&lines, 20, 5, 0, 0));
        assert_eq!((tail.tail_from, tail.tail_bytes, tail.lines), (21, 24, 24));
        assert_eq!(tail.head_lines, 5);
        // The byte cut: just enough of the oldest lines.
        let sizes = [(10, 100), (11, 100), (12, 100)];
        assert_eq!(byte_cut(&sizes, 0), None);
        assert_eq!(byte_cut(&sizes, 1), Some(10));
        assert_eq!(byte_cut(&sizes, 100), Some(10));
        assert_eq!(byte_cut(&sizes, 101), Some(11));
        assert_eq!(byte_cut(&sizes, 1_000), Some(12), "all it was given");
        assert_eq!(byte_cut(&[], 5), None);
    }
}
