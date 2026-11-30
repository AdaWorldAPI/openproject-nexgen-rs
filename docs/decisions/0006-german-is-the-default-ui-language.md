# 0006 — German is the default UI language

Status: accepted (operator request). Number chosen next after 0005; renumber on merge if a parallel
branch took it (0003 is also unused here).

## Decision

`op-server` renders its pages in German. `OP_LOCALE=en` switches the whole server to English;
`OP_LOCALE=de`, unset, empty or unknown is German. The value is read once at the first lookup.
`<html lang>` follows the locale.

## Where the words come from

The words are OpenProject's own, not a translation made here.

- `crates/op-codegen-pipeline/config/locale_keys.toml` lists the OpenProject i18n keys the UI uses
  (`button_save`, `activerecord.attributes.work_package.assigned_to`, ...).
- `cargo run -p op-codegen-pipeline --bin harvest_locale` (needs `OPENPROJECT_SRC`) reads
  `config/locales/en.yml` and `config/locales/crowdin/de.yml`, plus every module's pair
  (`modules/*/config/locales/...`; the core files win), and writes
  `crates/op-server/data/locale.json`: `key -> { en, de }`, keys sorted. Never edit it by hand.
  `tests/locale_harvest.rs` compares it with a fresh harvest (and, without a source, checks it holds
  exactly the listed keys). 125 keys; every one has a German text.
- A key missing in `en.yml` stops the harvest. A key missing in `de.yml` keeps `en` only and is
  listed on stderr (none today).
- `op-server/src/i18n.rs` embeds the file (`include_str!`). `t(key)` falls back from German to
  English, then to the key itself, so a gap shows as a key rather than a blank.
- Rails plural keys (`one`/`other`) are kept as forms. `t` returns `other`; `tn(key, n)` returns
  `one` for 1. Rails arrays are keyed by index (`date.abbr_day_names.1` is Monday; `date.month_names.1`
  is January). `%{name}` placeholders are substituted by `interp`, in one pass.

## English stays what it was

With `en` every converted string renders the literal the port wrote before. Where `en.yml` says
something else for the same field, the call site uses `tl(key, legacy_en)`: English keeps the port's
word, German takes OpenProject's. Those fields: Due date (`Finish date`/Endtermin), Estimated hours
(`Work`/Aufwand), `% Done`, Created / Created at, Updated / Updated at, Admin, Comments, Create child,
and the description's "set" / "changed" journal lines.

Under `cfg(test)` a test thread that has not chosen a locale renders English, so the existing
assertions on English text keep their meaning; German tests say `use_locale(...)`. The tests that
speak of "the default" use `Locale::from_env_value(None)`, so they fail if the default changes.

## Not converted (no OpenProject key says it, or the key says something else)

Strings that stay English in both locales:

- Messages the port wrote: "Database not connected ...", "Missing or invalid form token ...",
  "... is not allowed to ...", "Editing needs a signed-in user ...", "Something went wrong on the
  server.", "Forbidden", "Internal error", "Parent does not exist." and the other parent refusals,
  "A record the form refers to no longer exists.", the delete confirmation sentence, the form
  validation lines, the duplicate notices.
- Page furniture: "Open full page", "Subject A-Z / Z-A", "Open work packages by status", "No work
  package in this list has a due date.", "Showing the newest N of M ...", "due <date>", "created
  this work package", "Work items", "Journals" (OpenProject has no such page), "Coming soon", the
  footer, the aria-labels ("Tools", "Work package tabs", "Main"), hours as `3.5h`.
- Duplicate pages' titles ("Duplicate work package #N"): `en.yml` has the verb and the noun but no
  sentence, and German word order would not survive composing them.
- The "<what> #N not found." body and the desk pages' "could not be read." lines; their titles are
  converted.
- Values: status names, type names and the like come from the database as stored. The
  user-status words (`active`, `locked`, ...) on the users page.
- Column headers a desk page derives from a column name with no key (`journable_type`, `entity_id`, ...):
  the humanized English.
- Strings produced by the OGAR render crates (`ogar-render-askama`): the list view's own text.

## Gaps

- One locale per process. `Accept-Language` or a per-user setting is not wired: handlers render
  synchronously from a process-wide setting and carry no request context for a locale.
- `op-services`, `op-contracts` and `op-api` produce English messages (validation errors,
  `does_not_exist`, `cannot_be_milestone`); they are not touched here (a Charon store hashes them), so
  they appear in English on German pages.
- `main.rs`, `health.rs`, `signin*.rs`, `provision.rs` and `brand.rs` were not reviewed for
  user-visible strings; the sign-in pages come from `web-login`.
- Pages that exist only on a sibling branch (`claude/wp-log-time`, `board/time_log.rs`) are
  converted in a follow-up.
