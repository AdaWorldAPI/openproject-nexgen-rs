//! The desk's write path (`Desk::write`): a write through the polyfill reaches
//! the catalog before `write` returns, a rolled-back write leaves nothing, every
//! commit is numbered and recorded, a transaction a write leaves open is undone,
//! a commit the catalog refuses does not cost the write its result, and a
//! panicking write gives the store back.

use op_desk::desk::{Desk, DeskError, NoHost};
use op_desk::generated::status;
use rails_polyfill::lifecycle;
use rails_polyfill::{Halt, Value};
use serde_json::{json, Value as J};

fn demo() -> Desk {
    let doc: J = serde_json::from_str(op_desk::DEMO_SEED).expect("demo seed");
    Desk::from_seed(&doc).expect("demo desk")
}

/// Inserts one status named `name` through the save pipeline.
fn add_status(desk: &mut Desk, name: &str) -> i64 {
    let written = desk
        .write(Box::new(NoHost), |ctx| {
            let rec = lifecycle::create_bang(
                ctx,
                &status::MODEL,
                &[("name", Value::str(name)), ("position", Value::Int(9))],
            )?;
            Ok::<_, Halt>(rec.id().expect("saved status has an id"))
        })
        .expect("no transaction left open");
    written.delivered.expect("catalog takes the commit");
    written.outcome.expect("status saved")
}

#[test]
fn a_write_is_readable_through_the_catalog_when_write_returns() {
    let mut desk = demo();
    let before = desk.count("statuses").expect("count");
    let id = add_status(&mut desk, "Blocked");
    assert_eq!(desk.unfed(), 0, "the commit was delivered");
    assert_eq!(desk.count("statuses"), Ok(before + 1));
    let rows = desk.read("statuses", "id", json!(id)).expect("read");
    assert_eq!(rows.rows.len(), 1, "the new row is read back: {rows:?}");
    assert_eq!(rows.cell(&rows.rows[0], "name"), Some(&json!("Blocked")));
}

#[test]
fn the_desk_clock_reaches_the_save_pipeline() {
    let mut desk = demo();
    let clock = 1_783_600_000_123;
    desk.set_clock(clock);
    let id = add_status(&mut desk, "Stamped");
    let rec = desk
        .store()
        .find(&status::TABLE, id)
        .expect("table")
        .expect("row");
    assert_eq!(rec.get_named("created_at"), Value::time_ms(clock));
    assert_eq!(rec.get_named("updated_at"), Value::time_ms(clock));
}

#[test]
fn a_rolled_back_write_leaves_no_row_no_number_and_no_record() {
    let mut desk = demo();
    desk.keep_records(true);
    let before = desk.count("statuses").expect("count");
    let written = desk
        .write(Box::new(NoHost), |ctx| {
            let snapshot = ctx.store.begin();
            let created =
                lifecycle::create_bang(ctx, &status::MODEL, &[("name", Value::str("Gone"))]);
            ctx.store.rollback(snapshot);
            created?;
            Err::<(), Halt>(Halt::Raise("refused after the insert".into()))
        })
        .expect("the transaction was closed");
    assert!(written.outcome.is_err());
    assert_eq!(desk.count("statuses"), Ok(before));
    assert_eq!(desk.seq(), 0);
    assert!(desk.take_records().is_empty());
}

#[test]
fn a_transaction_left_open_is_undone_and_the_desk_keeps_journaling() {
    let mut desk = demo();
    let before = desk.count("statuses").expect("count");
    let rows_before = desk.store().count(&status::TABLE);
    let outcome = desk.write(Box::new(NoHost), |ctx| {
        ctx.store.begin();
        lifecycle::create_bang(ctx, &status::MODEL, &[("name", Value::str("Half"))])?;
        // A `?` between `begin` and `release` leaves the transaction open.
        Err::<(), Halt>(Halt::Raise("left before release".into()))
    });
    assert!(
        matches!(outcome, Err(DeskError::OpenTransaction(1))),
        "{outcome:?}"
    );
    assert_eq!(
        desk.store().count(&status::TABLE),
        rows_before,
        "insert undone"
    );
    assert_eq!(desk.store().open_transactions(), 0);
    // The next write is journaled, numbered and read back.
    let id = add_status(&mut desk, "After");
    assert_eq!(desk.seq(), 1);
    assert_eq!(desk.count("statuses"), Ok(before + 1));
    assert_eq!(
        desk.read("statuses", "id", json!(id))
            .expect("read")
            .rows
            .len(),
        1
    );
}

#[test]
fn a_commit_the_catalog_refuses_keeps_the_write_and_its_result() {
    let mut desk = demo();
    // A list in a string column: the store holds it, the feed cannot render it.
    let written = desk
        .write(Box::new(NoHost), |ctx| {
            let now = Value::time_ms(ctx.now);
            let mut rec = lifecycle::build(
                ctx,
                &status::MODEL,
                &[
                    ("position", Value::Int(9)),
                    ("created_at", now.clone()),
                    ("updated_at", now),
                ],
            )?;
            rec.set_named("name", Value::List(Vec::new()));
            ctx.store
                .insert(&mut rec)
                .map_err(|e| Halt::Raise(format!("{e:?}")))
        })
        .expect("no transaction left open");
    let id = written.outcome.expect("the store took the row");
    assert!(written.delivered.is_err(), "the catalog could not take it");
    assert_eq!(desk.unfed(), 1, "the commit stays queued");
    assert!(desk
        .store()
        .find(&status::TABLE, id)
        .expect("table")
        .is_some());
    assert_eq!(desk.seq(), 1, "the commit was numbered");
}

#[test]
fn every_commit_is_numbered_and_recorded_with_its_feed() {
    let mut desk = demo();
    // Records are off by default: the number advances, no record is kept.
    add_status(&mut desk, "Unrecorded");
    assert_eq!(desk.seq(), 1);
    assert!(desk.take_records().is_empty());

    desk.keep_records(true);
    desk.set_clock(1_783_507_124_000);
    add_status(&mut desk, "First");
    add_status(&mut desk, "Second");
    let records = desk.take_records();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["seq"], json!(2));
    assert_eq!(records[1]["seq"], json!(3));
    assert_eq!(records[1]["now"], json!(1_783_507_124_000_i64));
    let upserts = &records[1]["feed"]["tables"]["statuses"]["upsert"];
    assert_eq!(upserts.as_array().map(Vec::len), Some(1), "{}", records[1]);
    // Taken records are gone; switching records off drops untaken ones.
    assert!(desk.take_records().is_empty());
    add_status(&mut desk, "Dropped");
    desk.keep_records(false);
    desk.keep_records(true);
    assert!(desk.take_records().is_empty());
}

#[test]
fn a_panicking_write_gives_the_store_back() {
    let mut desk = demo();
    let before = desk.count("statuses").expect("count");
    let rows_before = desk.store().count(&status::TABLE);
    assert!(
        rows_before > 0,
        "the demo seed has statuses, or this proves nothing"
    );
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = desk.write(Box::new(NoHost), |ctx| -> Result<(), Halt> {
            // Panic inside an open transaction, after a write.
            ctx.store.begin();
            let _ = lifecycle::create_bang(ctx, &status::MODEL, &[("name", Value::str("Mid"))]);
            panic!("write blew up");
        });
    }));
    assert!(panicked.is_err());
    assert_eq!(
        desk.store().count(&status::TABLE),
        rows_before,
        "store back, write undone"
    );
    assert_eq!(desk.store().open_transactions(), 0);
    assert_eq!(desk.count("statuses"), Ok(before));
    // And the desk still writes and journals.
    add_status(&mut desk, "After");
    assert_eq!(desk.count("statuses"), Ok(before + 1));
}

#[test]
fn a_boundary_call_without_a_host_answer_fails_the_write_and_changes_nothing() {
    let mut desk = demo();
    let rows = desk.store().count(&status::TABLE);
    let written = desk
        .write(Box::new(NoHost), |ctx| {
            ctx.host_call("Setting.enabled?", None, &[])
        })
        .expect("no transaction left open");
    match written.outcome {
        Err(Halt::Residual(msg)) => assert!(msg.contains("Setting.enabled?"), "{msg}"),
        other => panic!("expected a residual, got {other:?}"),
    }
    assert_eq!(desk.seq(), 0);
    assert_eq!(desk.store().count(&status::TABLE), rows);
}

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<Desk>();
};
