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
//! One locale per server process: [`Locale::De`] unless the environment variable
//! `OP_LOCALE` is `en`. The value is read once. A per-request choice
//! (`Accept-Language`, a user setting) is not wired: the handlers render
//! synchronously from this module and have no request-scoped context to carry a
//! locale through yet (see ADR 0006).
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

/// The locale in force on this thread.
#[must_use]
pub fn current() -> Locale {
    if let Some(l) = OVERRIDE.with(Cell::get) {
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
