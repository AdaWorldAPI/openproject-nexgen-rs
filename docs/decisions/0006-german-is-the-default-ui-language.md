# 0006 — German is the default UI language

Status: accepted (operator request). Number chosen next after 0005; renumber on merge if a parallel
branch took it (0003 is also unused here).

## Decision

`op-server` renders its pages in German. `OP_LOCALE=en` switches the whole server to English;
`OP_LOCALE=de`, unset, empty or unknown is German. The value is read once at the first lookup.
`<html lang>` follows the locale. A request may choose its own language from `Accept-Language`, but only
when the server runs with `OP_LOCALE_ACCEPT_LANGUAGE=1` (see "Per-request locale").

## Where the words come from

The words are OpenProject's own, not a translation made here.

- `crates/op-codegen-pipeline/config/locale_keys.toml` lists the OpenProject i18n keys the UI uses
  (`button_save`, `activerecord.attributes.work_package.assigned_to`, ...).
- `cargo run -p op-codegen-pipeline --bin harvest_locale` (needs `OPENPROJECT_SRC`) reads
  `config/locales/en.yml` and `config/locales/crowdin/de.yml`, plus every module's pair
  (`modules/*/config/locales/...`; the core files win), and writes
  `crates/op-server/data/locale.json`: `key -> { en, de }`, keys sorted. Never edit it by hand.
  `tests/locale_harvest.rs` compares it with a fresh harvest (and, without a source, checks it holds
  exactly the listed keys). 148 keys; every one has a German text (for one, see below, `de.yml` itself holds English).
- A key missing in `en.yml` stops the harvest. A key missing in `de.yml` keeps `en` only and is
  listed on stderr (none today).
- `op-server/src/i18n.rs` embeds the file (`include_str!`). `t(key)` falls back from German to
  English, then to the key itself, so a gap shows as a key rather than a blank.
- Validation lines are composed the Rails way: `i18n::full_message(attribute_key, message_key, args)` is
  `%{attribute} %{message}` (`errors.format`; Rails and `rails-i18n` define it, `en.yml` and `de.yml` do not, so it is
  not a harvested key and is the same in both languages). The attribute name is
  `activerecord.attributes.<model>.<attribute>`, the message `activerecord.errors.messages.<code>` or a model's
  own key; `%{count}` / `%{date}` are filled by `interp`. "Hours can't be blank." / "Stunden muss ausgefüllt
  werden." are the same call. OpenProject sets `format: "%{message}"` on a few time-entry attributes
  (`hours`, `spent_on`, `entity`); the port already showed the attribute name before this change and keeps
  doing so, in both languages.
- Rails plural keys (`one`/`other`) are kept as forms. `t` returns `other`; `tn(key, n)` returns
  `one` for 1. Rails arrays are keyed by index (`date.abbr_day_names.1` is Monday; `date.month_names.1`
  is January). `%{name}` placeholders are substituted by `interp`, in one pass.

## English stays what it was

With `en` every converted string renders the literal the port wrote before. Where `en.yml` says
something else for the same field, the call site uses `tl(key, legacy_en)`: English keeps the port's
word, German takes OpenProject's. Those fields: Due date (`Finish date`/Endtermin), Estimated hours
(`Work`/Aufwand), `% Done`, Created / Created at, Updated / Updated at, Admin, Comments, Create child,
and the description's "set" / "changed" journal lines. Also through `tl`:

- the 403 pages ("You are not allowed to edit/delete/watch/duplicate this work package", "... add work
  packages in this project", "... edit this project"): German is `notice_not_authorized`, the text
  OpenProject's `render_403` shows;
- the signed-out refusals ("Editing / Watching / Logging time needs a signed-in user ..."): German is
  `label_please_login` (OpenProject's `Anmelden`), which drops the port's second sentence;
- the 500 page ("Something went wrong on the server."): German is `notice_internal_server_error`, with
  `%{app_title}` filled with `OpenProject`;
- the Log time dialog's submit button (`button_log_time` is `Log`, the port says `Log time`);
- the board's count line ("N work packages · N projects · N statuses"): the plural labels.

Two sentences have no key and are composed from OpenProject's words only in German, English unchanged
(`i18n::by_locale`): the Log time heading / title ("Log time on work package #N" / `Zeit buchen – Arbeitspaket
#N “Thema”`, the dialog caption plus `label_work_package`) and the delete confirmation ("Delete work
package #N “X”? This cannot be undone." / `Arbeitspaket #N “X”: ` + `text_work_packages_destroy_confirmation`).

Under `cfg(test)` a test thread that has not chosen a locale renders English, so the existing
assertions on English text keep their meaning; German tests say `use_locale(...)`. The tests that
speak of "the default" use `Locale::from_env_value(None)`, so they fail if the default changes.

## Not converted (no OpenProject key says it, or the key says something else)

Strings that stay English in both locales:

- Messages the port wrote: "Database not connected ...", "Missing or invalid form token ...",
  "A record the form refers to no longer exists.", "No project has that id.", "A duplicate is created in the
  project of its original.", "X (field) is not valid. Expected ...; got ...", the duplicate notices
  ("Duplicated without the original's ..."), and the HTTP-status page titles "Forbidden", "Internal error",
  "Not found", "Parent refused", "Time not logged" (OpenProject's error page shows the status itself, not a
  translated word).
- The Log time page's two sentences "Could not log time. Nothing was saved." and the 422 "Could not create
  the work package. Nothing was saved." / "Could not save: ...": no key says them, and tests pin the English.
- The not-connected pages' titles "Edit work package", "Update work package", "Watch work package",
  "Duplicate work package", "Update project" (no key: `label_work_package_edit` needs a name) and the
  sentence under them.
- The machine-facing JSON of `health.rs` ("Connected", "Disk space available", ...) and every log line.
- The sign-in gate's plain-text 401 / 403 / 500 bodies ("sign in required", "no access", "page too large").
  The top bar's "Sign out" is converted (`label_logout`).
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

## Per-request locale

`i18n::locale_middleware` is the outermost layer. With `OP_LOCALE_ACCEPT_LANGUAGE=1` it reads the
`Accept-Language` header the way OpenProject's `SetLocalizationService` does (entries ordered by q-value, only
the first looked at, matched by language prefix, so `de-AT` is German and `fr,de;q=0.5` is neither) and runs the
request in a tokio task-local, which survives every `await` of a handler even when the task moves to another
worker thread; a thread-local would not. The response then carries `Vary: Accept-Language`. Without the flag,
or for a header that names neither language, the process locale applies, so by default an English browser
still sees German (the operator's "German default"). It is off by default for that reason.

Not wired: OpenProject's first choice, the signed-in user's own `language` setting. `Who` carries no language,
and the user table is not read on a page render.

## Gaps

- `op-services`, `op-contracts` and `op-api` produce English messages (validation errors,
  `does_not_exist`, `cannot_be_milestone`); they are not touched here (a Charon store hashes them), so
  they appear in English on German pages. The page-side contract lines above (parent, assignee) are
  composed in `op-server` from the same OpenProject keys and are German.
- `de.yml` holds the English text for `time_entry.base.cannot_log_for_this_work_package` (Crowdin has not
  translated it): the 403 for a caller who may not log time reads English on the German page, which is
  OpenProject's own state. It becomes German when `de.yml` does and the harvest is re-run.
- `activerecord.errors.models.time_entry.attributes.entity.blank` is "Das Feld darf nicht leer sein." in
  German (no field name), as OpenProject has it.
- `notice_not_authorized_archived_project` and `notice_successful_create` / `update` / `delete` are not used:
  the port has no archived-project 403 (an archived project reads as not allowed or not found) and shows no
  flash after a write (it redirects).
- `web-login` (a zammad-copied crate, not edited) renders no page: sign-in is a redirect to the identity
  provider, whose page is the provider's own language.
- `provision.rs` and `brand.rs` have no user-visible page text that OpenProject has a key for (log and
  error strings for the operator, and the product name).
