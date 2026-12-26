//! Settled parts of recurring sums, remembered between the dashboard's passes.
//!
//! Spend older than a few minutes changes only when the index says so: a late request, a
//! re-attribution, a repricing or a new label bumps the settled generation
//! (`bump_settled`), new prices change the price fingerprint, both kept in `meta` (so
//! another process's changes count too). The dashboard sums the same long spans again and again:
//! the period every two minutes, today every second, a limit window every minute. Such a span is
//! cut at the settled horizon, a UTC quarter hour at least a quarter hour old (well past
//! `super::SETTLED_AFTER_MS`); the part after it is read every time.
//!
//! The part before it is added up from pieces on a fixed grid (`PIECES`: 16 days, a day, three
//! hours, a quarter hour), each read once and kept. A rolling period ("last 30d") that moves on
//! by a quarter hour finds nearly all its pieces kept, and one query never reads more than three
//! hours of requests, so SQLite sorts them in memory instead of in a temporary file. Spans that
//! begin or end off the quarter hour read that odd bit every time and never keep it. Pieces
//! begin and end on quarter hours, so rolled-up spend (kept per quarter hour) splits exactly, and
//! every sum that is a sum of rows adds up to what one read of the whole span gives.

use std::any::Any;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::time::Instant;

use chrono::{DateTime, Duration, Utc};
use rusqlite::{Connection, OptionalExtension, params};

use super::query::{BucketRow, Cell, Row};
use super::{Index, from_ms, ms, schema};
use crate::core::period::{BUCKET_MS, Span, quarter_floor};

/// What a settled part was read under: (settled generation, price fingerprint).
pub type Stamp = (Option<String>, Option<String>);

/// A pair of names and how many requests have it (`model_substitutions`).
type Count = (String, String, u64);

/// A piece of time in epoch ms, `[start, end)`.
type Piece = (i64, i64);

const HOUR_MS: i64 = 3_600_000;

/// Lengths of the pieces a settled span is cut into, shortest first; each is a multiple of the
/// one before, and a piece starts on a multiple of its length.
const PIECES: [i64; 4] = [BUCKET_MS, 3 * HOUR_MS, 24 * HOUR_MS, 16 * 24 * HOUR_MS];

/// The longest piece read with one query; longer ones are added up from the next shorter.
const READ_AT_ONCE: i64 = PIECES[1];

/// Kept parts nobody asked for this long are dropped: older than the slowest recurring sum
/// (`Job::PrevPeriod`, ten minutes).
const UNUSED_AFTER: std::time::Duration = std::time::Duration::from_secs(20 * 60);

/// At most this many parts are kept (30 days and the 30 before them are some 80 pieces a sum);
/// above it the half not used for longest goes.
const MAX_PARTS: usize = 8192;

struct Kept {
    used: Instant,
    value: Rc<dyn Any>,
}

#[derive(Default)]
struct Kepts {
    stamp: Stamp,
    /// By sum (the query and every argument but the span), then by piece.
    sums: HashMap<String, HashMap<Piece, Kept>>,
    len: usize,
    swept: Option<Instant>,
}

#[derive(Default)]
pub(super) struct Parts {
    kept: RefCell<Kepts>,
}

impl Parts {
    /// Forgets everything read under another stamp.
    fn under(&self, stamp: Stamp) {
        let mut k = self.kept.borrow_mut();
        if k.stamp != stamp {
            *k = Kepts {
                stamp,
                ..Kepts::default()
            };
        }
    }

    fn get<T: 'static>(&self, what: &str, piece: Piece, at: Instant) -> Option<Rc<T>> {
        let mut k = self.kept.borrow_mut();
        let kept = k.sums.get_mut(what)?.get_mut(&piece)?;
        kept.used = at;
        kept.value.clone().downcast::<T>().ok()
    }

    fn put<T: 'static>(&self, what: &str, piece: Piece, value: Rc<T>, at: Instant) {
        let mut k = self.kept.borrow_mut();
        let due = k
            .swept
            .is_none_or(|t| at.saturating_duration_since(t) >= UNUSED_AFTER / 10);
        if due {
            k.swept = Some(at);
            k.drop_if(|used| at.saturating_duration_since(used) >= UNUSED_AFTER);
        }
        if k.len >= MAX_PARTS {
            let mut used: Vec<Instant> = k
                .sums
                .values()
                .flat_map(|m| m.values().map(|v| v.used))
                .collect();
            let (_, middle, _) = used.select_nth_unstable(MAX_PARTS / 2);
            let middle = *middle;
            k.drop_if(|used| used <= middle);
        }
        let kept = Kept { used: at, value };
        let new = match k.sums.get_mut(what) {
            Some(m) => m.insert(piece, kept).is_none(),
            None => {
                k.sums
                    .insert(what.to_string(), HashMap::from([(piece, kept)]));
                true
            }
        };
        k.len += usize::from(new);
    }
}

impl Kepts {
    fn drop_if(&mut self, gone: impl Fn(Instant) -> bool) {
        self.sums.retain(|_, m| {
            m.retain(|_, v| !gone(v.used));
            !m.is_empty()
        });
        self.len = self.sums.values().map(HashMap::len).sum();
    }
}

/// Marks a change to settled spend (see [`super::SETTLED_AFTER_MS`]), inside the writing transaction.
pub(super) fn bump_settled(tx: &Connection) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO meta(key, value) VALUES ('settled_gen', '1')
         ON CONFLICT(key) DO UPDATE SET value = CAST(value AS INTEGER) + 1",
    )?
    .execute([])?;
    Ok(())
}

/// The settled horizon at `now`: the quarter hour before the current one.
pub(super) fn horizon(now: DateTime<Utc>) -> DateTime<Utc> {
    quarter_floor(now) - Duration::minutes(15)
}

/// `span` cut at the settled horizon of `now`: the settled part and the rest (each `None` when
/// empty).
pub(super) fn split(span: Span, now: DateTime<Utc>) -> (Option<Span>, Option<Span>) {
    let h = horizon(now).clamp(span.start, span.end.max(span.start));
    let part = |start, end| (start < end).then_some(Span { start, end });
    (part(span.start, h), part(h, span.end))
}

/// `[start, end)` cut into the longest pieces of the grid that fit, in time order. Only the
/// first and the last can be off the quarter hour, and then they are shorter than one.
fn pieces(start: i64, end: i64) -> Vec<Piece> {
    let mut out = Vec::new();
    let mut t = start;
    while t < end {
        let to_quarter = BUCKET_MS - t.rem_euclid(BUCKET_MS);
        let len = PIECES
            .into_iter()
            .rev()
            .find(|p| t.rem_euclid(*p) == 0 && end - t >= *p)
            .unwrap_or(to_quarter);
        let e = (t + len).min(end);
        out.push((t, e));
        t = e;
    }
    out
}

/// The first moment the index has spend of (raw or rolled up), on the quarter hour.
fn first_spend(c: &Connection) -> rusqlite::Result<Option<i64>> {
    let first = |sql: &str| -> rusqlite::Result<Option<i64>> {
        Ok(c.prepare_cached(sql)?
            .query_row([], |r| r.get(0))
            .optional()?
            .flatten())
    };
    let raw = first("SELECT MIN(ts) FROM requests")?;
    let rolled = first("SELECT MIN(bucket) FROM usage_rollup")?.map(|b| b * BUCKET_MS);
    Ok(raw
        .into_iter()
        .chain(rolled)
        .min()
        .map(|t| t - t.rem_euclid(BUCKET_MS)))
}

fn stamp(c: &Connection) -> rusqlite::Result<Stamp> {
    Ok((
        schema::meta(c, "settled_gen")?,
        schema::meta(c, "price_fp")?,
    ))
}

/// One recurring sum: its name, how it reads a span and how parts of it add up.
struct Sum<'a, T> {
    what: &'a str,
    read: &'a dyn Fn(&Connection, Span) -> anyhow::Result<T>,
    merge: fn(&[Rc<T>]) -> T,
}

impl Index {
    /// Reads `span` with `read`, in one snapshot. The settled part comes from the pieces kept
    /// under `what` (the query and every argument but the span), the rest is read; `merge` adds
    /// the parts up, given in time order. A piece is read again only when the settled generation
    /// or the prices moved. One with requests still waiting for a price is not kept.
    pub(super) fn settled_read<T: 'static>(
        &self,
        what: &str,
        span: Span,
        read: impl Fn(&Connection, Span) -> anyhow::Result<T>,
        merge: fn(&[Rc<T>]) -> T,
    ) -> anyhow::Result<T> {
        let (old, new) = split(span, self.now());
        let Some(old) = old else {
            return read(&self.conn, span);
        };
        let tx = if self.conn.is_autocommit() {
            Some(self.conn.unchecked_transaction()?)
        } else {
            None
        };
        let c: &Connection = &self.conn;
        self.parts.under(stamp(c)?);
        let sum = Sum {
            what,
            read: &read,
            merge,
        };
        let at = Instant::now();
        let mut parts: Vec<Rc<T>> = Vec::new();
        // Nothing before the first request: "all" does not walk the pieces since 1970.
        if let Some(first) = first_spend(c)? {
            for p in pieces(ms(old.start).max(first), ms(old.end)) {
                parts.push(self.piece(c, &sum, p, true, at)?);
            }
        }
        if let Some(new) = new {
            parts.push(Rc::new(read(c, new)?));
        }
        // A settled span without any spend: what an empty read gives.
        if parts.is_empty() {
            parts.push(Rc::new(read(c, old)?));
        }
        if let Some(tx) = tx {
            tx.commit()?;
        }
        Ok(merge(&parts))
    }

    /// A sum over everything recorded so far of something still growing (an agent's spend), in
    /// one snapshot. `read` gets the start (`None`: from the beginning, rolled-up spend
    /// included) and the end in epoch ms. What lies before the settled horizon is kept under
    /// `what` as one value, and only what settled since is added to it when the horizon moves
    /// on. Read again from the beginning when the settled generation or the prices moved.
    pub(super) fn settled_running<T: Copy + 'static>(
        &self,
        what: &str,
        read: impl Fn(&Connection, Option<i64>, i64) -> anyhow::Result<T>,
        add: fn(T, T) -> T,
    ) -> anyhow::Result<T> {
        const WHOLE: Piece = (i64::MIN, i64::MAX);
        let h = ms(horizon(self.now()));
        let tx = if self.conn.is_autocommit() {
            Some(self.conn.unchecked_transaction()?)
        } else {
            None
        };
        let c: &Connection = &self.conn;
        self.parts.under(stamp(c)?);
        let at = Instant::now();
        let kept = self.parts.get::<(i64, T)>(what, WHOLE, at);
        let old = match kept.as_deref() {
            Some((until, v)) if *until == h => *v,
            grown => {
                let from = grown.filter(|(until, _)| *until < h);
                let v = match from {
                    Some((until, v)) => add(*v, read(c, Some(*until), h)?),
                    None => read(c, None, h)?,
                };
                let read_now = Span {
                    start: from.map_or(DateTime::<Utc>::MIN_UTC, |(until, _)| from_ms(*until)),
                    end: from_ms(h),
                };
                if !pending(c, read_now)? {
                    self.parts.put(what, WHOLE, Rc::new((h, v)), at);
                }
                v
            }
        };
        let v = add(old, read(c, Some(h), i64::MAX)?);
        if let Some(tx) = tx {
            tx.commit()?;
        }
        Ok(v)
    }

    /// What figures of old spend were read under: they stand while this is the same.
    pub fn spend_stamp(&self) -> anyhow::Result<Stamp> {
        Ok(stamp(&self.conn)?)
    }

    /// The sum over one piece: kept, or read (a long one from shorter ones), and kept from now
    /// on when `keep`.
    fn piece<T: 'static>(
        &self,
        c: &Connection,
        sum: &Sum<T>,
        p: Piece,
        keep: bool,
        at: Instant,
    ) -> anyhow::Result<Rc<T>> {
        let (start, end) = p;
        let on_grid = start.rem_euclid(BUCKET_MS) == 0 && end.rem_euclid(BUCKET_MS) == 0;
        if on_grid && let Some(v) = self.parts.get(sum.what, p, at) {
            return Ok(v);
        }
        let span = Span {
            start: from_ms(start),
            end: from_ms(end),
        };
        let shorter = (end - start > READ_AT_ONCE)
            .then(|| PIECES.into_iter().rev().find(|l| *l < end - start))
            .flatten();
        let v = Rc::new(if let Some(l) = shorter {
            let parts = (start..end)
                .step_by(l as usize)
                .map(|t| self.piece(c, sum, (t, t + l), false, at))
                .collect::<anyhow::Result<Vec<_>>>()?;
            (sum.merge)(&parts)
        } else {
            (sum.read)(c, span)?
        });
        if keep && on_grid && !pending(c, span)? {
            self.parts.put(sum.what, p, v.clone(), at);
        }
        Ok(v)
    }
}

/// Rows by key (counts, tokens and costs add up; a label is the larger of the two, as the
/// queries' `MAX(...)` labels are), most expensive first, like the queries order them.
pub(super) fn merge_rows(parts: &[Rc<Vec<Row>>]) -> Vec<Row> {
    let mut by_key: BTreeMap<&str, Row> = BTreeMap::new();
    for r in parts.iter().flat_map(|p| p.iter()) {
        match by_key.get_mut(r.key.as_str()) {
            Some(acc) => add_row(acc, r),
            None => {
                by_key.insert(&r.key, r.clone());
            }
        }
    }
    let mut out: Vec<Row> = by_key.into_values().collect();
    out.sort_by(|a, b| b.cost.total_cmp(&a.cost));
    out
}

fn add_row(acc: &mut Row, r: &Row) {
    acc.requests += r.requests;
    acc.usage.add(&r.usage);
    acc.cost += r.cost;
    acc.unpriced += r.unpriced;
    acc.pending += r.pending;
    if r.label > acc.label {
        acc.label.clone_from(&r.label);
    }
}

/// One total (`parts` is never empty).
pub(super) fn merge_totals(parts: &[Rc<Row>]) -> Row {
    let mut acc = (*parts[0]).clone();
    for p in &parts[1..] {
        add_row(&mut acc, p);
    }
    acc
}

pub(super) fn merge_costs(parts: &[Rc<f64>]) -> f64 {
    parts.iter().map(|c| **c).sum()
}

/// Quarter-hour sums by bucket (one a part cuts in two adds up).
pub(super) fn merge_buckets(parts: &[Rc<Vec<BucketRow>>]) -> Vec<BucketRow> {
    let mut by: BTreeMap<i64, BucketRow> = BTreeMap::new();
    for b in parts.iter().flat_map(|p| p.iter()) {
        match by.get_mut(&b.0) {
            Some(acc) => {
                acc.1 += b.1;
                acc.2.add(&b.2);
                acc.3 += b.3;
                acc.4 += b.4;
                acc.5 += b.5;
            }
            None => {
                by.insert(b.0, *b);
            }
        }
    }
    by.into_values().collect()
}

/// Costs by position in a series.
pub(super) fn merge_series(parts: &[Rc<Vec<(usize, f64)>>]) -> Vec<(usize, f64)> {
    let mut by: BTreeMap<usize, f64> = BTreeMap::new();
    for (i, c) in parts.iter().flat_map(|p| p.iter()) {
        *by.entry(*i).or_default() += c;
    }
    by.into_iter().collect()
}

/// Matrix cells by (first key, second key), in key order.
pub(super) fn merge_cells(parts: &[Rc<Vec<Cell>>]) -> Vec<Cell> {
    let mut by: BTreeMap<(&str, &str), (&str, f64)> = BTreeMap::new();
    for (ka, la, kb, c) in parts.iter().flat_map(|p| p.iter()) {
        let e = by.entry((ka, kb)).or_insert((la, 0.0));
        e.1 += c;
        e.0 = e.0.max(la);
    }
    by.into_iter()
        .map(|((ka, kb), (la, c))| (ka.into(), la.into(), kb.into(), c))
        .collect()
}

/// Counts by (first, second), largest first.
pub(super) fn merge_counts(parts: &[Rc<Vec<Count>>]) -> Vec<Count> {
    let mut by: BTreeMap<(&str, &str), u64> = BTreeMap::new();
    for (a, b, n) in parts.iter().flat_map(|p| p.iter()) {
        *by.entry((a, b)).or_default() += n;
    }
    let mut out: Vec<Count> = by
        .into_iter()
        .map(|((a, b), n)| (a.into(), b.into(), n))
        .collect();
    out.sort_by_key(|x| std::cmp::Reverse(x.2));
    out
}

/// Rows of requests, one part after the other.
pub(super) fn merge_lists<R: Clone>(parts: &[Rc<Vec<R>>]) -> Vec<R> {
    parts.iter().flat_map(|p| p.iter().cloned()).collect()
}

/// Requests in `span` still waiting for a price: their cost is not known yet.
fn pending(c: &Connection, span: Span) -> rusqlite::Result<bool> {
    c.prepare_cached(
        "SELECT 1 FROM requests INDEXED BY requests_pending WHERE priced IS NULL AND ts >= ?1 AND ts < ?2 LIMIT 1",
    )?
    .exists(params![ms(span.start), ms(span.end)])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::pricing::PriceBook;
    use crate::index::query::{Dim, Filter, buckets_on, matrix_on, series_on, spend_by_on};
    use crate::index::scenarios::{World, assistant, owner};
    use chrono::TimeZone;

    fn ts(t: DateTime<Utc>) -> String {
        t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    fn dense(series: Vec<(usize, f64)>, n: usize) -> Vec<f64> {
        let mut out = vec![0.0; n];
        for (i, c) in series {
            out[i] = c;
        }
        out
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-9 * a.abs().max(b.abs()).max(1e-3)
    }

    /// What the dashboard asks for, read once over the whole span (the old way) and through the
    /// kept settled parts: every number is the same, on a first read, a second one (kept parts),
    /// after a late request (the settled generation moves) and after a new one.
    #[test]
    fn kept_settled_parts_add_up_to_one_read() {
        let w = World::new(&["work"]);
        let now = Utc::now();
        let models = ["claude-sonnet-5-5", "claude-opus-5-5", "claude-mystery-1"];
        let cwds = ["/w/shop", "/w/docs"];
        let line = |i: i64, t: DateTime<Utc>| {
            assistant(
                &format!("m{i}"),
                &ts(t),
                models[i as usize % 3],
                cwds[i as usize % 2],
                (100 + i as u64, 40),
                &[],
            )
        };
        let mut lines = vec![owner("acc-a")];
        lines.extend((0..300).map(|i| line(i, now - Duration::minutes(9 * i + 1))));
        w.append("work", "s1", &lines);
        let mut idx = w.index("i.sqlite");
        let book = PriceBook::builtin();
        w.refresh(&mut idx, &[], &book);
        let span = Span {
            start: quarter_floor(now - Duration::days(1)),
            end: now + Duration::seconds(60),
        };
        let f = Filter::default();
        let check = |idx: &Index, when: &str| {
            assert!(matches!(split(span, Utc::now()), (Some(_), Some(_))));
            let c = &idx.conn;
            for dim in [Dim::Project, Dim::Model] {
                let one = spend_by_on(c, dim, span, &f, Utc::now()).unwrap();
                let two = idx.spend_by(dim, span, &f).unwrap();
                assert_eq!(one.len(), two.len(), "{when} {dim:?}");
                for (a, b) in one.iter().zip(&two) {
                    assert_eq!((&a.key, &a.label), (&b.key, &b.label), "{when} {dim:?}");
                    assert_eq!(
                        (a.requests, a.unpriced, a.pending),
                        (b.requests, b.unpriced, b.pending)
                    );
                    assert_eq!(a.usage.input, b.usage.input, "{when} {dim:?}");
                    assert!(
                        close(a.cost, b.cost),
                        "{when} {dim:?}: {} vs {}",
                        a.cost,
                        b.cost
                    );
                }
            }
            let one = crate::index::archive::read(c, span, false, Utc::now(), |c, p| {
                super::super::query::total_on(c, p, &f)
            })
            .unwrap();
            let two = idx.total(span, &f).unwrap();
            assert_eq!(
                (one.requests, one.unpriced),
                (two.requests, two.unpriced),
                "{when}"
            );
            assert!(
                close(one.cost, two.cost),
                "{when}: {} vs {}",
                one.cost,
                two.cost
            );
            let one = matrix_on(c, Dim::Project, Dim::Model, span, &f, Utc::now()).unwrap();
            let two = idx.matrix(Dim::Project, Dim::Model, span, &f).unwrap();
            assert_eq!(one.len(), two.len(), "{when}");
            for (a, b) in one.iter().zip(&two) {
                assert_eq!((&a.1, &a.2), (&b.0, &b.1), "{when}");
                assert!(close(a.3, b.2), "{when}");
            }
            let one = buckets_on(c, span, &f, Utc::now()).unwrap();
            let two = idx.buckets(span, &f).unwrap();
            assert_eq!(one.len(), two.len(), "{when}");
            for (a, b) in one.iter().zip(&two) {
                assert_eq!((a.0, a.1), (b.0, b.1), "{when}");
                assert!(close(a.3, b.3), "{when}");
            }
            let one = series_on(c, span, ms(span.start), HOUR_MS, &f, Utc::now()).unwrap();
            let one = dense(one, 25);
            let two = idx.spend_series(span, 60, &f).unwrap();
            assert_eq!(one.len(), two.len(), "{when}");
            assert!(one.iter().zip(&two).all(|(a, b)| close(*a, *b)), "{when}");
            let since = now - Duration::hours(20);
            let one: f64 = c
                .query_row(
                    "SELECT TOTAL(cost) FROM requests WHERE ts >= ?1",
                    [ms(since)],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(close(one, idx.spend_since(since).unwrap()), "{when}");
            let start = now - Duration::minutes(60);
            let mut one: Vec<(i64, String, f64)> = c
                .prepare("SELECT (ts - ?1) / 60000, model, TOTAL(cost) FROM requests WHERE ts >= ?1 GROUP BY 1, 2")
                .unwrap()
                .query_map([ms(start)], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            let hour_from = start + Duration::seconds(25);
            let burn = idx.spend_per_minute_by_model(start, hour_from).unwrap();
            let mut two = burn.minutes;
            let mut hour_one: Vec<(String, f64)> = c
                .prepare("SELECT model, TOTAL(cost) FROM requests WHERE ts >= ?1 GROUP BY 1")
                .unwrap()
                .query_map([ms(hour_from)], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            let mut hour_two = burn.hour;
            hour_one.sort_by(|a, b| a.0.cmp(&b.0));
            hour_two.sort_by(|a, b| a.0.cmp(&b.0));
            assert_eq!(hour_one.len(), hour_two.len(), "{when}");
            for (a, b) in hour_one.iter().zip(&hour_two) {
                assert_eq!(a.0, b.0, "{when}");
                assert!(close(a.1, b.1), "{when}");
            }
            one.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
            two.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
            assert_eq!(one.len(), two.len(), "{when}");
            for (a, b) in one.iter().zip(&two) {
                assert_eq!((a.0, &a.1), (b.0, &b.1), "{when}");
                assert!(close(a.2, b.2), "{when}");
            }
        };
        check(&idx, "first read");
        assert!(idx.parts.kept.borrow().len > 0, "settled parts are kept");
        check(&idx, "kept parts");
        // A request from three hours ago written only now: settled spend changed.
        w.append("work", "s1", &[line(1000, now - Duration::hours(3))]);
        w.refresh(&mut idx, &[], &book);
        check(&idx, "late request");
        w.append("work", "s1", &[line(1001, Utc::now())]);
        w.refresh(&mut idx, &[], &book);
        check(&idx, "new request");
    }

    /// A kept sum asked again later with a later span end (the limit curve: a fixed window
    /// start, `end = now + 1s` every minute) reads what a fresh read of that span gives, length
    /// included: the kept part was summed for the first call's end.
    #[test]
    fn kept_parts_follow_a_later_span_end() {
        let w = World::new(&["work"]);
        let now = Utc::now();
        let mut lines = vec![owner("acc-a")];
        lines.extend((0..120).map(|i| {
            assistant(
                &format!("m{i}"),
                &ts(now - Duration::minutes(2 * i + 1)),
                "claude-sonnet-5-5",
                "/w/shop",
                (100 + i as u64, 40),
                &[],
            )
        }));
        w.append("work", "s1", &lines);
        let mut idx = w.index("i.sqlite");
        w.refresh(&mut idx, &[], &PriceBook::builtin());
        let start = quarter_floor(now - Duration::hours(3));
        let f = Filter::default();
        for later in [0, 5, 9] {
            let span = Span {
                start,
                end: now + Duration::seconds(1) + Duration::minutes(later),
            };
            let n = ((ms(span.end) - ms(start)) as f64 / 60_000.0).ceil() as usize;
            let fresh = series_on(&idx.conn, span, ms(start), 60_000, &f, Utc::now()).unwrap();
            let fresh = dense(fresh, n);
            let kept = idx.spend_series(span, 1, &f).unwrap();
            assert_eq!(kept.len(), fresh.len(), "{later} min later");
            assert!(
                kept.iter().zip(&fresh).all(|(a, b)| close(*a, *b)),
                "{later} min later"
            );
            let one = crate::index::archive::read(&idx.conn, span, false, Utc::now(), |c, p| {
                super::super::query::total_on(c, p, &f)
            })
            .unwrap();
            assert!(close(one.cost, idx.total(span, &f).unwrap().cost));
        }
    }

    /// Old requests that get their account only later (the seat's login became known after
    /// they were indexed) change an account's settled spend: a kept total must not keep the
    /// old value.
    #[test]
    fn a_late_account_moves_the_settled_totals() {
        use crate::index::SeatInfo;
        use crate::index::scenarios::account;
        let w = World::new(&["work"]);
        let now = Utc::now();
        let line = |id: &str, t: DateTime<Utc>| {
            assistant(id, &ts(t), "claude-sonnet-5-5", "/w/shop", (5000, 400), &[])
        };
        // No owner record and no known login: the request has no account yet.
        w.append("work", "s1", &[line("m1", now - Duration::hours(3))]);
        let mut idx = w.index("i.sqlite");
        let book = PriceBook::builtin();
        w.refresh(&mut idx, &[], &book);
        let span = Span {
            start: now - Duration::hours(6),
            end: now - Duration::hours(1),
        };
        assert_eq!(idx.settled_total("acc-a", span, now).unwrap(), 0.0);
        // The seat's login is known now (no time it was recorded at); a new response arrives.
        let mut login = account("acc-a", "2026-01-01T00:00:00Z");
        login.profile_fetched_at = None;
        let info = [SeatInfo {
            seat: Default::default(),
            label: "work".into(),
            account: Some(login),
            switched_at: None,
            utilization: None,
        }];
        w.append("work", "s1", &[line("m2", now)]);
        w.refresh(&mut idx, &info, &book);
        let fresh = crate::index::archive::read(&idx.conn, span, true, Utc::now(), |c, p| {
            let f = Filter {
                account: Some(crate::core::ids::AccountId::new("acc-a")),
                ..Default::default()
            };
            super::super::query::total_on(c, p, &f)
        })
        .unwrap()
        .cost;
        assert!(fresh > 0.0);
        assert!(close(idx.settled_total("acc-a", span, now).unwrap(), fresh));
    }

    #[test]
    fn the_horizon_is_a_quarter_hour_at_least_fifteen_minutes_old() {
        let now = Utc.with_ymd_and_hms(2026, 3, 2, 10, 7, 30).unwrap();
        assert_eq!(
            horizon(now),
            Utc.with_ymd_and_hms(2026, 3, 2, 9, 45, 0).unwrap()
        );
        let on = Utc.with_ymd_and_hms(2026, 3, 2, 10, 0, 0).unwrap();
        assert_eq!(
            horizon(on),
            Utc.with_ymd_and_hms(2026, 3, 2, 9, 45, 0).unwrap()
        );
        assert!(horizon(now) <= now - Duration::milliseconds(super::super::SETTLED_AFTER_MS));
    }

    #[test]
    fn a_span_is_cut_at_the_horizon() {
        let now = Utc.with_ymd_and_hms(2026, 3, 2, 10, 7, 30).unwrap();
        let h = horizon(now);
        let span = |start, end| Span { start, end };
        let week = now - Duration::days(7);
        assert_eq!(
            split(span(week, now), now),
            (Some(span(week, h)), Some(span(h, now)))
        );
        assert_eq!(split(span(h, now), now), (None, Some(span(h, now))));
        assert_eq!(split(span(week, h), now), (Some(span(week, h)), None));
    }

    #[test]
    fn pieces_cover_the_span_once_on_the_grid() {
        let day = 24 * HOUR_MS;
        let t0 = 20_500 * day;
        for (start, end) in [
            (t0, t0 + 30 * day),
            (t0 + 7 * BUCKET_MS, t0 + 30 * day + 5 * BUCKET_MS),
            (t0 + 1, t0 + 2),
            (t0 + 1, t0 + 7 * day + 17),
            (t0 - 1, t0 + BUCKET_MS + 1),
            (t0, t0),
        ] {
            let cut = pieces(start, end);
            let mut t = start;
            for (a, b) in &cut {
                assert_eq!(*a, t, "no gap, no overlap");
                assert!(a < b);
                let len = b - a;
                assert!(
                    (PIECES.contains(&len) && a % len == 0) || len < BUCKET_MS,
                    "{a}..{b}"
                );
                t = *b;
            }
            assert_eq!(t, end);
            // At most a run of each length at each end, whatever the span.
            assert!(cut.len() <= 2 * (12 + 8 + 16) + 2, "{}", cut.len());
        }
    }

    /// 40 days of a request every 20 minutes, read at a fixed `now`, and how long the spans
    /// each sum reads are.
    struct Days {
        w: World,
        idx: Index,
        now: DateTime<Utc>,
    }

    fn forty_days() -> Days {
        let w = World::new(&["work"]);
        let now = Utc.with_ymd_and_hms(2026, 11, 20, 13, 7, 0).unwrap();
        let mut lines = vec![owner("acc-a")];
        lines.extend((0..40 * 72).rev().map(|i| {
            let model = ["claude-sonnet-5-5", "claude-opus-5-5"][i as usize % 2];
            let cwd = ["/w/shop", "/w/docs", "/w/site"][i as usize % 3];
            let t = now - Duration::minutes(20 * i + 1);
            assistant(
                &format!("m{i}"),
                &ts(t),
                model,
                cwd,
                (100 + i as u64, 40),
                &[],
            )
        }));
        w.append("work", "s1", &lines);
        let mut idx = w.index("i.sqlite");
        idx.set_now(now);
        w.refresh(&mut idx, &[], &PriceBook::builtin());
        Days { w, idx, now }
    }

    impl Days {
        /// Counts requests over `span` under `what`: the count, and the spans it read.
        fn count(&self, what: &str, span: Span) -> (i64, Vec<Duration>) {
            let read = RefCell::new(Vec::new());
            let n = self
                .idx
                .settled_read(
                    what,
                    span,
                    |c, s| {
                        read.borrow_mut().push(s.end - s.start);
                        Ok(vec![count(c, s)])
                    },
                    merge_lists,
                )
                .unwrap()
                .into_iter()
                .sum();
            (n, read.into_inner())
        }

        fn last(&self, days: i64) -> Span {
            Span {
                start: quarter_floor(self.now - Duration::days(days)),
                end: self.now,
            }
        }
    }

    fn count(c: &Connection, s: Span) -> i64 {
        c.query_row(
            "SELECT COUNT(*) FROM requests WHERE ts >= ?1 AND ts < ?2",
            [ms(s.start), ms(s.end)],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// The dashboard on "last 30d": when the horizon moves on by a quarter hour, the month is
    /// not read again (it was, with a sort in a temporary file of tens of MB for every sum),
    /// and no single read spans more than three hours.
    #[test]
    fn a_rolling_month_reads_only_what_is_new() {
        let mut d = forty_days();
        let (n, read) = d.count("n", d.last(30));
        assert_eq!(n, count(&d.idx.conn, d.last(30)));
        assert!(read.iter().all(|l| *l <= Duration::hours(3)), "{read:?}");
        let mut total = Duration::zero();
        for _ in 0..96 {
            d.now += Duration::minutes(15);
            d.idx.set_now(d.now);
            let (n, read) = d.count("n", d.last(30));
            assert_eq!(n, count(&d.idx.conn, d.last(30)), "{}", d.now);
            total += read.into_iter().sum();
        }
        // A day of passes: the open half hour each time (48 h), and the pieces of the day that
        // ended and of the one the start moved through, a few times each. Reading the month
        // each time is 69,000 hours.
        assert!(total < Duration::hours(48 + 5 * 24), "{total}");
    }

    /// Sums whose start is never the same twice ("since one hour ago", to the millisecond) must
    /// not push the kept ones out: the week per seat did, and everything was read again.
    #[test]
    fn odd_spans_push_nothing_out_and_keep_their_middle() {
        let d = forty_days();
        d.count("month", d.last(30));
        for i in 0..200 {
            let start = d.now - Duration::days(7) + Duration::milliseconds(1 + 30 * i);
            let odd = Span { start, end: d.now };
            let (n, read) = d.count("odd", odd);
            assert_eq!(n, count(&d.idx.conn, odd));
            if i > 0 {
                let sum: Duration = read.into_iter().sum();
                assert!(sum < Duration::hours(1), "{sum}");
            }
        }
        let (_, read) = d.count("month", d.last(30));
        assert_eq!(read.len(), 1, "only the open part: {read:?}");
    }

    #[test]
    fn parts_nobody_asks_for_are_dropped_and_the_number_kept_is_bounded() {
        let p = Parts::default();
        let t0 = Instant::now();
        let len = || p.kept.borrow().len;
        p.put("old", (0, 1), Rc::new(1i64), t0);
        p.put("used", (0, 1), Rc::new(2i64), t0);
        let later = t0 + UNUSED_AFTER / 2;
        assert_eq!(p.get::<i64>("used", (0, 1), later).as_deref(), Some(&2));
        p.put("new", (0, 1), Rc::new(3i64), t0 + UNUSED_AFTER);
        assert!(p.get::<i64>("old", (0, 1), later).is_none());
        assert!(p.get::<i64>("used", (0, 1), later).is_some());
        assert_eq!(len(), 2);
        let at = |i: usize| t0 + UNUSED_AFTER + std::time::Duration::from_micros(i as u64);
        for i in 0..2 * MAX_PARTS {
            p.put("many", (i as i64, 0), Rc::new(0i64), at(i));
            assert!(len() <= MAX_PARTS);
        }
        let newest = (2 * MAX_PARTS as i64 - 1, 0);
        assert!(p.get::<i64>("many", newest, later).is_some());
        // Another stamp: nothing read before counts.
        p.under((Some("2".into()), None));
        assert_eq!(len(), 0);
    }

    /// "Last 30d" reaches rolled-up spend: the pieces read raw rows, rollups or both, and add
    /// up to one read of the whole span, before and after a compaction, as does "all".
    #[test]
    fn a_month_across_the_archive_adds_up() {
        use crate::index::compact::CompactOpts;
        let mut d = forty_days();
        let f = Filter::default();
        let check = |d: &Days, when: &str| {
            let all = Span {
                start: DateTime::<Utc>::MIN_UTC,
                end: d.now,
            };
            for span in [d.last(30), d.last(30).previous(), all] {
                for dim in [Dim::Project, Dim::Model, Dim::Seat, Dim::Account] {
                    let one = spend_by_on(&d.idx.conn, dim, span, &f, d.now).unwrap();
                    let two = d.idx.spend_by(dim, span, &f).unwrap();
                    assert_eq!(one.len(), two.len(), "{when} {dim:?}");
                    for a in &one {
                        let b = two.iter().find(|b| b.key == a.key).unwrap();
                        assert_eq!((&a.label, a.requests), (&b.label, b.requests), "{when}");
                        assert_eq!(a.usage, b.usage, "{when} {dim:?}");
                        assert!(close(a.cost, b.cost), "{when} {dim:?}");
                    }
                }
                let one = matrix_on(&d.idx.conn, Dim::Project, Dim::Model, span, &f, d.now);
                let two = d.idx.matrix(Dim::Project, Dim::Model, span, &f).unwrap();
                for (a, b) in one.unwrap().iter().zip(&two) {
                    assert_eq!((&a.1, &a.2), (&b.0, &b.1), "{when}");
                    assert!(close(a.3, b.2), "{when}");
                }
            }
        };
        check(&d, "raw");
        let report = d
            .idx
            .compact(&CompactOpts {
                keep_raw_days: 14,
                now: d.now,
                prices: &PriceBook::builtin(),
                seats: &d.w.seats,
                max_chunks: None,
            })
            .unwrap();
        assert!(report.requests > 0);
        check(&d, "compacted, parts kept from before");
        d.idx.parts = Parts::default();
        check(&d, "compacted");
    }

    /// A long session's and an agent's totals (every second while it writes) read only what is
    /// new, and stay what a fresh read gives: as time goes on, with a request of old times
    /// written late, and after a compaction.
    #[test]
    fn running_totals_read_only_what_is_new() {
        use crate::core::ids::SessionId;
        use crate::index::compact::CompactOpts;
        use crate::index::live::AgentKey;
        let mut d = forty_days();
        let (seat, session) = (d.w.id("work"), SessionId::new("s1"));
        let fresh = |d: &Days| -> (i64, f64) {
            let raw = "SELECT COUNT(*), TOTAL(cost) FROM requests";
            let rolled = "SELECT TOTAL(requests), TOTAL(cost) FROM agent_rollup";
            let get = |sql: &str| {
                let row = |r: &rusqlite::Row| Ok((r.get::<_, f64>(0)?, r.get::<_, f64>(1)?));
                d.idx.conn.query_row(sql, [], row).unwrap()
            };
            let (a, b) = (get(&raw.replace("COUNT(*)", "TOTAL(1)")), get(rolled));
            ((a.0 + b.0) as i64, a.1 + b.1)
        };
        let check = |d: &Days, when: &str| {
            let key = AgentKey {
                seat: &seat,
                session_id: &session,
                agent_id: "",
            };
            let (n, cost) = fresh(d);
            let (got_n, got) = d.idx.agent_totals(key).unwrap();
            assert_eq!(got_n as i64, n, "{when}");
            assert!(close(got, cost), "{when}: {got} vs {cost}");
            let got = d.idx.session_total(&seat, &session).unwrap();
            assert!(close(got, cost), "{when}: {got} vs {cost}");
        };
        let book = PriceBook::builtin();
        let line = |id: &str, t: DateTime<Utc>| {
            assistant(id, &ts(t), "claude-sonnet-5-5", "/w/shop", (900, 90), &[])
        };
        check(&d, "first");
        for i in 0..12 {
            d.now += Duration::minutes(10);
            d.idx.set_now(d.now);
            d.w.append("work", "s1", &[line(&format!("n{i}"), d.now)]);
            d.w.refresh(&mut d.idx, &[], &book);
            check(&d, "going on");
        }
        d.w.append("work", "s1", &[line("late", d.now - Duration::days(3))]);
        d.w.refresh(&mut d.idx, &[], &book);
        check(&d, "late request");
        d.idx
            .compact(&CompactOpts {
                keep_raw_days: 14,
                now: d.now,
                prices: &book,
                seats: &d.w.seats,
                max_chunks: None,
            })
            .unwrap();
        check(&d, "compacted, kept from before");
        d.idx.parts = Parts::default();
        check(&d, "compacted");

        // What is read: the whole once, then from where the last call settled.
        let read = RefCell::new(Vec::new());
        let ask = |d: &Days| {
            let one = |_: &Connection, from: Option<i64>, to: i64| {
                read.borrow_mut().push((from, to));
                Ok(1)
            };
            d.idx.settled_running("n", one, |a, b| a + b).unwrap();
            read.take()
        };
        let h = |d: &Days| ms(horizon(d.now));
        let h0 = h(&d);
        assert_eq!(ask(&d), [(None, h0), (Some(h0), i64::MAX)]);
        assert_eq!(ask(&d), [(Some(h0), i64::MAX)]);
        d.now += Duration::minutes(15);
        d.idx.set_now(d.now);
        let h1 = h(&d);
        assert_eq!(ask(&d), [(Some(h0), h1), (Some(h1), i64::MAX)]);
    }

    /// The latest finished tool call: read from the latest calls once an answer is known, and
    /// never earlier than that answer.
    #[test]
    fn the_last_tool_done_is_found_among_the_latest_calls() {
        use crate::core::ids::SessionId;
        use crate::index::live::AgentKey;
        let d = forty_days();
        let (seat, session) = (d.w.id("work"), SessionId::new("s1"));
        for i in 0..500 {
            d.idx
                .conn
                .execute(
                    "INSERT INTO tool_calls(id, msg_id, seat, session_id, agent_id, ts, name, done_ts)
                     VALUES (?1, 'm0', ?2, 's1', '', ?3, 'Bash', ?4)",
                    params![format!("t{i}"), seat, 1000 * i, 1000 * i + 500],
                )
                .unwrap();
        }
        let key = AgentKey {
            seat: &seat,
            session_id: &session,
            agent_id: "",
        };
        assert_eq!(d.idx.last_tool_done(key, None).unwrap(), Some(499_500));
        let known = Some(499_500);
        assert_eq!(d.idx.last_tool_done(key, known).unwrap(), known);
        // A long call among the latest ones ends now.
        let end = "UPDATE tool_calls SET done_ts = 900000 WHERE id = 't400'";
        d.idx.conn.execute(end, []).unwrap();
        assert_eq!(d.idx.last_tool_done(key, known).unwrap(), Some(900_000));
        assert_eq!(
            d.idx.last_tool_done(key, Some(950_000)).unwrap(),
            Some(950_000)
        );
    }

    /// Labels kept with a sum change it when they change: a seat's name, an account's. The new
    /// names sort before the old ones: rows added up show the larger label, so a stale kept one
    /// would win.
    #[test]
    fn a_new_name_reaches_the_kept_sums() {
        use crate::index::SeatInfo;
        use crate::index::scenarios::account;
        let mut d = forty_days();
        let f = Filter::default();
        let label = |d: &Days, dim| {
            let rows = d.idx.spend_by(dim, d.last(7), &f).unwrap();
            assert_eq!(rows.len(), 1);
            rows[0].label.clone()
        };
        assert_eq!(label(&d, Dim::Seat), "work");
        d.w.seats[0].label = "office".into();
        let named = |email: &str| {
            let mut a = account("acc-a", "2026-01-01T00:00:00Z");
            a.email = Some(email.into());
            [SeatInfo {
                seat: Default::default(),
                label: "office".into(),
                account: Some(a),
                switched_at: None,
                utilization: None,
            }]
        };
        let book = PriceBook::builtin();
        d.w.refresh(&mut d.idx, &[], &book);
        assert_eq!(label(&d, Dim::Seat), "office");
        d.w.refresh(&mut d.idx, &named("b@example.com"), &book);
        assert_eq!(label(&d, Dim::Account), "b@example.com");
        d.w.refresh(&mut d.idx, &named("a@example.com"), &book);
        assert_eq!(label(&d, Dim::Account), "a@example.com");
        // Nothing new: nothing is read again.
        let generation = |d: &Days| schema::meta(&d.idx.conn, "settled_gen").unwrap();
        let before = generation(&d);
        d.w.refresh(&mut d.idx, &named("a@example.com"), &book);
        assert_eq!(generation(&d), before);
    }

    /// Two seats hold one account, and only one has seen its new name: the profile fetched last
    /// names it, whichever seat comes first, and the kept sums stand from one refresh to the
    /// next (each seat used to write its own name, every second).
    #[test]
    fn two_seats_of_one_account_do_not_rename_it_in_turns() {
        use crate::index::SeatInfo;
        use crate::index::scenarios::{account, dump};
        let mut d = forty_days();
        let info = |label: &str, fetched: &str, email: &str| {
            let mut a = account("acc-a", fetched);
            a.email = Some(email.into());
            SeatInfo {
                seat: crate::core::ids::SeatId::from_stored(format!("seat-{label}")),
                label: label.into(),
                account: Some(a),
                switched_at: None,
                utilization: None,
            }
        };
        let old = info("one", "2026-01-01T00:00:00Z", "old@example.com");
        let new = info("two", "2026-01-02T00:00:00Z", "new@example.com");
        let book = PriceBook::builtin();
        for seats in [[old.clone(), new.clone()], [new, old]] {
            d.w.refresh(&mut d.idx, &seats, &book);
            let before = schema::meta(&d.idx.conn, "settled_gen").unwrap();
            for _ in 0..3 {
                d.w.refresh(&mut d.idx, &seats, &book);
            }
            let after = schema::meta(&d.idx.conn, "settled_gen").unwrap();
            assert_eq!(after, before, "nothing changed");
            let names = dump(&d.idx, "SELECT email FROM accounts WHERE email IS NOT NULL");
            assert!(names.len() == 1 && names[0].contains("new@"), "{names:?}");
        }
    }

    /// A refresh that failed before pricing leaves requests without a cost; the next one prices
    /// them, and the agent's figures kept meanwhile must be read again.
    #[test]
    fn pricing_what_a_failed_refresh_left_marks_its_agents() {
        use crate::core::ids::SessionId;
        use crate::index::live::AgentKey;
        let mut d = forty_days();
        let (seat, session) = (d.w.id("work"), SessionId::new("s1"));
        let key = AgentKey {
            seat: &seat,
            session_id: &session,
            agent_id: "",
        };
        let book = PriceBook::builtin();
        let seq = d.idx.agent_seq(key);
        d.idx.price_all(&book).unwrap();
        assert_eq!(d.idx.agent_seq(key), seq, "nothing to price");
        let left = format!("UPDATE requests SET {}", schema::unpriced_sql());
        d.idx.conn.execute(&left, []).unwrap();
        d.idx.price_all(&book).unwrap();
        assert!(d.idx.agent_seq(key) > seq);
        // It runs every second: only the unpriced requests are looked at.
        let sql = format!(
            "EXPLAIN QUERY PLAN {}",
            super::super::prices::PENDING_AGENTS
        );
        let row = |r: &rusqlite::Row| r.get::<_, String>(3);
        let mut st = d.idx.conn.prepare(&sql).unwrap();
        let plan: Vec<String> = st.query_map([], row).unwrap().map(Result::unwrap).collect();
        let used = |l: &String| l.contains("requests USING INDEX requests_pending");
        assert!(plan.iter().any(used), "{plan:?}");
    }
}
