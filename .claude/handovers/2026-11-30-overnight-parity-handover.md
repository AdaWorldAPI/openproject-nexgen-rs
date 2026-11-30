# Handover 2026-11-30: overnight parity run (openproject-nexgen-rs + zammad-rs)

What landed overnight, and every open item found along the way, with where it was
recorded and what it waits for. When an item is done, delete it here in the PR that
does it.

## Landed

**nexgen**

| PR | What |
|---|---|
| #195 | Klickwege K2 list routes |
| #196, #201 | Work package delete, slices 1 and 2: the unit of work and the cascade (journals, watchers, relations, time entries, attachments) |
| #197, #199, #200 | Dual page: 820 px navigator with 📁/📂 folders, preview panes for status, board and calendar, and a permission-aware tool rail (decision 0004) |
| #202 | K3 tabs: activity and relations |
| #203 | Watch / Unwatch, Klickwege row 35 |
| #204 | Rows 6, 29 and 34: not-found page, Create child with the parent checks, the `/wp/*` short URL |
| #205 | Row 32 Duplicate (decision 0005) |
| this PR | Row 37 Log time |

**zammad-rs**

| PR | What |
|---|---|
| S1–S9, S11 (#108–#118) | Doc and env guard, overview residuals, lookups, the dual-page preview, the agent title change, the agent opening a ticket for a customer, article type, field visibility from harvest screens, the pending-time rule from the K5 row |
| #119, #121 | The Railway image: the embedded `access-zammad.json` / `labels-zammad.json` are now copied and let through `.dockerignore`; `tests/image.rs` checks both |
| #120 | S10: page labels from Zammad's translation catalogue |
| #122 | S12: an agent changes a ticket's customer |

## Open: needs an operator decision

- **zammad S3, customer read scope.** Organization tickets should reach a customer only when the organization is shared. Today `desk.conf` treats organization as customer code. The change alters who sees what. (zammad-rs `docs/klickwege-parity.md`)
- **zammad: paths that need new generated models.** Time accounting, ticket merge and links, macros, text modules, and the overviews that need mentions, escalation or out-of-office tables. Each one regenerates `crates/zammad-generated` and re-records the oracle.
- **zammad, also listed as gated in its docs:**
  - role pairs scoped by organization in `signin.conf`;
  - adopting `ogar-rbac`;
  - C5 multiple organizations;
  - C7 live updates;
  - C12 autosave;
  - C16/C17 the lifetime counter.
- **nexgen and zammad: sign-in through `ogar-auth` / `ogar-oidc` against the existing Zitadel, as report-rs does,** and `ogar-rbac` for role → permission mapping. Not started; read OGAR first.

## Open: the next op-services batch

These change op-services, so they wait for one batch with a Charon re-extract. The extracted store under `/tmp/tct/xc` was deleted during the run to free disk. Re-extract with `scratchpad/charon_run2.sh`, which points at the worktree you are working in, then `UPDATE_RECONCILE_REPORT=1 UPDATE_RECONCILE_LEDGER=1 REQUIRE_SOURCES=1 cargo test -p op-codegen-pipeline`.

- **Blank date versus absent date.** `default_dates_for_new` cannot tell a field sent blank from one not sent, so a child or a duplicate with a cleared date gets the parent's date. OpenProject keys on `attributes.has_key?` (`set_attributes_service.rb:241,251`). Recorded in findings rows 29 and 32 and in the open CodeRabbit thread on #205.
- **Parent validators.** `validate_parent_*` and `user_allowed_to_change_parent` are in `NOT_EVALUATED_VALIDATORS`; op-server's `check_parent` covers them for the HTML paths. Move them into the create/update contract.
- **Assignee and responsible.** `check_assignee` and the duplicate's responsible check live in op-server. They belong in the contract, `validate_people_visible`.
- **Status workflow.** `validate_status_transition` is not checked anywhere (decision 0005 gaps).
- **Delete slice 3.** Descendants of a deleted work package.

## Open: nexgen, ready to take

- **German as the default UI language: done in the follow-up PR to #206 (decision 0006).**
  - The strings come from OpenProject's `en.yml` and `crowdin/de.yml`. `cargo run -p op-codegen-pipeline --bin harvest_locale` harvests the keys listed in `crates/op-codegen-pipeline/config/locale_keys.toml` into `crates/op-server/data/locale.json`.
  - `OP_LOCALE=en` switches back to English.
  - Still open:
    - the Log time page body (`board/time_log.rs`; only its toolbar entry is translated);
    - the port's own messages (refusals, validation lines, notices);
    - messages from op-services and op-api;
    - `Accept-Language` or a per-user locale (today there is one locale per process).

- **Watchers.** Add a unique index (OpenProject has one; `WatcherRepository::create` already maps 23505 to Conflict) and align the op-api watch handlers with the page: they check sign-in only, while the page also requires `view_work_packages`.
- **Klickwege rows still MISSING** (`.claude/findings/2026-11-22-klickwege-work-packages.md`):
  - 7 split view, 9 saved queries, 10 search, 11 My page;
  - 17 custom fields on type change, 20 closed-version warning;
  - 30, 31 create edge cases, 33 duplicate in another project (bulk copy, `CopyService`);
  - 36 delete confirm focus, 38 configure form.
  
  The status text of rows 1 and 2 is stale (K2 #195 served them), and so is the text of rows 26 and 30. Re-check those against the code.
- **Duplicate gaps** (decision 0005):
  - not carried: custom fields, remaining hours, duration, `ignore_non_working_days`, forced `scheduleManually`;
  - the project-scoped copy route is not served;
  - no Duplicate entry in the rail or the context menu;
  - the `?copy_dropped=` notice can be forged on any detail page.
- **Log time gaps** (row 37):
  - logging for another user (`log_time`);
  - the timer;
  - work package-level `log_own_time`;
  - project activity overrides;
  - instance limits (hours per day, working days);
  - journals, costs and the created event;
  - the user's time zone for "today".
- **Port-wide gaps these slices ran into:**
  - no settings store, so `cross_project_work_package_relations` is not read and parents must be in the same project;
  - no `enabled_modules`, so a project with time tracking off still offers Log time;
  - work package shares are not modelled;
  - the `users` table has no `type` column, so builtin principals cannot be excluded from assignable lists.
- **Earlier tracks, still open:**
  - 5 open reconciliation residuals (`docs/ore-slag-reconciliation.md`);
  - writes through the Rails polyfill with SQLx as oracle only (S4-P3..P10: state dir, provisioning, the work package writes, op-api, the switch, Railway);
  - the register-contract shadow slice for read paths.

## Open: zammad-rs, smaller

- **S12 gaps:**
  - no history entry for a customer change (the desk keeps no history);
  - only the primary organization;
  - no free `organization_id`;
  - no create-customer-from-dialog.
- **S10.** `label_msgids` is a hand-kept list of keys; only the first catalogue is read.
- **Pre-existing test failure.** With `ZAMMAD_SRC` set, `rails-codegraph` `ore_pipeline` (`ruff_ore_census_equals_the_harvest_on_the_comparable_subset`) also fails on main.
- **CI.** Actions runs on zammad-rs get no runner (account level), so the merge gate is local: `cargo test --workspace --no-fail-fast` plus `cargo clippy -p zammad-desk -p zammad-ticket --all-targets -- -D warnings`.

## Verify

- The next Railway build of zammad-rs after #121. No `docker build` could run in the session; the image test and a `.dockerignore`-filtered context check are what stand behind it.

## Working rules that saved time

- Run CI's exact fmt command before every nexgen push:
  `cargo fmt -p op-server -p op-codegen-pipeline -p ruff_openproject -p op-cli -p op-desk -- --check`.
- Use one `CARGO_TARGET_DIR` per worktree, with `CARGO_PROFILE_DEV_DEBUG=0`, and delete target dirs of merged branches: the disk filled up once and truncated a file.
- Every guard is disable-verified after a commit. Several tests passed with their guard removed until this was done (watch sign-in, toolbar milestone, the table fake's `find_wp`, the parent-elsewhere fixture).
- A context check must apply `.dockerignore`, not copy files by hand: #119 missed exactly that.
