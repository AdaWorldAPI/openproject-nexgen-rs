//! A desk written down and built again (`Desk::snapshot` / `Desk::from_snapshot`),
//! and records replayed onto an earlier snapshot (`Desk::replay`): the state
//! directory (S4-P3b) is built from these two.

use op_desk::desk::{Desk, NoHost};
use op_desk::generated::{status, work_package};
use rails_polyfill::lifecycle;
use rails_polyfill::{Halt, Value};
use serde_json::{json, Value as J};

fn demo() -> Desk {
    let doc: J = serde_json::from_str(op_desk::DEMO_SEED).expect("demo seed");
    Desk::from_seed(&doc).expect("demo desk")
}

fn add_status(desk: &mut Desk, name: &str) -> i64 {
    desk.write(Box::new(NoHost), |ctx| {
        let rec = lifecycle::create_bang(
            ctx,
            &status::MODEL,
            &[("name", Value::str(name)), ("position", Value::Int(9))],
        )?;
        Ok::<_, Halt>(rec.id().expect("id"))
    })
    .expect("no transaction left open")
    .outcome
    .expect("saved")
}

#[test]
fn a_snapshot_builds_the_same_desk_again() {
    let mut desk = demo();
    desk.set_clock(1_783_600_000_000);
    let id = add_status(&mut desk, "Blocked");
    let snap = desk.snapshot();
    let again = Desk::from_snapshot(&snap).expect("snapshot loads");
    assert_eq!(again.snapshot(), snap, "the round trip is byte-equal");
    assert_eq!(again.seq(), desk.seq());
    assert_eq!(again.count("statuses"), desk.count("statuses"));
    let rows = again.read("statuses", "id", json!(id)).expect("read");
    assert_eq!(rows.rows.len(), 1, "the catalog was rebuilt from the store");
}

#[test]
fn the_next_id_survives_a_snapshot() {
    let mut desk = demo();
    let first = add_status(&mut desk, "One");
    // Remove the newest row: the next insert must still not reuse its id.
    desk.write(Box::new(NoHost), |ctx| {
        ctx.store.delete(&status::TABLE, first)
    })
    .expect("no transaction left open")
    .outcome
    .expect("deleted");
    let mut again = Desk::from_snapshot(&desk.snapshot()).expect("loads");
    let second = add_status(&mut again, "Two");
    assert!(second > first, "id {second} reuses or precedes {first}");
}

#[test]
fn records_replayed_onto_the_earlier_snapshot_reproduce_the_desk() {
    let mut desk = demo();
    let base = desk.snapshot();
    desk.keep_records(true);
    desk.set_clock(1_783_700_000_000);
    let id = add_status(&mut desk, "Waiting");
    // An update and a delete in one write.
    desk.write(Box::new(NoHost), |ctx| {
        let mut rec = lifecycle::find(ctx, &status::MODEL, id)?.expect("row");
        rec.set_named("name", Value::str("Waiting on customer"));
        lifecycle::save_bang(ctx, &status::MODEL, &mut rec)?;
        ctx.store
            .delete(&work_package::TABLE, 1)
            .map_err(|e| Halt::Raise(format!("{e:?}")))
    })
    .expect("no transaction left open")
    .outcome
    .expect("written");
    // Three commits: the insert, the save (its own transaction) and the bare
    // delete outside any transaction, which is a commit of its own.
    let records = desk.take_records();
    assert_eq!(records.len(), 3);

    let mut rebuilt = Desk::from_snapshot(&base).expect("base loads");
    assert_eq!(rebuilt.replay(&records), Ok(3));
    assert_eq!(
        rebuilt.snapshot(),
        desk.snapshot(),
        "store, ids, seq and clock agree"
    );
    let rows = rebuilt.read("statuses", "id", json!(id)).expect("read");
    assert_eq!(
        rows.cell(&rows.rows[0], "name"),
        Some(&json!("Waiting on customer"))
    );
    assert!(rebuilt
        .read("work_packages", "id", json!(1))
        .expect("read")
        .rows
        .is_empty());
}

#[test]
fn replay_skips_what_it_holds_and_refuses_a_gap() {
    let mut desk = demo();
    let base = desk.snapshot();
    desk.keep_records(true);
    add_status(&mut desk, "A");
    add_status(&mut desk, "B");
    let records = desk.take_records();

    let mut rebuilt = Desk::from_snapshot(&base).expect("loads");
    assert_eq!(rebuilt.replay(&records), Ok(2));
    // Replaying the same records again applies nothing.
    assert_eq!(rebuilt.replay(&records), Ok(0));

    let mut gapped = Desk::from_snapshot(&base).expect("loads");
    let Err(err) = gapped.replay(&records[1..]) else {
        panic!("record 2 without record 1 is a gap");
    };
    assert!(err.to_string().contains("gap"), "{err}");
    assert_eq!(gapped.seq(), 0);
}

#[test]
fn a_refused_record_changes_nothing() {
    let mut desk = demo();
    let base = desk.snapshot();
    desk.keep_records(true);
    add_status(&mut desk, "Kept");
    let mut records = desk.take_records();
    // A second table entry the slice does not have: refused before any write.
    records[0]["feed"]["tables"]["no_such_table"] = json!({"columns": [], "upsert": []});

    let mut rebuilt = Desk::from_snapshot(&base).expect("loads");
    let before = rebuilt.snapshot();
    assert!(rebuilt.replay(&records).is_err());
    assert_eq!(rebuilt.snapshot(), before, "store and seq unchanged");
    assert_eq!(
        rebuilt.count("statuses"),
        desk.count("statuses").map(|n| n - 1)
    );
}

#[test]
fn a_feed_the_catalog_refuses_is_rolled_back_in_the_store_and_the_catalog() {
    let mut desk = demo();
    let base = desk.snapshot();
    desk.keep_records(true);
    // One commit touching two tables: a new status and an edited work package.
    desk.write(Box::new(NoHost), |ctx| {
        let snapshot = ctx.store.begin();
        lifecycle::create_bang(
            ctx,
            &status::MODEL,
            &[
                ("name", Value::str("Two tables")),
                ("position", Value::Int(9)),
            ],
        )?;
        let mut wp = lifecycle::find(ctx, &work_package::MODEL, 2)?.expect("work package 2");
        wp.set_named("subject", Value::str("Edited in the same commit"));
        lifecycle::save_bang(ctx, &work_package::MODEL, &mut wp)?;
        ctx.store.release(snapshot);
        Ok::<_, Halt>(())
    })
    .expect("no transaction left open")
    .outcome
    .expect("written");
    let mut records = desk.take_records();
    assert_eq!(records.len(), 1, "one commit");
    let tables = records[0]["feed"]["tables"].as_object().expect("tables");
    assert!(tables.contains_key("statuses") && tables.contains_key("work_packages"));
    // The catalog applies tables in map order (statuses before work_packages)
    // and keeps each that applied. The store takes any i64 id; the catalog's
    // integer lane holds u32, so the later table is refused after the earlier
    // one changed the catalog: only a rebuild from the store undoes that.
    let entry = &mut records[0]["feed"]["tables"]["work_packages"];
    let id_at = entry["columns"]
        .as_array()
        .expect("columns")
        .iter()
        .position(|c| c["name"] == "id")
        .expect("id column");
    entry["upsert"][0][id_at] = json!(5_000_000_000_i64);

    let mut rebuilt = Desk::from_snapshot(&base).expect("loads");
    let before_store = rebuilt.snapshot();
    let before_statuses = rebuilt.count("statuses");
    assert!(
        rebuilt.replay(&records).is_err(),
        "the catalog took an id outside its integer lane; this test then proves nothing"
    );
    assert_eq!(rebuilt.snapshot(), before_store, "store rolled back");
    assert_eq!(
        rebuilt.count("statuses"),
        before_statuses,
        "catalog rebuilt: no new status"
    );
    assert!(
        rebuilt
            .read("statuses", "name", json!("Two tables"))
            .expect("read")
            .rows
            .is_empty(),
        "the refused commit's earlier table is not readable"
    );
}

#[test]
fn an_id_used_up_inside_one_transaction_is_not_reused_after_replay() {
    let mut desk = demo();
    let base = desk.snapshot();
    desk.keep_records(true);
    // A status inserted and deleted in one transaction is in no feed, but the
    // source's allocator moved past its id. It is inserted after the kept one,
    // so its id is the highest: without the record's `next_ids` a replayed desk
    // would hand it out again.
    let (kept, gone) = desk
        .write(Box::new(NoHost), |ctx| {
            let snapshot = ctx.store.begin();
            let kept =
                lifecycle::create_bang(ctx, &status::MODEL, &[("name", Value::str("Kept"))])?;
            let gone =
                lifecycle::create_bang(ctx, &status::MODEL, &[("name", Value::str("Gone"))])?;
            let gone = gone.id().expect("id");
            ctx.store
                .delete(&status::TABLE, gone)
                .map_err(|e| Halt::Raise(format!("{e:?}")))?;
            ctx.store.release(snapshot);
            Ok::<_, Halt>((kept.id().expect("id"), gone))
        })
        .expect("no transaction left open")
        .outcome
        .expect("written");
    assert!(
        gone > kept,
        "the used-up id is the highest, or this proves nothing"
    );
    let records = desk.take_records();

    let mut rebuilt = Desk::from_snapshot(&base).expect("loads");
    rebuilt.replay(&records).expect("replays");
    assert_eq!(rebuilt.snapshot(), desk.snapshot(), "allocators agree too");
    let next_source = add_status(&mut desk, "Source");
    let next_replayed = add_status(&mut rebuilt, "Replayed");
    assert_eq!(next_replayed, next_source, "same next id on both");
    assert!(
        next_replayed > gone,
        "{next_replayed} reuses the used-up id {gone}"
    );
}
