//! UI language: German by default, English on request.
//!
//! The pages are written with OpenProject's own i18n keys (`button_save`,
//! `activerecord.attributes.work_package.assigned_to`). [`t`] looks a key up in
//! `data/locale.json`, which `op-codegen-pipeline`'s `harvest_locale` writes from
//! OpenProject's `en.yml` / `de.yml` (never edit it by hand; the key list is
//! `crates/op-codegen-pipeline/config/locale_keys.toml`).
//!
//! # Which locale
//!
//! The process default is [`Locale::De`] unless the environment variable
//! `OP_LOCALE` is `en`. The value is read once.
//!
//! A request may choose its own locale from `Accept-Language`, but only when the
//! server is started with `OP_LOCALE_ACCEPT_LANGUAGE=1`: [`locale_middleware`]
//! then runs the request in a tokio task-local ([`with_request_locale`]), so the
//! choice survives every `await` of the handler and never leaks to another
//! request. Off (the default) every request renders in the process locale, so an
//! English browser still sees German. OpenProject's own order is the user's
//! `language`, then the first `Accept-Language` entry, then the instance
//! default; the port has no per-user language yet (see ADR 0006).
//!
//! # Lookup
//!
//! A key missing in the active language falls back to English; a key missing in
//! English too renders as the key itself, so a gap is visible rather than blank.
//!
//! # Plurals and interpolation
//!
//! Rails plural keys (`one` / `other`) are kept as forms in the table. [`t`]
//! returns `other`; [`tn`] returns `one` for a count of 1 (the rule English and
//! German share). Rails interpolation (`%{count}`) is substituted by [`interp`].
//!
//! # Tests
//!
//! Under `cfg(test)` a test thread that has not chosen a locale renders English,
//! so the pre-existing assertions on the English text keep their meaning; a test
//! that wants German says so with [`use_locale`].

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::OnceLock;

use serde::Deserialize;

/// The embedded table, written by `harvest_locale`.
const LOCALE_JSON: &str = include_str!("../data/locale.json");

/// A UI language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Locale {
    /// German (the default).
    De,
    /// English.
    En,
}

/// The locale a server runs in when `OP_LOCALE` does not say otherwise.
pub const DEFAULT_LOCALE: Locale = Locale::De;

impl Locale {
    /// The locale for an `OP_LOCALE` value: `en` selects English, `de` German;
    /// unset, empty or unknown is [`DEFAULT_LOCALE`].
    #[must_use]
    pub fn from_env_value(v: Option<&str>) -> Self {
        match v.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("en") => Self::En,
            Some("de") => Self::De,
            _ => DEFAULT_LOCALE,
        }
    }

    /// The BCP 47 code, for `<html lang>`.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::De => "de",
            Self::En => "en",
        }
    }
}

/// One language's text: plural forms keep `one` and `other`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Form {
    Text(String),
    Plural(HashMap<String, String>),
}

impl Form {
    fn pick(&self, count: Option<i64>) -> &str {
        match self {
            Self::Text(s) => s,
            Self::Plural(m) => {
                let one = count == Some(1);
                let key = if one { "one" } else { "other" };
                m.get(key)
                    .or_else(|| m.get("other"))
                    .map_or("", String::as_str)
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct Row {
    en: Form,
    de: Option<Form>,
}

#[derive(Debug, Deserialize)]
struct Table {
    keys: HashMap<String, Row>,
}

fn table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| {
        // The file is generated and compared with a fresh harvest in CI; a parse
        // failure here is a build defect, not a runtime condition.
        serde_json::from_str(LOCALE_JSON).unwrap_or(Table {
            keys: HashMap::new(),
        })
    })
}

/// The process-wide locale (`OP_LOCALE`), read once. Tests use the thread locale instead.
#[cfg_attr(test, allow(dead_code))]
fn process_locale() -> Locale {
    static LOCALE: OnceLock<Locale> = OnceLock::new();
    *LOCALE.get_or_init(|| Locale::from_env_value(std::env::var("OP_LOCALE").ok().as_deref()))
}

thread_local! {
    /// A locale chosen for the current thread (tests).
    static OVERRIDE: Cell<Option<Locale>> = const { Cell::new(None) };
}

tokio::task_local! {
    /// The locale a request chose (see [`with_request_locale`]).
    static REQUEST_LOCALE: Locale;
}

/// The locale in force on this thread or request: a thread override (tests),
/// else the locale the request chose, else the process locale.
#[must_use]
pub fn current() -> Locale {
    if let Some(l) = OVERRIDE.with(Cell::get) {
        return l;
    }
    if let Ok(l) = REQUEST_LOCALE.try_with(|l| *l) {
        return l;
    }
    #[cfg(test)]
    {
        Locale::En
    }
    #[cfg(not(test))]
    {
        process_locale()
    }
}

/// The locale the server uses for an `OP_LOCALE` value, regardless of the test
/// default; for tests of the real default.
#[cfg(test)]
pub fn production_locale(env_value: Option<&str>) -> Locale {
    Locale::from_env_value(env_value)
}

/// Runs `fut` with `locale` as the current locale of that task. The locale is
/// carried across `await` points (a thread-local would not be: the task may
/// resume on another worker thread).
pub async fn with_request_locale<F: std::future::Future>(locale: Locale, fut: F) -> F::Output {
    REQUEST_LOCALE.scope(locale, fut).await
}

impl Locale {
    /// The locale an `Accept-Language` header asks for, the way OpenProject's
    /// `SetLocalizationService` reads it: the entries are ordered by q-value (a
    /// stable sort, so equal q keeps header order), only the first is looked at,
    /// and it matches by its language prefix (`de-AT` is `de`). `None` when that
    /// first entry is not a supported language (the caller then uses the
    /// default); a later entry is not tried.
    #[must_use]
    pub fn from_accept_language(header: &str) -> Option<Self> {
        let mut entries: Vec<(String, f32)> = header
            .split(',')
            .filter_map(|part| {
                let part = part.trim();
                let (tag, q) = match part.split_once(';') {
                    None => (part, 1.0),
                    Some((tag, rest)) => {
                        let q = rest.trim().strip_prefix("q=")?.trim().parse::<f32>().ok()?;
                        (tag.trim(), q)
                    }
                };
                (!tag.is_empty() && !tag.contains(char::is_whitespace))
                    .then(|| (tag.to_ascii_lowercase(), q))
            })
            .collect();
        entries.sort_by(|a, b| b.1.total_cmp(&a.1));
        let first = &entries.first()?.0;
        match first.split('-').next()? {
            "de" => Some(Self::De),
            "en" => Some(Self::En),
            _ => None,
        }
    }
}

/// Whether requests may choose their locale (`OP_LOCALE_ACCEPT_LANGUAGE=1`), read once.
fn accept_language_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        matches!(
            std::env::var("OP_LOCALE_ACCEPT_LANGUAGE")
                .ok()
                .as_deref()
                .map(str::trim)
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("1" | "true" | "yes")
        )
    })
}

/// The locale a request renders in: its `Accept-Language` when `enabled` and the
/// header names a supported language, else `fallback`.
#[must_use]
pub fn locale_for_request(
    headers: &axum::http::HeaderMap,
    enabled: bool,
    fallback: Locale,
) -> Locale {
    if !enabled {
        return fallback;
    }
    headers
        .get(axum::http::header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .and_then(Locale::from_accept_language)
        .unwrap_or(fallback)
}

/// Axum middleware: runs the request in its locale (see [`locale_for_request`]) and
/// marks the response `Vary: Accept-Language` when the choice was open.
pub async fn locale_middleware(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let enabled = accept_language_enabled();
    let locale = locale_for_request(req.headers(), enabled, process_locale());
    let mut resp = with_request_locale(locale, next.run(req)).await;
    if enabled {
        resp.headers_mut().append(
            axum::http::header::VARY,
            axum::http::HeaderValue::from_static("Accept-Language"),
        );
    }
    resp
}

/// Makes `locale` the current locale on this thread until the guard drops.
#[must_use = "the locale is restored when the guard is dropped"]
pub fn use_locale(locale: Locale) -> LocaleGuard {
    let prev = OVERRIDE.with(|c| c.replace(Some(locale)));
    LocaleGuard { prev }
}

/// Restores the previous thread locale on drop.
pub struct LocaleGuard {
    prev: Option<Locale>,
}

impl Drop for LocaleGuard {
    fn drop(&mut self) {
        OVERRIDE.with(|c| c.set(self.prev));
    }
}

/// The text for `key` in `locale` from `table`: the locale's own text, else
/// English, else the key itself.
fn lookup_in<'a>(table: &'a Table, key: &'a str, count: Option<i64>, locale: Locale) -> &'a str {
    let Some(row) = table.keys.get(key) else {
        return key;
    };
    let form = match locale {
        Locale::De => row.de.as_ref().unwrap_or(&row.en),
        Locale::En => &row.en,
    };
    form.pick(count)
}

fn lookup(key: &'static str, count: Option<i64>, locale: Locale) -> &'static str {
    lookup_in(table(), key, count, locale)
}

/// The text for `key` in the current locale. English when the language lacks the
/// key; the key itself when no language has it. Plural keys return `other`.
#[must_use]
pub fn t(key: &'static str) -> &'static str {
    lookup(key, None, current())
}

/// [`t`] for a plural key: `one` when `count` is 1, else `other`.
#[must_use]
pub fn tn(key: &'static str, count: i64) -> &'static str {
    lookup(key, Some(count), current())
}

/// [`t`] where the port's English text differs from OpenProject's `en.yml` for the
/// same field (the port says "Due date", `en.yml` says "Finish date"): English
/// keeps the port's `legacy_en`; German takes the harvested German text for
/// `key`, or `legacy_en` when the table has none. Each use is a field the two
/// systems name differently, so the German reads as OpenProject's own.
#[must_use]
pub fn tl(key: &'static str, legacy_en: &'static str) -> &'static str {
    match current() {
        Locale::En => legacy_en,
        Locale::De => table()
            .keys
            .get(key)
            .and_then(|r| r.de.as_ref())
            .map_or(legacy_en, |f| f.pick(None)),
    }
}

/// The text for a message composed per language: `en` as the port wrote it, and
/// in German whatever `de` builds from OpenProject's own keys. For a sentence
/// that has no key of its own, where the English wording must not change.
#[must_use]
pub fn by_locale(en: String, de: impl FnOnce() -> String) -> String {
    match current() {
        Locale::En => en,
        Locale::De => de(),
    }
}

/// A Rails full error message, `errors.format` = `%{attribute} %{message}`: the
/// attribute's name (`activerecord.attributes.<model>.<attribute>`) and the
/// message (`activerecord.errors.messages.<code>`, or a model-specific key)
/// joined by one space. `args` fill the message's own `%{...}` placeholders
/// (`%{count}`, `%{date}`). Rails and `rails-i18n` define the format itself; it
/// is the same in English and German, so it is not a harvested key.
#[must_use]
pub fn full_message(
    attribute_key: &'static str,
    message_key: &'static str,
    args: &[(&str, &str)],
) -> String {
    interp(
        "%{attribute} %{message}",
        &[
            ("attribute", t(attribute_key)),
            ("message", &interp(t(message_key), args)),
        ],
    )
}

/// [`t`] with the first letter upper-cased (OpenProject's `upcase_first`).
#[must_use]
pub fn tu(key: &'static str) -> String {
    let text = t(key);
    let mut chars = text.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The full month name (Rails `date.month_names`), `month` in 1..=12.
#[must_use]
pub fn month_name(month: u32) -> &'static str {
    const KEYS: [&str; 12] = [
        "date.month_names.1",
        "date.month_names.2",
        "date.month_names.3",
        "date.month_names.4",
        "date.month_names.5",
        "date.month_names.6",
        "date.month_names.7",
        "date.month_names.8",
        "date.month_names.9",
        "date.month_names.10",
        "date.month_names.11",
        "date.month_names.12",
    ];
    KEYS.get((month as usize).wrapping_sub(1))
        .map_or("", |k| t(k))
}

/// The abbreviated weekday (Rails `date.abbr_day_names`): 0 is Sunday, 1 Monday.
#[must_use]
pub fn abbr_day_name(day: u32) -> &'static str {
    const KEYS: [&str; 7] = [
        "date.abbr_day_names.0",
        "date.abbr_day_names.1",
        "date.abbr_day_names.2",
        "date.abbr_day_names.3",
        "date.abbr_day_names.4",
        "date.abbr_day_names.5",
        "date.abbr_day_names.6",
    ];
    KEYS.get(day as usize).map_or("", |k| t(k))
}

/// Substitute Rails `%{name}` placeholders in one pass: a value that itself
/// contains `%{...}` is not substituted again. An unknown placeholder is left as is.
#[must_use]
pub fn interp(text: &str, args: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("%{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find('}') {
            Some(end) => {
                let name = &after[..end];
                match args.iter().find(|(n, _)| *n == name) {
                    Some((_, v)) => out.push_str(v),
                    None => out.push_str(&rest[start..start + 2 + end + 1]),
                }
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// `<html lang>` for the current locale.
#[must_use]
pub fn html_lang() -> &'static str {
    current().code()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_locale_is_german() {
        assert_eq!(DEFAULT_LOCALE, Locale::De);
        assert_eq!(production_locale(None), Locale::De);
        assert_eq!(production_locale(Some("")), Locale::De);
        assert_eq!(
            production_locale(Some("fr")),
            Locale::De,
            "unknown → default"
        );
    }

    #[test]
    fn op_locale_selects_the_language() {
        assert_eq!(Locale::from_env_value(Some("en")), Locale::En);
        assert_eq!(Locale::from_env_value(Some(" EN ")), Locale::En);
        assert_eq!(Locale::from_env_value(Some("de")), Locale::De);
        assert_eq!(Locale::En.code(), "en");
        assert_eq!(Locale::De.code(), "de");
    }

    #[test]
    fn german_text_comes_from_the_table() {
        let _g = use_locale(Locale::De);
        assert_eq!(t("button_save"), "Speichern");
        assert_eq!(html_lang(), "de");
        drop(_g);
        let _g = use_locale(Locale::En);
        assert_eq!(t("button_save"), "Save");
        assert_eq!(html_lang(), "en");
    }

    #[test]
    fn the_guard_restores_the_previous_locale() {
        assert_eq!(current(), Locale::En, "the test default");
        {
            let _g = use_locale(Locale::De);
            assert_eq!(current(), Locale::De);
            {
                let _h = use_locale(Locale::En);
                assert_eq!(current(), Locale::En);
            }
            assert_eq!(current(), Locale::De);
        }
        assert_eq!(current(), Locale::En);
    }

    #[test]
    fn a_key_missing_everywhere_renders_as_the_key() {
        let _g = use_locale(Locale::De);
        assert_eq!(t("no.such.key"), "no.such.key");
    }

    fn fixture_table() -> Table {
        serde_json::from_str(
            r#"{"keys":{
                "both": {"en": "Save", "de": "Speichern"},
                "only_en": {"en": "English only"},
                "plural": {"en": {"one": "%{count} item", "other": "%{count} items"},
                           "de": {"one": "%{count} Eintrag", "other": "%{count} Einträge"}}
            }}"#,
        )
        .unwrap()
    }

    #[test]
    fn a_key_missing_in_german_falls_back_to_english() {
        let t = fixture_table();
        assert_eq!(lookup_in(&t, "both", None, Locale::De), "Speichern");
        assert_eq!(lookup_in(&t, "only_en", None, Locale::De), "English only");
        assert_eq!(lookup_in(&t, "only_en", None, Locale::En), "English only");
    }

    #[test]
    fn a_key_in_no_language_is_returned_as_the_key() {
        let t = fixture_table();
        assert_eq!(lookup_in(&t, "absent.key", None, Locale::De), "absent.key");
        assert_eq!(lookup_in(&t, "absent.key", None, Locale::En), "absent.key");
    }

    #[test]
    fn a_plural_key_follows_the_count_in_each_language() {
        let t = fixture_table();
        assert_eq!(
            lookup_in(&t, "plural", Some(1), Locale::De),
            "%{count} Eintrag"
        );
        assert_eq!(
            lookup_in(&t, "plural", Some(3), Locale::De),
            "%{count} Einträge"
        );
        assert_eq!(
            lookup_in(&t, "plural", Some(1), Locale::En),
            "%{count} item"
        );
        assert_eq!(lookup_in(&t, "plural", None, Locale::En), "%{count} items");
    }

    #[test]
    fn plural_forms_pick_one_for_a_count_of_one() {
        let f = Form::Plural(HashMap::from([
            ("one".to_string(), "%{count} item".to_string()),
            ("other".to_string(), "%{count} items".to_string()),
        ]));
        assert_eq!(f.pick(Some(1)), "%{count} item");
        assert_eq!(f.pick(Some(0)), "%{count} items");
        assert_eq!(f.pick(Some(2)), "%{count} items");
        assert_eq!(f.pick(None), "%{count} items", "no count → other");
    }

    /// The words the pages used before they were looked up, for every key whose
    /// `en.yml` text equals the old literal. Under `en` a converted string must
    /// render exactly as it did. (Fields the port names differently from
    /// `en.yml` go through [`tl`] and are pinned where they are used.)
    #[test]
    fn english_is_the_old_literal_for_every_converted_key() {
        let _g = use_locale(Locale::En);
        let old: &[(&str, &str)] = &[
            ("attributes.subject", "Subject"),
            ("attributes.project", "Project"),
            ("attributes.status", "Status"),
            ("attributes.type", "Type"),
            ("attributes.priority", "Priority"),
            ("attributes.author", "Author"),
            ("attributes.assigned_to", "Assignee"),
            ("attributes.start_date", "Start date"),
            ("attributes.description", "Description"),
            ("attributes.lock_version", "Lock version"),
            ("attributes.name", "Name"),
            ("attributes.public", "Public"),
            ("attributes.active", "Active"),
            ("attributes.responsible", "Accountable"),
            ("attributes.category", "Category"),
            ("attributes.version", "Version"),
            ("attributes.due_date", "Finish date"),
            ("attributes.estimated_hours", "Work"),
            ("attributes.derived_estimated_hours", "Total work"),
            ("activerecord.attributes.project.identifier", "Identifier"),
            ("activerecord.attributes.work_package.parent", "Parent"),
            ("activerecord.attributes.work_package.duration", "Duration"),
            (
                "activerecord.attributes.work_package.remaining_hours",
                "Remaining work",
            ),
            (
                "activerecord.attributes.work_package.derived_remaining_hours",
                "Total remaining work",
            ),
            (
                "activerecord.attributes.work_package.done_ratio",
                "% Complete",
            ),
            (
                "activerecord.attributes.work_package.derived_done_ratio",
                "Total % complete",
            ),
            (
                "activerecord.attributes.work_package.include_non_working_days.title",
                "Working days",
            ),
            (
                "activerecord.attributes.work_package.include_non_working_days.true",
                "include non-working days",
            ),
            (
                "activerecord.attributes.work_package.include_non_working_days.false",
                "working days only",
            ),
            ("button_edit", "Edit"),
            ("button_duplicate", "Duplicate"),
            ("button_delete", "Delete"),
            ("button_watch", "Watch"),
            ("button_unwatch", "Unwatch"),
            ("button_save", "Save"),
            ("button_cancel", "Cancel"),
            ("button_create", "Create"),
            ("label_work_package_new", "New work package"),
            ("label_work_package", "Work package"),
            ("label_work_package_plural", "Work packages"),
            ("label_project", "Project"),
            ("label_project_plural", "Projects"),
            ("label_status", "Status"),
            ("label_status_plural", "Statuses"),
            ("label_type_plural", "Types"),
            ("label_user_plural", "Users"),
            ("label_calendar", "Calendar"),
            ("boards.label_board", "Board"),
            ("label_sort", "Sort"),
            ("forums.show.sort.newest", "Newest"),
            ("label_previous", "Previous"),
            ("label_next", "Next"),
            ("label_not_found", "not found"),
            ("label_overview", "Overview"),
            ("label_activity", "Activity"),
            ("label_version", "Version"),
            ("work_packages.delete_dialog.title", "Delete work package"),
            ("permission_edit_project", "Edit project"),
            ("label_work_package_edit", "Edit work package %{name}"),
            (
                "notice_file_not_found",
                "The page you were trying to access doesn't exist or has been removed.",
            ),
            (
                "activities.work_packages.activity_tab.no_results_title_text",
                "No activity to display",
            ),
            (
                "work_package_relations_tab.index.blankslate_heading",
                "No relations",
            ),
            ("work_package_relations_tab.lag.subject", "Lag"),
            (
                "work_packages.datepicker_modal.mode.title",
                "Scheduling mode",
            ),
            ("scheduling.manual", "set to Manual"),
            ("scheduling.automatic", "set to Automatic"),
            ("text_journal_deleted_no_detail", "%{label} deleted"),
            ("text_journal_deleted", "%{label} deleted (%{old})"),
            ("text_journal_set_to", "%{label} set to %{value}"),
            (
                "text_journal_changed_plain",
                "%{label} changed from %{old} %{linebreak}to %{new}",
            ),
            ("activerecord.models.relation", "Relations"),
            ("activerecord.models.time_entry", "Time entries"),
            ("activerecord.models.issue_priority", "Priorities"),
            ("caption_log_time_dialog", "Log time"),
            ("button_log_time", "Log"),
            ("activerecord.attributes.time_entry.spent_on", "Date"),
            ("activerecord.attributes.time_entry.hours", "Hours"),
            ("activerecord.attributes.time_entry.activity", "Activity"),
            ("activerecord.attributes.time_entry.comments", "Comment"),
            ("activerecord.attributes.time_entry.entity", "Logged for"),
            ("activerecord.errors.messages.blank", "can't be blank."),
            ("activerecord.errors.messages.invalid", "is invalid."),
            (
                "activerecord.errors.messages.too_long",
                "is too long (maximum is %{count} characters).",
            ),
            (
                "activerecord.errors.messages.inclusion",
                "is not set to one of the allowed values.",
            ),
            (
                "activerecord.errors.messages.before_or_equal_to",
                "must be before or equal to %{date}.",
            ),
            ("activerecord.errors.messages.does_not_exist", "does not exist."),
            (
                "activerecord.errors.messages.error_unauthorized",
                "may not be accessed.",
            ),
            (
                "activerecord.errors.models.time_entry.attributes.base.cannot_log_for_this_work_package",
                "You don't have permissions to log time for this work package.",
            ),
            (
                "activerecord.errors.models.time_entry.attributes.entity.blank",
                "Logged for can't be blank.",
            ),
            (
                "activerecord.errors.models.work_package.attributes.parent.cannot_be_milestone",
                "cannot be a milestone.",
            ),
            (
                "activerecord.errors.models.work_package.attributes.parent.cannot_be_in_another_project",
                "cannot be in another project.",
            ),
            (
                "api_v3.errors.validation.invalid_user_assigned_to_work_package",
                "The chosen user is not allowed to be '%{property}' for this work package.",
            ),
            ("label_please_login", "Please log in"),
            ("label_logout", "Sign out"),
            (
                "notice_not_authorized",
                "You are not authorized to access this page.",
            ),
            (
                "text_work_packages_destroy_confirmation",
                "Are you sure you want to delete the selected work package(s)?",
            ),
        ];
        for (key, english) in old {
            assert_eq!(t(key), *english, "{key}");
        }
        for (key, english) in [
            (
                "work_package_relations_tab.relations.label_relates_plural",
                "Related to",
            ),
            (
                "work_package_relations_tab.relations.label_follows_plural",
                "Predecessors (before)",
            ),
            (
                "work_package_relations_tab.relations.label_precedes_plural",
                "Successors (after)",
            ),
            (
                "work_package_relations_tab.relations.label_blocked_plural",
                "Blocked by",
            ),
            (
                "work_package_relations_tab.relations.label_parent_plural",
                "Parent",
            ),
            (
                "work_package_relations_tab.relations.label_child_plural",
                "Children",
            ),
        ] {
            assert_eq!(tu(key), english, "{key}");
        }
        assert_eq!(tn("datetime.distance_in_words.x_days", 1), "%{count} day");
        assert_eq!(tn("datetime.distance_in_words.x_days", 2), "%{count} days");
        assert_eq!(
            [abbr_day_name(1), abbr_day_name(0), month_name(12)],
            ["Mon", "Sun", "December"]
        );
    }

    /// Every key a call in `src/` names is in the harvested file: a key that is
    /// not would render as the key itself.
    #[test]
    fn every_key_the_code_uses_is_in_the_locale_file() {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        let mut files = Vec::new();
        walk(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut files,
        );
        let mut checked = 0;
        for f in files {
            if f.file_name().is_some_and(|n| n == "i18n.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&f).unwrap();
            // A key passed on as a plain literal (`full_message`'s arguments, the
            // attribute-name constants) is checked too: the two long prefixes only
            // ever start a key.
            for (at, _) in text
                .match_indices("\"activerecord.")
                .chain(text.match_indices("\"api_v3."))
            {
                let rest = &text[at + 1..];
                let key = &rest[..rest.find('"').unwrap()];
                assert!(
                    table().keys.contains_key(key),
                    "{}: key `{key}` is not in data/locale.json",
                    f.display()
                );
                checked += 1;
            }
            for needle in ["t(\"", "tl(\"", "tu(\"", "tn(\""] {
                for (at, _) in text.match_indices(needle) {
                    let prev = text[..at].chars().next_back();
                    if prev.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                        continue;
                    }
                    let rest = &text[at + needle.len()..];
                    let key = &rest[..rest.find('"').unwrap()];
                    assert!(
                        table().keys.contains_key(key),
                        "{}: key `{key}` is not in data/locale.json; add it to \
                         crates/op-codegen-pipeline/config/locale_keys.toml and re-harvest",
                        f.display()
                    );
                    checked += 1;
                }
            }
        }
        assert!(checked > 50, "the scan found only {checked} calls");
        for m in 1..=12 {
            assert!(!month_name(m).starts_with("date."), "month {m}");
        }
        for d in 0..7 {
            assert!(!abbr_day_name(d).starts_with("date."), "day {d}");
        }
    }

    /// A Rails full message is `%{attribute} %{message}`; the words come from the
    /// two keys in the current language.
    #[test]
    fn a_full_message_is_the_attribute_then_the_message() {
        let hours = "activerecord.attributes.time_entry.hours";
        let blank = "activerecord.errors.messages.blank";
        let _g = use_locale(Locale::En);
        assert_eq!(full_message(hours, blank, &[]), "Hours can't be blank.");
        assert_eq!(
            full_message(
                "activerecord.attributes.time_entry.comments",
                "activerecord.errors.messages.too_long",
                &[("count", "1000")]
            ),
            "Comment is too long (maximum is 1000 characters)."
        );
        drop(_g);
        let _g = use_locale(Locale::De);
        assert_eq!(
            full_message(hours, blank, &[]),
            "Stunden muss ausgefüllt werden.",
            "the exact German of de.yml, joined by errors.format"
        );
        assert_eq!(
            full_message(
                "activerecord.attributes.time_entry.comments",
                "activerecord.errors.messages.too_long",
                &[("count", "1000")]
            ),
            "Kommentar ist zu lang (nicht mehr als 1000 Zeichen)."
        );
        assert_eq!(
            full_message(
                "activerecord.attributes.time_entry.spent_on",
                "activerecord.errors.messages.before_or_equal_to",
                &[("date", "9999-12-31")]
            ),
            "Datum muss vor oder gleich 9999-12-31 sein."
        );
    }

    #[test]
    fn german_texts_of_the_refusals_are_openprojects_own() {
        let _g = use_locale(Locale::De);
        assert_eq!(
            t("notice_not_authorized"),
            "Sie sind nicht berechtigt, auf diese Seite zuzugreifen."
        );
        assert_eq!(t("caption_log_time_dialog"), "Zeit buchen");
        assert_eq!(t("button_log_time"), "Buchen");
        assert_eq!(t("label_please_login"), "Anmelden");
        assert_eq!(t("label_logout"), "Abmelden");
        // `tl`: English keeps the port's word, German takes OpenProject's.
        assert_eq!(
            tl("notice_not_authorized", "You are not allowed to do that."),
            "Sie sind nicht berechtigt, auf diese Seite zuzugreifen."
        );
        assert_eq!(tl("label_project_plural", "projects"), "Projekte");
        drop(_g);
        let _g = use_locale(Locale::En);
        assert_eq!(
            tl("notice_not_authorized", "You are not allowed to do that."),
            "You are not allowed to do that."
        );
        assert_eq!(tl("label_project_plural", "projects"), "projects");
    }

    #[test]
    fn by_locale_builds_german_only_in_german() {
        let _g = use_locale(Locale::En);
        assert_eq!(by_locale("en".to_string(), || panic!("not built")), "en");
        drop(_g);
        let _g = use_locale(Locale::De);
        assert_eq!(by_locale("en".to_string(), || "de".to_string()), "de");
    }

    #[test]
    fn accept_language_is_read_like_openproject_reads_it() {
        use Locale::{De, En};
        let l = Locale::from_accept_language;
        assert_eq!(l("de"), Some(De));
        assert_eq!(l("en-US,en;q=0.9"), Some(En));
        assert_eq!(l("de-AT,de;q=0.9,en;q=0.5"), Some(De), "prefix match");
        assert_eq!(
            l("en;q=0.5, de;q=0.9"),
            Some(De),
            "ordered by q, not by position"
        );
        assert_eq!(l("DE-ch"), Some(De), "case folded");
        // Only the first entry counts: OpenProject does not try the next one.
        assert_eq!(l("fr,de;q=0.5"), None);
        assert_eq!(l("fr"), None);
        assert_eq!(l(""), None);
        assert_eq!(l("*"), None);
        assert_eq!(l("de;q=x"), None, "an unreadable q drops the entry");
    }

    #[test]
    fn a_request_picks_its_language_only_when_enabled() {
        use axum::http::{header, HeaderMap, HeaderValue};
        let mut h = HeaderMap::new();
        h.insert(
            header::ACCEPT_LANGUAGE,
            HeaderValue::from_static("en-US,en"),
        );
        assert_eq!(locale_for_request(&h, true, Locale::De), Locale::En);
        assert_eq!(
            locale_for_request(&h, false, Locale::De),
            Locale::De,
            "off: an English browser still gets the process locale"
        );
        h.insert(header::ACCEPT_LANGUAGE, HeaderValue::from_static("fr"));
        assert_eq!(locale_for_request(&h, true, Locale::De), Locale::De);
        assert_eq!(
            locale_for_request(&HeaderMap::new(), true, Locale::De),
            Locale::De
        );
    }

    /// The request's locale is a task-local: it survives an `await` that moves the
    /// task to another worker thread, which a thread-local would not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_request_locale_survives_awaits_and_does_not_leak() {
        let mut tasks = Vec::new();
        for i in 0..16 {
            let want = if i % 2 == 0 { Locale::De } else { Locale::En };
            tasks.push(tokio::spawn(with_request_locale(want, async move {
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                    assert_eq!(current(), want, "task {i}");
                }
                t("button_save")
            })));
        }
        for (i, task) in tasks.into_iter().enumerate() {
            let text = task.await.unwrap();
            assert_eq!(text, if i % 2 == 0 { "Speichern" } else { "Save" });
        }
        // Outside any request the test default applies again.
        assert_eq!(current(), Locale::En);
    }

    #[test]
    fn interpolation_substitutes_named_placeholders() {
        assert_eq!(
            interp(
                "%{count} of %{total} (%{x})",
                &[("count", "3"), ("total", "9")]
            ),
            "3 of 9 (%{x})"
        );
        assert_eq!(
            interp("%{a} %{b}", &[("a", "%{b}"), ("b", "B")]),
            "%{b} B",
            "a substituted value is not substituted again"
        );
        assert_eq!(interp("100% {x} %{open", &[]), "100% {x} %{open");
    }
}
