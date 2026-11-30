//! Log time on a work package (Klickwege row 37, "Log time").
//!
//! OpenProject opens a dialog from the work package's More menu
//! (`GET /work_packages/:work_package_id/time_entries/dialog`,
//! `modules/costs/config/routes.rb:70-73`, `TimeEntriesController#dialog`,
//! `modules/costs/app/controllers/time_entries_controller.rb:45-51`) and creates the entry with
//! `POST /time_entries` (`config/routes.rb:37`, `TimeEntriesController#create`, `:83-99`). This
//! module serves both as plain HTML: the dialog is a page, the entry's attributes keep their
//! `time_entry[...]` names.
//!
//! One decision, [`authorize_log_time`], gates the toolbar link, the form and the post, so the
//! link is shown exactly when the form would open and the post would be accepted.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Extension, Form, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use chrono::{NaiveDate, Utc};

use op_db::repository::Repository;
use op_db::{ActivityRepository, CreateTimeEntryDto, TimeEntryRepository, UserRepository};
use op_services::work_packages::mutation;

use super::{
    breadcrumb, esc, forbidden, internal_error, lookup_wp, not_connected_page, page_shell_at,
    private_no_store, sign_in_required, status_page, with_form_cookie, work_package_not_found,
    WriteCtx, VIEW_WORK_PACKAGES,
};
use crate::health::AppState;
use crate::i18n;
use crate::signin::Who;
use crate::write_guard::{self, actor_key, PgWpStore, StoreError, WpStore, CSRF_FIELD};

/// Log time for another user, and for oneself on any work package of the project
/// (`modules/costs/lib/costs/engine.rb:57-62`, contract action `create`).
const LOG_TIME: &str = "log_time";
/// Log time for oneself (`engine.rb:51-56`, contract action `create_own`).
const LOG_OWN_TIME: &str = "log_own_time";

/// "Date must be before or equal to 9999-12-31." (`before_or_equal_to` on `spent_on`).
fn date_too_late() -> String {
    i18n::full_message(
        "activerecord.attributes.time_entry.spent_on",
        "activerecord.errors.messages.before_or_equal_to",
        &[("date", "9999-12-31")],
    )
}

/// "You don't have permissions to log time for this work package."
/// (`time_entry.base.cannot_log_for_this_work_package`; `de.yml` carries the English text.)
fn cannot_log_for_this_work_package() -> &'static str {
    i18n::t(
        "activerecord.errors.models.time_entry.attributes.base.cannot_log_for_this_work_package",
    )
}

/// "<attribute> can't be blank." (`blank`).
fn blank(attribute_key: &'static str) -> String {
    i18n::full_message(attribute_key, "activerecord.errors.messages.blank", &[])
}

/// "<attribute> is invalid." (`invalid`).
fn invalid(attribute_key: &'static str) -> String {
    i18n::full_message(attribute_key, "activerecord.errors.messages.invalid", &[])
}

/// `TimeEntry::COMMENTS_MAX_LENGTH` (`modules/costs/app/models/time_entry.rb:45`).
const COMMENTS_MAX_LENGTH: usize = 1_000;

const SIGN_IN_TO_LOG_TIME: &str =
    "Logging time needs a signed-in user. Sign in, or ask the administrator to configure sign-in.";

/// The attribute names the messages name (`activerecord.attributes.time_entry.*`).
const F_SPENT_ON_ATTR: &str = "activerecord.attributes.time_entry.spent_on";
const F_HOURS_ATTR: &str = "activerecord.attributes.time_entry.hours";

/// The form keys, as OpenProject's form posts them.
const F_ENTITY_ID: &str = "time_entry[entity_id]";
const F_ENTITY_TYPE: &str = "time_entry[entity_type]";
const F_USER_ID: &str = "time_entry[user_id]";
const F_SPENT_ON: &str = "time_entry[spent_on]";
const F_HOURS: &str = "time_entry[hours]";
const F_ACTIVITY: &str = "time_entry[activity_id]";
const F_COMMENTS: &str = "time_entry[comments]";

/// An activity the form offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Activity {
    pub id: i64,
    pub name: String,
}

/// A time entry the pages ask the store to write.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct NewEntry {
    pub project_id: i64,
    pub user_id: i64,
    pub work_package_id: i64,
    pub hours: f64,
    pub comments: Option<String>,
    pub activity_id: i64,
    pub spent_on: NaiveDate,
}

/// The database seam of the time-logging pages, next to [`WpStore`] so the decision logic is
/// tested with a fake.
pub(super) trait TimeStore {
    /// The `users.id` of the person with this login.
    async fn user_id(&self, login: &str) -> Result<Option<i64>, StoreError>;
    /// The activities the form offers for a project and the post accepts: the active ones
    /// (`TimeEntryActivity.active_in_project`, `TimeEntries::BaseContract#assignable_activities`,
    /// `base_contract.rb:81-87`), in position order.
    async fn active_activities(&self, project_id: i64) -> Result<Vec<Activity>, StoreError>;
    /// Store one entry (`TimeEntryRepository::create`).
    async fn insert_entry(&self, entry: NewEntry) -> Result<(), StoreError>;
}

fn store_err(e: impl std::fmt::Display) -> StoreError {
    StoreError(e.to_string())
}

impl TimeStore for PgWpStore {
    async fn user_id(&self, login: &str) -> Result<Option<i64>, StoreError> {
        Ok(UserRepository::new(self.pool.clone())
            .find_by_login(login)
            .await
            .map_err(store_err)?
            .map(|u| u.id))
    }

    async fn active_activities(&self, project_id: i64) -> Result<Vec<Activity>, StoreError> {
        Ok(ActivityRepository::new(self.pool.clone())
            .find_active_by_project(project_id)
            .await
            .map_err(store_err)?
            .into_iter()
            .map(|a| Activity {
                id: a.id,
                name: a.name,
            })
            .collect())
    }

    async fn insert_entry(&self, e: NewEntry) -> Result<(), StoreError> {
        TimeEntryRepository::new(self.pool.clone())
            .create(CreateTimeEntryDto {
                project_id: e.project_id,
                user_id: e.user_id,
                work_package_id: Some(e.work_package_id),
                hours: e.hours,
                comments: e.comments,
                activity_id: e.activity_id,
                spent_on: e.spent_on,
                // `SetAttributesService#set_logged_by`: the logging user, always.
                logged_by_id: Some(e.user_id),
            })
            .await
            .map(|_| ())
            .map_err(store_err)
    }
}

// ── authorization ────────────────────────────────────────────────────

/// Who may log time on work package `id`, as the page routes and the toolbar decide it. Returns
/// the person's `users.login` and the work package; the `Err` is the ready-to-send page.
///
/// - Signed out is refused: both permissions are `require: :loggedin` (`engine.rb:54`, `:60`),
///   and the anonymous caller never writes (decision 0001).
/// - A work package the caller cannot see, or that does not exist, is the same 404
///   (`load_and_authorize_optional_work_package`, `WorkPackage.visible.find`,
///   `time_entries_controller.rb:222-234`). An archived project allows nothing.
/// - A visible work package needs `log_time` in its project or `log_own_time`
///   (`time_entries_controller.rb:227-230`, `CreateContract#user_allowed_to_add`,
///   `create_contract.rb:34-48`); otherwise 403.
///
/// Gaps:
/// - `log_own_time` is read from the member's project roles only. OpenProject also grants it on
///   a single work package (`permissible_on: %i[work_package project]`, work package roles).
/// - Both permissions sit in the `costs` project module (`engine.rb:39`), so a project that has
///   not enabled the module grants neither. The port reads no `enabled_modules` row here.
/// - On the post, a work package the caller cannot see answers 404. OpenProject's `create` has
///   no work package loader (`time_entries_controller.rb:34-41` loads only for `dialog`): the
///   entity is validated by the contract, so the form is shown again with 400 "Logged for is
///   invalid.".
#[expect(
    clippy::result_large_err,
    reason = "the Err is the ready-to-send error page, returned straight to the handler"
)]
pub(super) async fn authorize_log_time<S: WpStore>(
    store: &S,
    ctx: &WriteCtx<'_>,
    id: i64,
) -> Result<(String, op_db::work_packages::WorkPackageRow), Response> {
    let mutation::Caller::Actor { login } = write_guard::caller_of(ctx.who, ctx.allow_anonymous)
    else {
        return Err(sign_in_required(SIGN_IN_TO_LOG_TIME));
    };
    let wp = lookup_wp(store.find_wp(id).await)?;
    let active = store
        .project_active(wp.project_id)
        .await
        .map_err(internal_error)?;
    let principal = store
        .principal(ctx.who, wp.project_id, false)
        .await
        .map_err(internal_error)?;
    if !write_guard::may(&principal, active, VIEW_WORK_PACKAGES) {
        return Err(work_package_not_found());
    }
    if !(write_guard::may(&principal, active, LOG_TIME)
        || write_guard::may(&principal, active, LOG_OWN_TIME))
    {
        return Err(forbidden(cannot_log_for_this_work_package()));
    }
    Ok((login, wp))
}

// ── validation ───────────────────────────────────────────────────────

/// What the form submitted, as text, so a refused post can show it back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Submitted {
    spent_on: String,
    hours: String,
    activity_id: String,
    comments: String,
    /// The `comments` key was in the post, even if empty.
    comments_posted: bool,
}

impl Submitted {
    fn from_form(form: &HashMap<String, String>) -> Self {
        let get = |k: &str| form.get(k).cloned().unwrap_or_default();
        Submitted {
            spent_on: get(F_SPENT_ON),
            hours: get(F_HOURS),
            activity_id: get(F_ACTIVITY),
            comments: get(F_COMMENTS),
            comments_posted: form.contains_key(F_COMMENTS),
        }
    }
}

/// `String#to_hours` (`lib/open_project/patches/string.rb:32-46`): `2`, `2.5`, `2,5`, `2h`,
/// `2:30`, `2h30`, `30m`, `2h 30m`, then whatever `Kernel.Float` reads (`.5`, `1_000`, `1e2`;
/// not `1.`, `1.e5`). `None` when the text is not a number of hours, and for a value Ruby reads
/// as infinite (`1e400`), which the port refuses.
pub(super) fn to_hours(text: &str) -> Option<f64> {
    // Every branch below can overflow to infinity on a long digit string ("9" repeated
    // 400 times); an infinite value would make every `SUM(hours)` over the entry infinite.
    // Ruby carries Infinity on; the port refuses it as invalid, whichever branch read it.
    to_hours_any(text).filter(|h| h.is_finite())
}

/// [`to_hours`] before the finiteness check.
fn to_hours_any(text: &str) -> Option<f64> {
    let s = text.trim();
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    let lead = |t: &str| -> usize { t.bytes().take_while(u8::is_ascii_digit).count() };
    // `^(\d+([.,]\d+)?)h?$`
    let body = s.strip_suffix('h').unwrap_or(s);
    let mut parts = body.splitn(2, ['.', ',']);
    let (int, frac) = (parts.next().unwrap_or(""), parts.next());
    if digits(int) && frac.is_none_or(digits) {
        return body.replace(',', ".").parse().ok();
    }
    // `^(\d+):(\d+)$`
    if let Some((h, m)) = s.split_once(':') {
        if digits(h) && digits(m) {
            return Some(h.parse::<f64>().ok()? + m.parse::<f64>().ok()? / 60.0);
        }
    }
    // `^((\d+)\s*(h|hours?))?\s*((\d+)\s*(m|min)?)?$`
    let mut rest = s;
    let mut h = None;
    let n = lead(rest);
    if n > 0 {
        let after = rest[n..].trim_start();
        if let Some(r) = ["hours", "hour", "h"]
            .iter()
            .find_map(|u| after.strip_prefix(u))
        {
            h = Some(&rest[..n]);
            rest = r;
        }
    }
    let rest = rest.trim_start();
    let mut m = None;
    let n = lead(rest);
    let mut tail = rest;
    if n > 0 {
        let after = rest[n..].trim_start();
        m = Some(&rest[..n]);
        tail = after
            .strip_prefix("min")
            .or_else(|| after.strip_prefix('m'))
            .unwrap_or(after);
    }
    if tail.is_empty() && (h.is_some() || m.is_some()) {
        let h = h.map_or(Some(0.0), |h| h.parse::<f64>().ok())?;
        let m = m.map_or(Some(0.0), |m| m.parse::<f64>().ok())?;
        return Some(h + m / 60.0);
    }
    // `Kernel.Float(s, exception: false)` after `tr!(",", ".")`: the whole text is one float
    // literal, never `inf`/`nan`.
    let t = s.replace(',', ".");
    let (end, literal) = ruby_float_prefix(&t);
    (!literal.is_empty() && end == t.len())
        .then(|| literal.parse::<f64>().ok())
        .flatten()
        .filter(|v| v.is_finite())
}

/// The longest prefix of `text` (after leading white space) that Ruby reads as a float, as
/// `String#to_f` does, and the byte offset in `text` where it ends. The literal is
/// `[+-]? (digits ('.' digits)? | '.' digits) ([eE] [+-]? digits)?` with `digits` being
/// `\d+(_\d+)*`, returned without its underscores, so it parses with Rust's `f64`.
///
/// `Kernel#Float` accepts exactly the texts that are their own prefix: `.5` and `1_000` are
/// floats, `1.`, `1.e5`, `1e` and `1__0` are not (checked against Ruby 3.3). A prefix that stops
/// early (`1.e5` gives `1`) is what `to_f` reads. No hexadecimal: `"0x1A".to_f` is `0.0`
/// (`Kernel#Float` reads it as 26; the port refuses it).
fn ruby_float_prefix(text: &str) -> (usize, String) {
    let b = text.as_bytes();
    let mut i = b.iter().take_while(|c| c.is_ascii_whitespace()).count();
    // A run of digits with single underscores between digits; the end offset, or none.
    let digits = |mut at: usize| -> Option<usize> {
        if !b.get(at).is_some_and(u8::is_ascii_digit) {
            return None;
        }
        while let Some(&c) = b.get(at) {
            if c.is_ascii_digit() {
                at += 1;
            } else if c == b'_' && b.get(at + 1).is_some_and(u8::is_ascii_digit) {
                at += 2;
            } else {
                break;
            }
        }
        Some(at)
    };
    let mut end;
    if matches!(b.get(i), Some(b'+' | b'-')) {
        i += 1;
    }
    match digits(i) {
        Some(e) => {
            i = e;
            end = i;
            if b.get(i) == Some(&b'.') {
                if let Some(e) = digits(i + 1) {
                    i = e;
                    end = i;
                }
            }
        }
        None if b.get(i) == Some(&b'.') => match digits(i + 1) {
            Some(e) => {
                i = e;
                end = i;
            }
            None => return (0, String::new()),
        },
        None => return (0, String::new()),
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        let mut j = i + 1;
        if matches!(b.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        if let Some(e) = digits(j) {
            end = e;
        }
    }
    let start = b.iter().take_while(|c| c.is_ascii_whitespace()).count();
    (end, text[start..end].replace('_', ""))
}

/// Whether OpenProject reads `raw` as no hours at all rather than as an invalid number. When
/// `to_hours` finds no number, `TimeEntry#hours=` hands the raw text to the Float attribute
/// type (`ActiveModel::Type::Float#cast_value`): the exact words `Infinity`, `-Infinity` and
/// `NaN` become those values, any other text becomes its `String#to_f`, which is `0.0` for
/// `lots`. `SetAttributesService#set_default_hours` (`set_attributes_service.rb:77-79`) then
/// turns a zero into nil, and the presence validation says "can't be blank". Text with a
/// non-zero prefix (`1.e5`) keeps that value, and the numericality validation, which reads the
/// raw text, says "is invalid".
fn hours_read_as_blank(raw: &str) -> bool {
    if matches!(raw, "Infinity" | "-Infinity" | "NaN") {
        return false;
    }
    let (_, literal) = ruby_float_prefix(raw);
    literal.parse::<f64>().map_or(true, |v| v == 0.0)
}

/// The checks of OpenProject's create path that the port's tables can express, in its words
/// (`en.yml` messages, attribute names `Date`, `Hours`, `Activity`, `Comment`).
///
/// - `spent_on` present (`time_entry.rb:51`); a text that is not a date reads as blank, as the
///   Rails date cast does; not after `9999-12-31` (`base_contract.rb:53-56`).
/// - `hours` present (`time_entry.rb:54-56`), a number (`:58-62`), not negative
///   (`validate_hours_are_in_range`, `base_contract.rb:125-131`), and not zero: the set-attributes
///   service turns `0` into blank (`set_attributes_service.rb:77-79`).
/// - `activity_id` one of the project's active activities (`validate_activity_active`,
///   `base_contract.rb:202-204`). OpenProject also stores an entry with no activity; the port's
///   `time_entries.activity_id` is `NOT NULL`, so a blank activity is refused here.
/// - `comments` at most 1000 characters (`time_entry.rb:64-66`).
/// - `user_id`, when posted, is the caller: logging for another user (`log_time`) is not ported.
///
/// - `spent_on` takes ISO dates only (`2026-11-27`). OpenProject's date cast also reads the
///   other texts `Date._parse` understands.
/// - `activity_id`: `find_active_by_project` reads the base rows and the project's own rows
///   with `active = true`. Legacy per-project override rows (`project_id` and `parent_id` set)
///   are not resolved: an inactive override does not hide its active parent, and an active
///   override is listed beside its parent instead of replacing it.
/// - Hours read by `Kernel#Float` as hexadecimal (`0x1A` is 26 in Ruby) are not accepted.
///
/// Gap, not checked: the instance limits (`time_entries_max_hours_per_entry` and `_per_day`,
/// non-working days, working hours, past months) and custom fields, which the port has no
/// settings or columns for.
fn validate(
    sub: &Submitted,
    activities: &[Activity],
    caller_id: i64,
    posted_user: Option<&str>,
) -> Result<NewEntryFields, Vec<String>> {
    let mut errors = Vec::new();
    let spent_text = sub.spent_on.trim();
    let spent_on = NaiveDate::parse_from_str(spent_text, "%Y-%m-%d").ok();
    // A browser's date input posts years past 9999 as five digits or more; chrono reads them
    // only with a sign, so both spellings are "too late" rather than "blank".
    let year = spent_text
        .trim_start_matches('+')
        .split('-')
        .next()
        .unwrap_or("");
    let beyond_9999 = year.len() > 4 && year.bytes().all(|b| b.is_ascii_digit());
    match spent_on {
        None if beyond_9999 => errors.push(date_too_late()),
        None => errors.push(blank(F_SPENT_ON_ATTR)),
        Some(d) if d > NaiveDate::from_ymd_opt(9999, 12, 31).expect("a valid date") => {
            errors.push(date_too_late());
        }
        Some(_) => {}
    }
    let hours_text = sub.hours.trim();
    let hours = if hours_text.is_empty() {
        errors.push(blank(F_HOURS_ATTR));
        None
    } else {
        match to_hours(hours_text) {
            None if hours_read_as_blank(&sub.hours) => {
                errors.push(blank(F_HOURS_ATTR));
                None
            }
            None => {
                errors.push(invalid(F_HOURS_ATTR));
                None
            }
            Some(h) if h < 0.0 => {
                errors.push(invalid(F_HOURS_ATTR));
                None
            }
            Some(0.0) => {
                errors.push(blank(F_HOURS_ATTR));
                None
            }
            Some(h) => Some(h),
        }
    };
    let activity = sub.activity_id.trim().parse::<i64>().ok();
    if activity.is_none_or(|a| !activities.iter().any(|x| x.id == a)) {
        errors.push(i18n::full_message(
            "activerecord.attributes.time_entry.activity",
            "activerecord.errors.messages.inclusion",
            &[],
        ));
    }
    if sub.comments.chars().count() > COMMENTS_MAX_LENGTH {
        errors.push(i18n::full_message(
            "activerecord.attributes.time_entry.comments",
            "activerecord.errors.messages.too_long",
            &[("count", &COMMENTS_MAX_LENGTH.to_string())],
        ));
    }
    if posted_user.is_some_and(|u| u.trim().parse::<i64>().ok() != Some(caller_id)) {
        errors.push(cannot_log_for_this_work_package().to_string());
    }
    match (spent_on, hours, activity) {
        (Some(spent_on), Some(hours), Some(activity_id)) if errors.is_empty() => {
            Ok(NewEntryFields {
                spent_on,
                hours,
                activity_id,
                // A posted blank comment is stored as `""`, a missing key as NULL (Rails keeps
                // the empty string; the contract only checks the length).
                comments: sub.comments_posted.then(|| sub.comments.clone()),
            })
        }
        _ => Err(errors),
    }
}

/// The validated attributes of a new entry.
#[derive(Debug, Clone, PartialEq)]
struct NewEntryFields {
    spent_on: NaiveDate,
    hours: f64,
    activity_id: i64,
    comments: Option<String>,
}

// ── pages ────────────────────────────────────────────────────────────

/// The page heading. English keeps the port's sentence; German is OpenProject's dialog
/// caption (`caption_log_time_dialog`) and the work package named with its own label.
fn log_time_heading(wp: &op_db::work_packages::WorkPackageRow) -> String {
    let id = wp.id;
    i18n::by_locale(
        format!("Log time on work package #{id} “{}”", wp.subject),
        || {
            format!(
                "{} – {} #{id} “{}”",
                i18n::t("caption_log_time_dialog"),
                i18n::t("label_work_package"),
                wp.subject
            )
        },
    )
}

/// The `<title>`: English keeps the port's text, German is the dialog caption.
fn log_time_title(id: i64) -> String {
    i18n::by_locale(format!("Log time on work package #{id}"), || {
        i18n::t("caption_log_time_dialog").to_string()
    })
}

/// The form, with the submitted values and the refusals of the last post (none on first open).
fn render_form(
    wp: &op_db::work_packages::WorkPackageRow,
    activities: &[Activity],
    values: &Submitted,
    errors: &[String],
    token: &str,
) -> String {
    let id = wp.id;
    let errs = if errors.is_empty() {
        String::new()
    } else {
        let items: String = errors
            .iter()
            .map(|l| format!("<li>{}</li>", esc(l)))
            .collect();
        format!(
            "<p class=\"empty\">Could not log time. Nothing was saved.</p>\
<ul class=\"errors\">{items}</ul>"
        )
    };
    let chosen = values.activity_id.trim().parse::<i64>().ok();
    let options: String = activities
        .iter()
        .map(|a| {
            format!(
                "<option value=\"{}\"{}>{}</option>",
                a.id,
                if chosen == Some(a.id) {
                    " selected"
                } else {
                    ""
                },
                esc(&a.name)
            )
        })
        .collect();
    format!(
        "<main><h1>{heading}</h1>{errs}\
<form method=\"post\" action=\"/time_entries\" class=\"time-entry-form\">\
<input type=\"hidden\" name=\"{CSRF_FIELD}\" value=\"{token}\">\
<input type=\"hidden\" name=\"{F_ENTITY_ID}\" value=\"{id}\">\
<input type=\"hidden\" name=\"{F_ENTITY_TYPE}\" value=\"WorkPackage\">\
<p><label>{l_date} <input type=\"date\" name=\"{F_SPENT_ON}\" value=\"{spent_on}\" required></label></p>\
<p><label>{l_hours} <input type=\"text\" name=\"{F_HOURS}\" value=\"{hours}\" required></label></p>\
<p><label>{l_activity} <select name=\"{F_ACTIVITY}\"><option value=\"\"></option>{options}</select></label></p>\
<p><label>{l_comment} <textarea name=\"{F_COMMENTS}\" maxlength=\"{COMMENTS_MAX_LENGTH}\">{comments}</textarea></label></p>\
<button type=\"submit\" class=\"primary\">{submit}</button> \
<a href=\"/work_packages/{id}\">{cancel}</a></form></main>",
        heading = esc(&log_time_heading(wp)),
        l_date = esc(i18n::t("activerecord.attributes.time_entry.spent_on")),
        l_hours = esc(i18n::t("activerecord.attributes.time_entry.hours")),
        l_activity = esc(i18n::t("activerecord.attributes.time_entry.activity")),
        l_comment = esc(i18n::t("activerecord.attributes.time_entry.comments")),
        // `button_log_time` is "Log" in `en.yml`; the port's English stays "Log time".
        submit = esc(i18n::tl("button_log_time", "Log time")),
        cancel = esc(i18n::t("button_cancel")),
        token = esc(token),
        spent_on = esc(&values.spent_on),
        hours = esc(&values.hours),
        comments = esc(&values.comments),
    )
}

/// The page around [`render_form`], per-user and uncached, with the CSRF cookie its token is
/// bound to when this response had to mint one.
fn form_page(
    status: StatusCode,
    ctx: &WriteCtx<'_>,
    wp: &op_db::work_packages::WorkPackageRow,
    activities: &[Activity],
    values: &Submitted,
    errors: &[String],
) -> Response {
    let (cookie, fresh) = match write_guard::cookie_from_headers(ctx.headers) {
        Some(c) => (c, false),
        None => (write_guard::new_cookie_value(), true),
    };
    let token = write_guard::token_for(ctx.secret, &cookie, &actor_key(ctx.who));
    let id = wp.id;
    let html = page_shell_at(
        "/",
        &log_time_title(id),
        &format!(
            "{}{}",
            breadcrumb(),
            render_form(wp, activities, values, errors, &token)
        ),
    );
    let resp = private_no_store((status, Html(html)).into_response());
    with_form_cookie(resp, fresh.then_some(cookie.as_str()), ctx.secure_cookie)
}

/// GET `/work_packages/:id/time_entries/dialog`: the form for the signed-in caller who may log
/// time on this work package.
pub async fn time_entry_form(
    Path(id): Path<i64>,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
) -> Response {
    let Some(pool) = state.db.clone() else {
        return not_connected_page(i18n::t("caption_log_time_dialog"), "this page").into_response();
    };
    let who = who.map(|Extension(w)| w);
    let ctx = WriteCtx::from_request(who.as_ref(), &headers);
    form_core(&PgWpStore { pool }, id, &ctx, Utc::now().date_naive()).await
}

/// Core of [`time_entry_form`], generic over the store. `today` is the date the form starts on
/// (`prefill_time_entry_from_params`, `time_entries_controller.rb:181-183`).
///
/// Gap: OpenProject reads "today" in the user's time zone; this is the UTC date.
pub(super) async fn form_core<S: WpStore + TimeStore>(
    store: &S,
    id: i64,
    ctx: &WriteCtx<'_>,
    today: NaiveDate,
) -> Response {
    let (_login, wp) = match authorize_log_time(store, ctx, id).await {
        Ok(ok) => ok,
        Err(page) => return page,
    };
    let activities = match store.active_activities(wp.project_id).await {
        Ok(a) => a,
        Err(e) => return internal_error(e),
    };
    let values = Submitted {
        spent_on: today.format("%Y-%m-%d").to_string(),
        ..Submitted::default()
    };
    form_page(StatusCode::OK, ctx, &wp, &activities, &values, &[])
}

/// POST `/time_entries`: log time for the signed-in caller.
pub async fn time_entry_create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let Some(pool) = state.db.clone() else {
        return not_connected_page(i18n::t("caption_log_time_dialog"), "this action")
            .into_response();
    };
    let who = who.map(|Extension(w)| w);
    let ctx = WriteCtx::from_request(who.as_ref(), &headers);
    create_core(&PgWpStore { pool }, &ctx, &form).await
}

/// HTTP 422 for a post that names no loggable work package; nothing was saved.
fn entity_refused(line: &str) -> Response {
    status_page(
        StatusCode::UNPROCESSABLE_ENTITY,
        "Time not logged",
        &format!("Could not log time. Nothing was saved. {line}"),
    )
}

/// Core of [`time_entry_create`]: sign-in, the work package the post names, authorization (the
/// one the link and the form use), CSRF, validation, then one write and a 303 back to the work
/// package (`TimeEntriesController#create`, `time_entries_controller.rb:83-99`). A refusal at any
/// step stores nothing; a failed validation shows the form again with the messages.
pub(super) async fn create_core<S: WpStore + TimeStore>(
    store: &S,
    ctx: &WriteCtx<'_>,
    form: &HashMap<String, String>,
) -> Response {
    if !matches!(
        write_guard::caller_of(ctx.who, ctx.allow_anonymous),
        mutation::Caller::Actor { .. }
    ) {
        return sign_in_required(SIGN_IN_TO_LOG_TIME);
    }
    // `entity` is a work package; a meeting is not ported (`ALLOWED_ENTITY_TYPES`).
    if form
        .get(F_ENTITY_TYPE)
        .is_some_and(|t| !t.trim().is_empty() && t.trim() != "WorkPackage")
    {
        return entity_refused(&invalid("activerecord.attributes.time_entry.entity"));
    }
    let Some(id) = form
        .get(F_ENTITY_ID)
        .and_then(|v| v.trim().parse::<i64>().ok())
    else {
        return entity_refused(i18n::t(
            "activerecord.errors.models.time_entry.attributes.entity.blank",
        ));
    };
    let (login, wp) = match authorize_log_time(store, ctx, id).await {
        Ok(ok) => ok,
        Err(page) => return page,
    };
    if !ctx.csrf_ok(form) {
        return forbidden("Missing or invalid form token. Reload the page and try again.");
    }
    let caller_id = match store.user_id(&login).await {
        Ok(Some(uid)) => uid,
        Ok(None) => return internal_error(format!("no user has the login {login}")),
        Err(e) => return internal_error(e),
    };
    let activities = match store.active_activities(wp.project_id).await {
        Ok(a) => a,
        Err(e) => return internal_error(e),
    };
    let submitted = Submitted::from_form(form);
    let posted_user = form
        .get(F_USER_ID)
        .map(String::as_str)
        .filter(|u| !u.trim().is_empty());
    let fields = match validate(&submitted, &activities, caller_id, posted_user) {
        Ok(f) => f,
        Err(errors) => {
            return form_page(
                StatusCode::UNPROCESSABLE_ENTITY,
                ctx,
                &wp,
                &activities,
                &submitted,
                &errors,
            )
        }
    };
    let entry = NewEntry {
        project_id: wp.project_id,
        user_id: caller_id,
        work_package_id: wp.id,
        hours: fields.hours,
        comments: fields.comments,
        activity_id: fields.activity_id,
        spent_on: fields.spent_on,
    };
    match store.insert_entry(entry).await {
        Ok(()) => Redirect::to(&format!("/work_packages/{}", wp.id)).into_response(),
        Err(e) => internal_error(e),
    }
}
