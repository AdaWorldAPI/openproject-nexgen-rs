# Code-fact cross-check: Rails (ruff) vs Charon vs rust-analyzer, in one Kythe-shaped graph

This directory checks the WorkPackage create-admission claims of
`oracle/charon/reconcile-create-admission.md` with a second Rust witness.

- The Rails side is the ruff harvest that
  `crates/op-codegen-pipeline/tests/reconcile_create_admission.rs` reads.
- Rust witness A is Charon, through the committed store in `oracle/charon/`.
- Rust witness B is rust-analyzer, through lance-graph's `sag-ra-probe` (`GRAPH=1 XREFS=1`).
- Both Rust witnesses are converted to Kythe entries and asked again through one graph. A lossy
  conversion therefore shows up as a disagreement.

**The rule:** rust-analyzer can only downgrade. A line Charon witnesses and rust-analyzer
definitively lacks is `DISPUTED-by-RA`. A line only rust-analyzer witnesses is `EVIDENCED-by-RA`.
That changes no verdict and no lifecycle status, and is never `RESOLVED`.

## Files

| file | what |
|---|---|
| `claims.tsv` | the Rust edges each claim rests on (caller, callee, kind), in Charon's spelling |
| `crosscheck.py` | joins, witnesses, Kythe graph, per-line and per-claim verdicts |
| `controls.sh` | negative controls; exits 1 if the check cannot fail |
| `charon_extract.sh` | re-extract one crate with Charon and import it with `ruff_charon` |
| `sqlx-postgres-0.7.4.extraction.patch` | the five `recv_expect::<()>` edits `PROVENANCE.txt` names (needed only for sqlx 0.7 trees) |
| `sag-ra-probe.salsa-pin.patch` | the pin sag-ra-probe needs to build today (salsa 0.28.7 breaks ra_ap_hir_ty 0.0.358) |
| `results/` | the run of 2026-11-30 at nexgen `bf3fb33` (`kythe.json` is not committed; it is 33 MB and regenerable) |

## Rerun

```bash
NX=/path/to/openproject-nexgen-rs   # this checkout
OP=/path/to/openproject             # AdaWorldAPI/openproject at 2725194
# 1. Rails side and ledger (the existing gate):
OPENPROJECT_SRC=$OP OP_CORPUS_SRC=$OP REQUIRE_SOURCES=1 \
  cargo test -p op-codegen-pipeline --test reconcile_create_admission -- --nocapture

# 2. Charon store, re-extracted and compared byte for byte with oracle/charon/:
#    charon c69e231 built in $CHARON/charon/target/release (toolchain nightly-2026-09-17 + rustc-dev);
#    ruff_charon from AdaWorldAPI/ruff 52eb6c85 (`crates/ruff_charon`, needs ../../../charon).
export CHARON_BIN=$CHARON/charon/target/release RUFF_CHARON=/path/to/ruff_charon XC_TARGET=/tmp/xc-charon
for c in op-contracts op-services op-api; do oracle/crosscheck/charon_extract.sh $NX $c /tmp/xc-store; done
for f in /tmp/xc-store/*.tsv; do cmp $f $NX/oracle/charon/$(basename $f); done
for c in op_contracts op_services op_api; do
  $RUFF_CHARON kythe $XC_TARGET/$c.llbc $c --corpus nexgen --strip $NX/ > /tmp/$c.kythe.json; done

# 3. rust-analyzer facts (lance-graph crates/sag-ra-probe, with sag-ra-probe.salsa-pin.patch):
(cd $NX && GRAPH=1 XREFS=1 NO_MIR=1 sag-ra-probe $NX > /tmp/ra.graph.tsv)

# 4. Cross-check and controls:
python3 -I oracle/crosscheck/crosscheck.py --root $NX --store $NX/oracle/charon \
  --ra /tmp/ra.graph.tsv --claims oracle/crosscheck/claims.tsv \
  --charon-kythe /tmp/op_{contracts,services,api}.kythe.json --out /tmp/xc-out
bash oracle/crosscheck/controls.sh $NX /tmp/ra.graph.tsv /tmp/xc-ctl /tmp/op_{contracts,services,api}.kythe.json
```

Where Kythe's tools are installed (`entrystream`, `write_tables`, `http_server`, v0.0.76), the
merged `kythe.json` and `kythe_call_pins.tsv` feed lance-graph's
`crates/sag-ra-probe/tools/kythe_calls_check.py --corpus nexgen` unchanged. That run was not made
here: no Kythe server ran. `crosscheck.py` reads the same edges (`ref/call`, `childof`, `ref`,
`defines`) directly from the entries.

## Known limits of the witnesses (measured in this run)

- `ruff_charon kythe` points a `MAY_DISPATCH` call at the trait, not the method (documented
  `kythe_target`). The graph therefore cannot tell `is_admin` from `allowed_in_project` on the
  Charon side, and reports `TRAIT-ONLY`.
- `ruff_charon kythe` does not emit `REFERENCES` rows. Row 12's route registration is in the
  store but not in the graph, so `kythe_consistent=NO`.
- Charon spans a whole call expression; rust-analyzer spans the callee name. The same call is
  two anchors.
- Charon has no row for reading a constant (`ADD_PERMISSION`, `ADD_WORK_PACKAGES`,
  `ATTRIBUTES`). rust-analyzer has the reference occurrence.
- rust-analyzer misses calls inside macro arguments. A caller body containing a macro call
  therefore never yields `ABSENT`, only `UNKNOWN`. `#[cfg(test)]` modules are not indexed at all,
  for example the `Fake` stores and op-server's `executed_db`.
- Neither witness types the SQL text (`INSERT INTO work_packages` is a string literal).
