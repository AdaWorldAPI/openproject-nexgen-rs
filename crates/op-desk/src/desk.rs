//! The desk: the polyfill store (write side) and a Quack catalog (read side)
//! over the same rows, as zammad-desk holds them (`zammad-desk/src/lib.rs`,
//! `Desk`, `deliver`, `read`, `read_all`).
//!
//! Every committed write of the store is journaled as a [`Commit`], rendered
//! by [`polyfill_feed::feed_json`] and applied to the catalog. Display reads
//! are `quack_shadow::rows` calls over the catalog; PostgreSQL is not involved.
//!
//! A seed document has the shape
//!
//! ```json
//! {"seed_time": <ms since the epoch>, "seed": {"<table>": [{"<column>": <cell>, …}, …]}}
//! ```
//!
//! with cells as in [`crate::snapshot`]. Every slice table is fed to the
//! catalog, a table without seed rows as an empty one, so reading it answers
//! no rows instead of being refused as unknown.
//!
//! Writes go through [`Desk::write`]: the store is lent to a polyfill
//! [`Ctx`] for the length of one write (`lifecycle::save`, `Store::insert`,
//! transactions), and every commit it makes is numbered, recorded (when
//! [`Desk::keep_records`] is on) and delivered to the catalog before `write`
//! returns, as zammad-desk's `feed` / `take_records` do. Lending instead of
//! owning a `Ctx` keeps `Desk` `Send`: a `Ctx` holds a `Box<dyn Host>`. The
//! `Ctx` is fresh for every write, so settings and the current user are set by
//! the write itself.

pub use rails_polyfill::NoHost;
use rails_polyfill::{Commit, Ctx, Host, Store, TableChange, TableSpec, Value};
use serde_json::{json, Value as J};

use crate::generated::MODELS;
use crate::snapshot::cell_value;

/// Why a desk could not be built or could not answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeskError {
    /// The seed document is not shaped as described in the module docs.
    Seed(String),
    /// A commit could not be rendered as a feed or applied to the catalog.
    Feed(String),
    /// The catalog refused a read; the refusal is named.
    Refused(String),
    /// A write returned with transactions still open (a `?` between `begin`
    /// and `release`, say). Their writes were undone; how many were open.
    OpenTransaction(u32),
}

impl std::fmt::Display for DeskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeskError::Seed(e) => write!(f, "seed: {e}"),
            DeskError::Feed(e) => write!(f, "feed: {e}"),
            DeskError::Refused(e) => write!(f, "refused: {e}"),
            DeskError::OpenTransaction(n) => {
                write!(
                    f,
                    "a write left {n} transaction(s) open; their writes were undone"
                )
            }
        }
    }
}

impl std::error::Error for DeskError {}

/// The rows a read answered: column names and, per row, one cell per column.
#[derive(Debug, Clone, PartialEq)]
pub struct Rows {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<J>>,
}

impl Rows {
    /// The cell of `row` in column `column`, or `None` when the read has no
    /// such column.
    #[must_use]
    pub fn cell<'a>(&self, row: &'a [J], column: &str) -> Option<&'a J> {
        self.columns
            .iter()
            .position(|c| c == column)
            .and_then(|at| row.get(at))
    }
}

/// The store and the catalog over the same rows.
pub struct Desk {
    store: Store,
    catalog: quack_shadow::Catalog,
    /// Committed writes the catalog has not taken yet, oldest first.
    unfed: Vec<Commit>,
    seed_time: i64,
    /// The clock the next write's `Ctx` is given, milliseconds since the epoch
    /// (`Ctx::now`'s unit).
    clock_ms: i64,
    /// Commits made through [`Desk::write`] so far.
    seq: i64,
    /// Records of commits nobody has taken yet, oldest first.
    records: Vec<J>,
    keep: bool,
}

/// What a write returned, and whether the catalog took its commits.
#[derive(Debug)]
pub struct Written<T, E> {
    /// The write's own result. Its commits are in the store either way.
    pub outcome: Result<T, E>,
    /// `Err` when the catalog refused a commit: the commit stays queued (see
    /// [`Desk::feed`]) and reads lag the store until it is taken.
    pub delivered: Result<(), DeskError>,
}

/// Gives the lent store back to the desk when dropped, a panicking write
/// included, so a failed write never leaves the desk with an empty store. A
/// transaction the write left open is undone first, so the returned store
/// journals the next write.
struct Lent<'a> {
    slot: &'a mut Store,
    ctx: Ctx,
}

impl Drop for Lent<'_> {
    fn drop(&mut self) {
        self.ctx.store.abandon_open();
        std::mem::swap(self.slot, &mut self.ctx.store);
    }
}

/// The spec of a slice table by name.
#[must_use]
pub fn table(name: &str) -> Option<&'static TableSpec> {
    MODELS.iter().map(|m| m.table).find(|t| t.name == name)
}

impl Desk {
    /// A desk over the rows of a seed document. A table or column the slice
    /// does not have is refused.
    pub fn from_seed(doc: &J) -> Result<Desk, DeskError> {
        let seed = doc
            .get("seed")
            .and_then(J::as_object)
            .ok_or_else(|| DeskError::Seed("no seed object".into()))?;
        if let Some(unknown) = seed.keys().find(|k| table(k).is_none()) {
            return Err(DeskError::Seed(format!(
                "table {unknown} is not in the slice"
            )));
        }
        let mut store = Store::default();
        store.journal_commits(true);
        for m in MODELS {
            store.register(m.table);
        }
        for (name, rows) in seed {
            let spec = table(name).expect("checked above");
            let rows = rows
                .as_array()
                .ok_or_else(|| DeskError::Seed(format!("{name} is not a list of rows")))?;
            // `Store::insert` replaces a row with the same id, so a repeated id
            // would silently drop a seed row.
            let mut ids = std::collections::BTreeSet::new();
            for row in rows {
                if let Some(id) = row.get("id").and_then(J::as_i64) {
                    if !ids.insert(id) {
                        return Err(DeskError::Seed(format!("{name}: id {id} appears twice")));
                    }
                }
                let obj = row
                    .as_object()
                    .ok_or_else(|| DeskError::Seed(format!("a row of {name} is not an object")))?;
                let mut pairs: Vec<(&str, Value)> = Vec::with_capacity(obj.len());
                for (column, cell) in obj {
                    let at = spec
                        .index_of(column)
                        .ok_or_else(|| DeskError::Seed(format!("{name}.{column} has no column")))?;
                    let value = cell_value(cell, spec.columns[at].ty)
                        .map_err(|e| DeskError::Seed(format!("{name}.{column}: {e}")))?;
                    pairs.push((column.as_str(), value));
                }
                store
                    .seed(spec, &pairs)
                    .map_err(|e| DeskError::Seed(format!("{name}: {e:?}")))?;
            }
        }
        let mut unfed = store.take_commits();
        // Every slice table reaches the catalog, an empty one as an empty change.
        let fed: Vec<&str> = unfed
            .iter()
            .flat_map(|c| c.tables.iter().map(|t| t.spec.name))
            .collect();
        let empty: Vec<TableChange> = MODELS
            .iter()
            .filter(|m| !fed.contains(&m.table.name))
            .map(|m| TableChange {
                spec: m.table,
                upserts: Vec::new(),
                deletes: Vec::new(),
            })
            .collect();
        if !empty.is_empty() {
            unfed.push(Commit { tables: empty });
        }
        let seed_time = doc.get("seed_time").and_then(J::as_i64).unwrap_or_default();
        let mut desk = Desk {
            store,
            catalog: quack_shadow::Catalog::new(),
            unfed,
            seed_time,
            clock_ms: seed_time,
            seq: 0,
            records: Vec::new(),
            keep: false,
        };
        desk.deliver()?;
        Ok(desk)
    }

    /// Hand every unfed commit to the catalog, oldest first. A commit that
    /// fails stays queued with everything after it.
    fn deliver(&mut self) -> Result<(), DeskError> {
        let mut done = 0;
        let outcome = self.unfed.iter().try_for_each(|commit| {
            let feed =
                polyfill_feed::feed_json(commit).map_err(|e| DeskError::Feed(format!("{e:?}")))?;
            self.catalog
                .apply_feed(&feed)
                .map_err(|e| DeskError::Feed(e.to_string()))?;
            done += 1;
            Ok(())
        });
        self.unfed.drain(..done);
        outcome
    }

    /// How many committed writes the catalog has not taken yet.
    #[must_use]
    pub fn unfed(&self) -> usize {
        self.unfed.len()
    }

    /// Runs one write against the store through a polyfill [`Ctx`] stamped
    /// with the desk clock, then numbers and records the commits it made and
    /// delivers them to the catalog. A write that rolled back leaves no commit,
    /// so it takes no number and leaves no record.
    ///
    /// `Err` only when the write returned with transactions still open: their
    /// writes are undone and nothing of them is kept. Otherwise [`Written`]
    /// carries the write's result and, separately, whether the catalog took
    /// its commits; a refused commit does not undo the write.
    pub fn write<T, E>(
        &mut self,
        host: Box<dyn Host>,
        f: impl FnOnce(&mut Ctx) -> Result<T, E>,
    ) -> Result<Written<T, E>, DeskError> {
        let mut lent = Lent {
            ctx: Ctx::new(host, self.clock_ms),
            slot: &mut self.store,
        };
        std::mem::swap(lent.slot, &mut lent.ctx.store);
        let outcome = f(&mut lent.ctx);
        let now = lent.ctx.now;
        let left_open = lent.ctx.store.abandon_open();
        drop(lent);
        // Commits the write made outside the open transaction are kept.
        self.collect_at(now);
        let delivered = self.deliver();
        if left_open > 0 {
            return Err(DeskError::OpenTransaction(left_open));
        }
        Ok(Written { outcome, delivered })
    }

    /// Numbers the store's new commits, records them when records are kept,
    /// and delivers every unfed commit to the catalog, oldest first.
    pub fn feed(&mut self) -> Result<(), DeskError> {
        self.collect();
        self.deliver()
    }

    fn collect(&mut self) {
        self.collect_at(self.clock_ms);
    }

    /// Numbers and records the store's new commits, stamping records with
    /// `now`, the clock the write that made them ran with.
    fn collect_at(&mut self, now: i64) {
        for commit in self.store.take_commits() {
            self.seq = self.seq.saturating_add(1);
            if self.keep {
                self.records.push(json!({
                    "seq": self.seq,
                    "now": now,
                    "feed": polyfill_feed::feed_json(&commit).unwrap_or(J::Null),
                }));
            }
            self.unfed.push(commit);
        }
    }

    /// Whether commits leave a record for [`Desk::take_records`]. Off by
    /// default. The sequence number advances either way; switching records
    /// off drops the ones not taken yet.
    pub fn keep_records(&mut self, on: bool) {
        self.collect();
        self.keep = on;
        if !on {
            self.records.clear();
        }
    }

    /// One record per commit since the last call, oldest first:
    /// `{"seq": n, "now": <ms>, "feed": <the commit rendered as a feed>}`. A
    /// commit the catalog has not taken yet has its record all the same; one
    /// that cannot be rendered has a `null` feed.
    pub fn take_records(&mut self) -> Vec<J> {
        self.collect();
        std::mem::take(&mut self.records)
    }

    /// Commits made through [`Desk::write`] so far.
    #[must_use]
    pub fn seq(&self) -> i64 {
        self.seq
    }

    /// The clock the next write is stamped with, in milliseconds.
    pub fn set_clock(&mut self, ms: i64) {
        self.clock_ms = ms;
    }

    /// The seed clock, milliseconds since the epoch.
    #[must_use]
    pub fn seed_time(&self) -> i64 {
        self.seed_time
    }

    /// The write-side store (consistency reads inside a write go here, as in
    /// zammad-desk).
    #[must_use]
    pub fn store(&self) -> &Store {
        &self.store
    }

    fn rows_call(&self, call: &J) -> Result<Rows, DeskError> {
        let answer = quack_shadow::rows(&self.catalog, call, false)
            .map_err(|r| DeskError::Refused(format!("{r:?}")))?;
        Ok(Rows {
            columns: answer.columns,
            rows: answer.rows,
        })
    }

    /// Every row of `table`, in its default-scope order (then id), within its
    /// default-scope filters.
    pub fn read_all(&self, table: &str) -> Result<Rows, DeskError> {
        self.rows_call(&rows_call(table, None)?)
    }

    /// The rows of `table` whose `column` equals `value` (`IS NULL` for
    /// `null`), in its default-scope order (then id), within its default-scope
    /// filters.
    pub fn read(&self, table: &str, column: &str, value: J) -> Result<Rows, DeskError> {
        self.rows_call(&rows_call(
            table,
            Some(json!({"table": table, "col": column, "op": "eq", "value": value})),
        )?)
    }

    /// How many rows of `table` its default-scope filters keep (`Model.count`),
    /// answered by the catalog.
    pub fn count(&self, table: &str) -> Result<i64, DeskError> {
        let call = json!({
            "table": table, "terminal": "count", "where": scoped_where(table, None)?,
            "select": null, "order": [], "limit": null, "offset": null,
            "joins": 0, "group": 0, "having": 0, "distinct": false, "from": 0, "lock": 0,
        });
        match quack_shadow::answer(&self.catalog, &call, false) {
            Ok(quack_shadow::Answer::Count(n)) => i64::try_from(n)
                .map_err(|_| DeskError::Refused(format!("{table}: count out of range"))),
            Ok(other) => Err(DeskError::Refused(format!(
                "{table}: {other:?} is not a count"
            ))),
            Err(r) => Err(DeskError::Refused(format!("{r:?}"))),
        }
    }
}

/// The default scope of `table`, refused when part of it was not lowered.
fn scope_of(table: &str) -> Result<Option<&'static crate::scopes::DefaultScope>, DeskError> {
    let scope = crate::scopes::of_table(table);
    if let Some(u) = scope.and_then(|s| s.unlowered.first()) {
        return Err(DeskError::Refused(format!(
            "{table}: default scope `{}` is not lowered ({})",
            u.ruby, u.reason
        )));
    }
    Ok(scope)
}

/// The JSON value of a scope literal.
fn lit_json(l: crate::scopes::Lit) -> J {
    use crate::scopes::Lit;
    match l {
        Lit::Int(i) => json!(i),
        Lit::Str(s) => json!(s),
        Lit::Bool(b) => json!(b),
        Lit::Nil => J::Null,
    }
}

/// The read's own filter ANDed with the default-scope filters of `table`.
pub(crate) fn scoped_where(table: &str, own: Option<J>) -> Result<J, DeskError> {
    use crate::scopes::Op;
    let mut parts: Vec<J> = scope_of(table)?
        .map(|s| s.filters)
        .unwrap_or_default()
        .iter()
        .map(|f| {
            let op = match f.op {
                Op::Eq => "eq",
                Op::Ne => "ne",
            };
            json!({"table": table, "col": f.col, "op": op, "value": lit_json(f.lit)})
        })
        .collect();
    parts.extend(own);
    Ok(match parts.len() {
        0 => J::Null,
        1 => parts.remove(0),
        _ => json!({"op": "and", "args": parts}),
    })
}

/// `ORDER BY` of a read of `table`: the default-scope order, then `id`.
pub(crate) fn scoped_order(table: &str) -> Result<Vec<(&'static str, bool)>, DeskError> {
    use crate::scopes::Dir;
    let mut keys: Vec<(&'static str, bool)> = scope_of(table)?
        .map(|s| s.order)
        .unwrap_or_default()
        .iter()
        .map(|o| (o.col, o.dir == Dir::Asc))
        .collect();
    if !keys.iter().any(|(c, _)| *c == "id") {
        keys.push(("id", true));
    }
    Ok(keys)
}

fn rows_call(table: &str, own: Option<J>) -> Result<J, DeskError> {
    let order: Vec<J> = scoped_order(table)?
        .into_iter()
        .map(|(col, asc)| json!({"table": table, "col": col, "dir": if asc { "asc" } else { "desc" }}))
        .collect();
    Ok(json!({
        "table": table, "terminal": "rows", "where": scoped_where(table, own)?,
        "select": "*", "order": order,
        "limit": null, "offset": null,
        "joins": 0, "group": 0, "having": 0, "distinct": false, "from": 0, "lock": 0,
    }))
}
