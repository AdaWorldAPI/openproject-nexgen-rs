//! The desk's write path (`Desk::write`): a write through the polyfill reaches
//! the catalog before `write` returns, a rolled-back write leaves nothing, every
//! commit is numbered and recorded, and a panicking write gives the store back.

use op_desk::desk::{Desk, NoHost};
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
    desk.write(Box::new(NoHost), |ctx| {
        let rec = lifecycle::create_bang(
            ctx,
            &status::MODEL,
            &[("name", Value::str(name)), ("position", Value::Int(9))],
        )?;
        Ok::<_, Halt>(rec.id().expect("saved status has an id"))
    })
    .expect("catalog takes the commit")
    .expect("status saved")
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
    // The save pipeline stamped the timestamps from the desk clock.
    assert!(rows
        .cell(&rows.rows[0], "created_at")
        .is_some_and(|c| !c.is_null()));
}

#[test]
fn a_rolled_back_write_leaves_no_row_no_number_and_no_record() {
    let mut desk = demo();
    desk.keep_records(true);
    let before = desk.count("statuses").expect("count");
    let outcome = desk
        .write(Box::new(NoHost), |ctx| {
            let snapshot = ctx.store.begin();
            lifecycle::create_bang(ctx, &status::MODEL, &[("name", Value::str("Gone"))])?;
            ctx.store.rollback(snapshot);
            Err::<(), Halt>(Halt::Raise("refused after the insert".into()))
        })
        .expect("nothing for the catalog to refuse");
    assert!(outcome.is_err());
    assert_eq!(desk.count("statuses"), Ok(before));
    assert_eq!(desk.seq(), 0);
    assert!(desk.take_records().is_empty());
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
    // Taken records are gone.
    assert!(desk.take_records().is_empty());
}

#[test]
fn a_panicking_write_gives_the_store_back() {
    let mut desk = demo();
    let before = desk.count("statuses").expect("count");
    let rows_before = desk.store().count(&status::TABLE);
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = desk.write(Box::new(NoHost), |_ctx| -> Result<(), Halt> {
            panic!("write blew up");
        });
    }));
    assert!(panicked.is_err());
    assert_eq!(
        desk.store().count(&status::TABLE),
        rows_before,
        "store returned"
    );
    assert_eq!(desk.count("statuses"), Ok(before));
    // And the desk still writes.
    add_status(&mut desk, "After");
    assert_eq!(desk.count("statuses"), Ok(before + 1));
}

#[test]
fn a_boundary_call_without_a_host_answer_fails_the_write() {
    let mut desk = demo();
    let outcome = desk
        .write(Box::new(NoHost), |ctx| {
            ctx.host_call("Setting.enabled?", None, &[])
        })
        .expect("nothing to deliver");
    match outcome {
        Err(Halt::Residual(msg)) => assert!(msg.contains("Setting.enabled?"), "{msg}"),
        other => panic!("expected a residual, got {other:?}"),
    }
}

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<Desk>();
};
