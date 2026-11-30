//! Work-package full-page tabs: Overview · Activity · Relations (Klickwege K3,
//! row 8).
//!
//! OpenProject serves the tabs as plain links on the work-package page:
//! `config/routes.rb:709-721` declares `get "(/:tab)" => "work_packages#show"` on
//! the member of `resources :work_packages`, so `/work_packages/:id/activity` and
//! `/work_packages/:id/relations` are the same page with another tab selected
//! (OpenProject itself scopes that route under `/projects/:project_id`; the
//! unscoped `resources :work_packages` at `routes.rb:1300` carries only
//! `index show new`, so this port mirrors the tab segment on the unscoped path
//! it already serves the page under). The overview tab is the plain
//! `/work_packages/:id`.
//!
//! The renderers here are pure (rows in, HTML out) so they test without a
//! database; the two handlers resolve names and rows through the same
//! repositories the JSON handlers use (`op-api` `/work_packages/:id/activities`
//! → `JournalRepository`, `/relations` → `RelationRepository`).
//!
//! # Differences from OpenProject
//!
//! * Names (status, users, parent, ...) are resolved without visibility checks;
//!   OpenProject shows "a non-visible …" for a record the reader may not see.
//!   The detail page has no per-work-package check either, so neither do these
//!   tabs.
//! * A related work package this port cannot load is skipped; OpenProject
//!   renders a ghost placeholder ("Related work package", "This is not visible
//!   to you due to permissions.", `ghost_relation_*`) for a non-visible one.
//! * Journal notes are plain text; OpenProject renders them as markdown.
//! * Dates print as ISO (`2026-11-01`); OpenProject uses `format_date`
//!   (`%m/%d/%Y` by default).
//! * Internal (`restricted`) journals are left out: there is no
//!   `view_internal_comments` permission here.
//! * A journal that changed only fields this port does not track and has no
//!   notes is left out of the list (it would be an empty entry).
//! * Not built: the files tab, custom-field / attachment / file-link journal
//!   details, the description diff view, relation editing, and the closest
//!   relation / date rows of the relations tab. `labels`, `target_versions` and
//!   `observed_in_versions` are not columns of this port's journal data.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::extract::{Extension, Path, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Response};
use chrono::{DateTime, Utc};

use op_db::journals::{JournalWithWorkPackageData, WorkPackageJournalRow};
use op_db::repository::Repository;
use op_db::{
    CategoryRepository, JournalRepository, Pagination, PriorityRepository, ProjectRepository,
    RelationRepository, RelationRow, StatusRepository, TypeRepository, UserRepository,
    VersionRepository,
};

use super::{
    esc, internal_error, lookup_wp, not_connected_page, page_shell_at, private_no_store,
    wp_detail_toolbar, WriteCtx,
};
use crate::health::AppState;
use crate::i18n;
use crate::signin::Who;
use crate::write_guard::PgWpStore;

/// Upper bound on journals / relations read for one page (no paging UI yet).
/// The activity tab keeps the NEWEST journals when there are more.
const PAGE_LIMIT: i64 = 1000;

/// The tabs of the full page, in OpenProject's order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Overview,
    Activity,
    Relations,
}

impl Tab {
    const ALL: [Tab; 3] = [Tab::Overview, Tab::Activity, Tab::Relations];

    fn label(self) -> &'static str {
        match self {
            Tab::Overview => i18n::t("label_overview"),
            Tab::Activity => i18n::t("label_activity"),
            Tab::Relations => i18n::t("activerecord.models.relation"),
        }
    }

    fn href(self, id: i64) -> String {
        match self {
            Tab::Overview => format!("/work_packages/{id}"),
            Tab::Activity => format!("/work_packages/{id}/activity"),
            Tab::Relations => format!("/work_packages/{id}/relations"),
        }
    }
}

/// The tab bar: plain links, the current one carries `aria-current="page"`.
pub fn tab_bar(id: i64, current: Tab) -> String {
    let mut out = String::from("<nav class=\"wp-tabs\" aria-label=\"Work package tabs\">");
    for tab in Tab::ALL {
        let aria = if tab == current {
            " aria-current=\"page\""
        } else {
            ""
        };
        out.push_str(&format!(
            "<a href=\"{}\"{aria}>{}</a>",
            esc(&tab.href(id)),
            tab.label()
        ));
    }
    out.push_str("</nav>");
    out
}

// ── Activity ─────────────────────────────────────────────────────────

/// Display names for the ids a journal diff mentions. `user` also holds the
/// journal authors; `parent` holds parent work package subjects.
#[derive(Debug, Default)]
pub struct Names {
    pub status: HashMap<i64, String>,
    pub types: HashMap<i64, String>,
    pub priority: HashMap<i64, String>,
    pub project: HashMap<i64, String>,
    pub user: HashMap<i64, String>,
    pub category: HashMap<i64, String>,
    pub version: HashMap<i64, String>,
    pub parent: HashMap<i64, String>,
}

/// A named association whose record is missing reads as blank, so the sentence
/// becomes "set to" / "deleted" (OpenProject's `NamedAssociation` renders a
/// missing object as an empty value, then `render_ternary_detail_text`).
fn named(map: &HashMap<i64, String>, id: i64) -> Option<String> {
    map.get(&id).cloned()
}

/// OpenProject's ternary detail text (`JournalFormatter::Base#render_ternary_detail_text`,
/// `acts_as_journalized/lib/journal_formatter/base.rb`, with the locale strings
/// `text_journal_set_to`, `text_journal_deleted`, `text_journal_deleted_no_detail`,
/// `text_journal_changed_plain` from `config/locales/en.yml:7471-7482`). The html
/// variant wraps the label in `<strong>` and values in `<i>` (`format_html_details`),
/// a removed value in `<strike>`. Every dynamic part is escaped.
fn sentence(label: &str, old: Option<String>, new: Option<String>) -> String {
    let label = format!("<strong>{}</strong>", esc(label));
    match (old, new) {
        (None, None) => i18n::interp(
            i18n::t("text_journal_deleted_no_detail"),
            &[("label", &label)],
        ),
        (Some(old), None) => i18n::interp(
            i18n::t("text_journal_deleted"),
            &[
                ("label", &label),
                ("old", &format!("<strike><i>{}</i></strike>", esc(&old))),
            ],
        ),
        (None, Some(new)) => i18n::interp(
            i18n::t("text_journal_set_to"),
            &[
                ("label", &label),
                ("value", &format!("<i>{}</i>", esc(&new))),
            ],
        ),
        (Some(old), Some(new)) => i18n::interp(
            i18n::t("text_journal_changed_plain"),
            &[
                ("label", &label),
                ("old", &format!("<i>{}</i>", esc(&old))),
                ("linebreak", ""),
                ("new", &format!("<i>{}</i>", esc(&new))),
            ],
        ),
    }
}

/// `Diff` formatter (description): the label with a changed/set/deleted verb;
/// OpenProject appends a "Details" link to a diff view this port has no page for.
/// `en.yml` has no bare "set" / "changed" sentence (its diff sentences carry the
/// link), so English keeps the port's words and German says "aktualisiert"
/// (`text_journal_changed_no_detail`) for both.
fn text_sentence(label: &str, old: bool, new: bool) -> String {
    let label = format!("<strong>{}</strong>", esc(label));
    let args = [("label", label.as_str())];
    match (old, new) {
        (_, false) => i18n::interp(i18n::t("text_journal_deleted_no_detail"), &args),
        (false, true) => i18n::interp(
            i18n::tl("text_journal_changed_no_detail", "%{label} set"),
            &args,
        ),
        (true, true) => i18n::interp(
            i18n::tl("text_journal_changed_no_detail", "%{label} changed"),
            &args,
        ),
    }
}

/// Push a sentence when `old != new`; `show` maps a value to its text, `None`
/// meaning blank.
fn diff<T: PartialEq>(
    out: &mut Vec<String>,
    label: &str,
    old: Option<T>,
    new: Option<T>,
    show: impl Fn(T) -> Option<String>,
) {
    if old != new {
        out.push(sentence(label, old.and_then(&show), new.and_then(show)));
    }
}

/// `ChronicDuration` formatter, approximated as `3.5h`.
fn hours(h: f64) -> String {
    let s = format!("{h:.2}");
    format!("{}h", s.trim_end_matches('0').trim_end_matches('.'))
}

fn diff_hours(out: &mut Vec<String>, label: &str, old: Option<f64>, new: Option<f64>) {
    diff(
        out,
        label,
        old.map(f64::to_bits),
        new.map(f64::to_bits),
        |b| Some(hours(f64::from_bits(b))),
    );
}

fn percent(p: i32) -> Option<String> {
    Some(format!("{p}%"))
}

/// The detail sentences of journal `cur` against its predecessor `prev`
/// (`Journal#details` is the data diff of consecutive versions). Labels are
/// OpenProject's `human_attribute_name`s, which live in the top-level
/// `activerecord.attributes` of `config/locales/en.yml` (`assigned_to` "Assignee"
/// :2585, `estimated_hours` "Work" :2616, `responsible` "Accountable" :2655, ...);
/// the value shapes follow the formatters registered in
/// `app/models/work_package/journalized.rb:108-143` (named association, public
/// named association, datetime, plaintext, percentage, duration, diff,
/// schedule_manually, ignore_non_working_days).
pub fn change_sentences(
    prev: &WorkPackageJournalRow,
    cur: &WorkPackageJournalRow,
    n: &Names,
) -> Vec<String> {
    let mut out = Vec::new();
    diff(
        &mut out,
        i18n::t("attributes.subject"),
        Some(prev.subject.clone()),
        Some(cur.subject.clone()),
        Some,
    );
    diff(
        &mut out,
        i18n::t("attributes.type"),
        Some(prev.type_id),
        Some(cur.type_id),
        |i| named(&n.types, i),
    );
    diff(
        &mut out,
        i18n::t("attributes.status"),
        Some(prev.status_id),
        Some(cur.status_id),
        |i| named(&n.status, i),
    );
    diff(
        &mut out,
        i18n::t("attributes.priority"),
        Some(prev.priority_id),
        Some(cur.priority_id),
        |i| named(&n.priority, i),
    );
    diff(
        &mut out,
        i18n::t("attributes.assigned_to"),
        prev.assigned_to_id,
        cur.assigned_to_id,
        |i| named(&n.user, i),
    );
    diff(
        &mut out,
        i18n::t("attributes.responsible"),
        prev.responsible_id,
        cur.responsible_id,
        |i| named(&n.user, i),
    );
    diff(
        &mut out,
        i18n::t("attributes.project"),
        Some(prev.project_id),
        Some(cur.project_id),
        |i| named(&n.project, i),
    );
    diff(
        &mut out,
        i18n::t("activerecord.attributes.work_package.parent"),
        prev.parent_id,
        cur.parent_id,
        |i| named(&n.parent, i),
    );
    diff(
        &mut out,
        i18n::t("attributes.category"),
        prev.category_id,
        cur.category_id,
        |i| named(&n.category, i),
    );
    diff(
        &mut out,
        i18n::t("attributes.version"),
        prev.version_id,
        cur.version_id,
        |i| named(&n.version, i),
    );
    diff(
        &mut out,
        i18n::t("attributes.start_date"),
        prev.start_date,
        cur.start_date,
        |d| Some(d.to_string()),
    );
    diff(
        &mut out,
        i18n::t("attributes.due_date"),
        prev.due_date,
        cur.due_date,
        |d| Some(d.to_string()),
    );
    diff(
        &mut out,
        i18n::t("activerecord.attributes.work_package.duration"),
        prev.duration,
        cur.duration,
        |d| {
            Some(i18n::interp(
                i18n::tn("datetime.distance_in_words.x_days", i64::from(d)),
                &[("count", &d.to_string())],
            ))
        },
    );
    diff_hours(
        &mut out,
        i18n::t("attributes.estimated_hours"),
        prev.estimated_hours,
        cur.estimated_hours,
    );
    diff_hours(
        &mut out,
        i18n::t("attributes.derived_estimated_hours"),
        prev.derived_estimated_hours,
        cur.derived_estimated_hours,
    );
    diff_hours(
        &mut out,
        i18n::t("activerecord.attributes.work_package.remaining_hours"),
        prev.remaining_hours,
        cur.remaining_hours,
    );
    diff_hours(
        &mut out,
        i18n::t("activerecord.attributes.work_package.derived_remaining_hours"),
        prev.derived_remaining_hours,
        cur.derived_remaining_hours,
    );
    diff(
        &mut out,
        i18n::t("activerecord.attributes.work_package.done_ratio"),
        prev.done_ratio,
        cur.done_ratio,
        percent,
    );
    diff(
        &mut out,
        i18n::t("activerecord.attributes.work_package.derived_done_ratio"),
        prev.derived_done_ratio,
        cur.derived_done_ratio,
        percent,
    );
    // Blank and absent are the same fact (OpenProject's `value.blank?`).
    let text = |d: &Option<String>| d.clone().filter(|s| !s.trim().is_empty());
    let (old_d, new_d) = (text(&prev.description), text(&cur.description));
    if old_d != new_d {
        out.push(text_sentence(
            i18n::t("attributes.description"),
            old_d.is_some(),
            new_d.is_some(),
        ));
    }
    // `ScheduleManually`: `text_journal_label_value` ("%{label} %{value}") with
    // `work_packages.datepicker_modal.mode.title` ("Scheduling mode") and
    // `scheduling.manual` / `scheduling.automatic` ("set to Manual" / "set to
    // Automatic"); the value is not italicised.
    if prev.schedule_manually != cur.schedule_manually {
        let mode = if cur.schedule_manually.unwrap_or(false) {
            i18n::t("scheduling.manual")
        } else {
            i18n::t("scheduling.automatic")
        };
        out.push(format!(
            "<strong>{}</strong> {mode}",
            esc(i18n::t("work_packages.datepicker_modal.mode.title"))
        ));
    }
    // `IgnoreNonWorkingDays`: label `include_non_working_days.title` ("Working
    // days"); the new value is `.true` / `.false`, rendered as "set to".
    if prev.ignore_non_working_days != cur.ignore_non_working_days {
        let value = if cur.ignore_non_working_days {
            i18n::t("activerecord.attributes.work_package.include_non_working_days.true")
        } else {
            i18n::t("activerecord.attributes.work_package.include_non_working_days.false")
        };
        out.push(sentence(
            i18n::t("activerecord.attributes.work_package.include_non_working_days.title"),
            None,
            Some(value.to_string()),
        ));
    }
    diff(
        &mut out,
        i18n::t("attributes.author"),
        Some(prev.author_id),
        Some(cur.author_id),
        |i| named(&n.user, i),
    );
    out
}

/// One rendered journal.
#[derive(Debug, Clone, PartialEq)]
pub struct ActivityEntry {
    pub version: i32,
    pub author: String,
    pub when: String,
    pub notes: Option<String>,
    /// Version 1: OpenProject shows "created this" with no detail list.
    pub created: bool,
    pub changes: Vec<String>,
}

/// Entries oldest first, which is OpenProject's default
/// (`default_comment_sort_order: asc`, `config/constants/settings/definition.rb:387`;
/// "Newest at the bottom", `config/locales/en.yml` `label_sort_asc`).
///
/// Each journal diffs against the previous version in the list; `base` is the
/// data of the journal just before the first one given (the extra row the
/// repository returns when the list is cut), so the oldest shown entry still
/// has a correct diff. Without a base, an entry other than version 1 shows no
/// details rather than a wrong diff. An internal (`restricted`) journal is
/// itself left out, as is one with neither details nor notes.
pub fn build_entries(
    base: Option<&WorkPackageJournalRow>,
    journals: &[JournalWithWorkPackageData],
    names: &Names,
) -> Vec<ActivityEntry> {
    let mut sorted: Vec<&JournalWithWorkPackageData> = journals.iter().collect();
    sorted.sort_by_key(|j| j.journal.version);
    let mut prev: Option<&WorkPackageJournalRow> = base;
    let mut out = Vec::new();
    for j in sorted {
        let created = j.journal.version < 2;
        let changes = match (prev, j.data.as_ref()) {
            (Some(p), Some(c)) if !created => change_sentences(p, c, names),
            _ => Vec::new(),
        };
        if j.data.is_some() {
            prev = j.data.as_ref();
        }
        if j.journal.restricted {
            continue;
        }
        let notes = j.journal.notes.clone().filter(|s| !s.trim().is_empty());
        if !created && changes.is_empty() && notes.is_none() {
            continue;
        }
        let at: DateTime<Utc> = j.journal.created_at;
        out.push(ActivityEntry {
            version: j.journal.version,
            author: names
                .user
                .get(&j.journal.user_id)
                .cloned()
                .unwrap_or_else(|| format!("#{}", j.journal.user_id)),
            when: at.format("%Y-%m-%d %H:%M UTC").to_string(),
            notes,
            created,
            changes,
        });
    }
    out
}

/// The activity tab body: version, author, date, change sentences, notes.
/// `cut` is `(shown, total)` when older journals were not read.
pub fn render_activity(entries: &[ActivityEntry], cut: Option<(i64, i64)>) -> String {
    let note = match cut {
        Some((shown, total)) => {
            format!("<p class=\"cut\">Showing the newest {shown} of {total} changes</p>")
        }
        None => String::new(),
    };
    if entries.is_empty() {
        return format!(
            "<section class=\"wp-activity\">{note}<p class=\"empty\">{}</p></section>",
            esc(i18n::t(
                "activities.work_packages.activity_tab.no_results_title_text"
            ))
        );
    }
    let mut out = format!("<section class=\"wp-activity\">{note}<ol class=\"journals\">");
    for e in entries {
        // OpenProject's anchor is `activity-{version - 1}` (`JournalRow::anchor`).
        out.push_str(&format!(
            "<li class=\"journal\" id=\"activity-{}\" data-version=\"{}\"><h3>{} {} · {} · {}</h3>",
            e.version - 1,
            e.version,
            esc(i18n::t("label_version")),
            e.version,
            esc(&e.author),
            esc(&e.when)
        ));
        if e.created {
            out.push_str("<p class=\"created\">created this work package</p>");
        }
        if !e.changes.is_empty() {
            out.push_str("<ul class=\"journal-details\">");
            for c in &e.changes {
                out.push_str(&format!("<li>{c}</li>"));
            }
            out.push_str("</ul>");
        }
        if let Some(notes) = &e.notes {
            out.push_str(&format!(
                "<p class=\"journal-notes\" style=\"white-space:pre-wrap\">{}</p>",
                esc(notes)
            ));
        }
        out.push_str("</li>");
    }
    out.push_str("</ol></section>");
    out
}

// ── Relations ────────────────────────────────────────────────────────

/// `(type, group title)` in `Relation::ORDERED_TYPES` order, which is the order
/// of `Relation::TYPES.keys` (`app/models/relation.rb:50-52,54-99,101`;
/// `relations_mediator.rb` `relation_groups` maps over `ORDERED_TYPES`), followed
/// by parent and child. The title is the group's
/// `work_package_relations_tab.relations.label_<type>_plural` with `upcase_first`
/// (`index_component.html.erb:47`; `config/locales/en.yml:8370-8410`), checked
/// string by string: relates "related to", follows "predecessors (before)",
/// precedes "successors (after)", duplicates "duplicates", duplicated
/// "duplicated by", blocks "blocks", blocked "blocked by", includes "includes",
/// partof "part of", requires "requires", required "required by".
const RELATION_TYPES: [(&str, &str); 11] = [
    (
        "relates",
        "work_package_relations_tab.relations.label_relates_plural",
    ),
    (
        "follows",
        "work_package_relations_tab.relations.label_follows_plural",
    ),
    (
        "precedes",
        "work_package_relations_tab.relations.label_precedes_plural",
    ),
    (
        "duplicates",
        "work_package_relations_tab.relations.label_duplicates_plural",
    ),
    (
        "duplicated",
        "work_package_relations_tab.relations.label_duplicated_plural",
    ),
    (
        "blocks",
        "work_package_relations_tab.relations.label_blocks_plural",
    ),
    (
        "blocked",
        "work_package_relations_tab.relations.label_blocked_plural",
    ),
    (
        "includes",
        "work_package_relations_tab.relations.label_includes_plural",
    ),
    (
        "partof",
        "work_package_relations_tab.relations.label_partof_plural",
    ),
    (
        "requires",
        "work_package_relations_tab.relations.label_requires_plural",
    ),
    (
        "required",
        "work_package_relations_tab.relations.label_required_plural",
    ),
];

/// Rank and title of the hierarchy groups, after the relation types
/// (`ORDERED_TYPES = [*TYPES.keys, TYPE_PARENT, TYPE_CHILD]`; titles
/// `label_parent_plural` "parent", `label_child_plural` "children").
const PARENT_RANK: usize = RELATION_TYPES.len();
const CHILD_RANK: usize = RELATION_TYPES.len() + 1;

/// One related work package.
#[derive(Debug, Clone, PartialEq)]
pub struct RelatedItem {
    pub relation_id: i64,
    pub other_id: i64,
    pub subject: String,
    /// Only for follows / precedes (`relation_component.rb:89-90`, `:125-126`).
    pub lag: Option<i32>,
    pub description: Option<String>,
}

/// Relations of one kind, as read from the viewed work package.
#[derive(Debug, Clone, PartialEq)]
pub struct RelationGroup {
    pub label: String,
    pub items: Vec<RelatedItem>,
}

/// Group the relations of work package `wp_id` by the type as seen from it:
/// a row whose `from` is `wp_id` keeps its type, a row whose `to` is `wp_id`
/// reads as the symmetric type (`Relation#relation_type_for`, mirrored by
/// `relation_type::symmetric_type`), so `A blocks B` shows as "blocks" on A and
/// "blocked by" on B. Groups follow `ORDERED_TYPES`; items inside a group are
/// ordered by relation id, then related id (`RelationItem#order_key`). A related
/// work package missing from `subjects` is left out (it cannot be linked or
/// named). `parent` and `children` are `(id, subject)` pairs.
pub fn group_relations(
    wp_id: i64,
    rels: &[RelationRow],
    subjects: &HashMap<i64, String>,
    parent: Option<(i64, String)>,
    children: &[(i64, String)],
) -> Vec<RelationGroup> {
    let mut groups: Vec<(usize, String, Vec<RelatedItem>)> = Vec::new();
    let mut add = |rank: usize, label: String, item: RelatedItem| match groups
        .iter_mut()
        .find(|(rk, l, _)| *rk == rank && *l == label)
    {
        Some((_, _, items)) => items.push(item),
        None => groups.push((rank, label, vec![item])),
    };
    for r in rels {
        let (other_id, kind) = if r.from_id == wp_id {
            (r.to_id, r.relation_type.as_str())
        } else if r.to_id == wp_id {
            (
                r.from_id,
                op_db::relation_type::symmetric_type(&r.relation_type),
            )
        } else {
            continue;
        };
        if other_id == wp_id {
            continue;
        }
        let Some(subject) = subjects.get(&other_id) else {
            continue;
        };
        let (rank, label) = match RELATION_TYPES.iter().position(|(t, _)| *t == kind) {
            Some(i) => (i, i18n::tu(RELATION_TYPES[i].1)),
            None => (CHILD_RANK + 1, kind.to_string()),
        };
        let has_lag = matches!(kind, "follows" | "precedes");
        add(
            rank,
            label,
            RelatedItem {
                relation_id: r.id,
                other_id,
                subject: subject.clone(),
                lag: r.lag.filter(|l| has_lag && *l != 0),
                description: r.description.clone().filter(|d| !d.trim().is_empty()),
            },
        );
    }
    let hier = |(id, subject): &(i64, String)| RelatedItem {
        relation_id: 0,
        other_id: *id,
        subject: subject.clone(),
        lag: None,
        description: None,
    };
    if let Some(p) = &parent {
        add(
            PARENT_RANK,
            i18n::tu("work_package_relations_tab.relations.label_parent_plural"),
            hier(p),
        );
    }
    for c in children {
        add(
            CHILD_RANK,
            i18n::tu("work_package_relations_tab.relations.label_child_plural"),
            hier(c),
        );
    }
    groups.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    groups
        .into_iter()
        .map(|(_, label, mut items)| {
            items.sort_by_key(|i| (i.relation_id, i.other_id));
            RelationGroup { label, items }
        })
        .collect()
}

/// `Lag: N days` / `Lag: 1 day` (`relation_component.rb:125-126`,
/// `work_package_relations_tab.lag.subject`, `datetime.distance_in_words.x_days`).
fn lag_text(lag: i32) -> String {
    format!(
        "{}: {}",
        i18n::t("work_package_relations_tab.lag.subject"),
        i18n::interp(
            i18n::tn("datetime.distance_in_words.x_days", i64::from(lag)),
            &[("count", &lag.to_string())],
        )
    )
}

/// The relations tab body: one heading per group, each related work package a
/// link `#id subject` to its page.
pub fn render_relations(groups: &[RelationGroup]) -> String {
    if groups.is_empty() {
        return format!(
            "<section class=\"wp-relations\"><p class=\"empty\">{}</p></section>",
            esc(i18n::t(
                "work_package_relations_tab.index.blankslate_heading"
            ))
        );
    }
    let mut out = String::from("<section class=\"wp-relations\">");
    for g in groups {
        out.push_str(&format!(
            "<h3 class=\"relation-type\">{}</h3><ul>",
            esc(&g.label)
        ));
        for i in &g.items {
            out.push_str(&format!(
                "<li><a href=\"/work_packages/{id}\">#{id} {}</a>",
                esc(&i.subject),
                id = i.other_id
            ));
            if let Some(lag) = i.lag {
                out.push_str(&format!(" <span class=\"lag\">{}</span>", lag_text(lag)));
            }
            if let Some(d) = &i.description {
                out.push_str(&format!(" <span class=\"description\">{}</span>", esc(d)));
            }
            out.push_str("</li>");
        }
        out.push_str("</ul>");
    }
    out.push_str("</section>");
    out
}

// ── Handlers ─────────────────────────────────────────────────────────

/// GET `/work_packages/:id/activity`.
pub async fn work_package_activity(
    Path(id): Path<i64>,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
) -> Response {
    tab_page(id, Tab::Activity, state, headers, who).await
}

/// GET `/work_packages/:id/relations`.
pub async fn work_package_relations(
    Path(id): Path<i64>,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
) -> Response {
    tab_page(id, Tab::Relations, state, headers, who).await
}

/// Collect the display names a set of journals mentions (one pass; users and
/// journal authors share one lookup, parent subjects one batch query).
async fn resolve_names(pool: &sqlx::PgPool, journals: &[JournalWithWorkPackageData]) -> Names {
    let mut status = HashSet::new();
    let mut types = HashSet::new();
    let mut priority = HashSet::new();
    let mut project = HashSet::new();
    let mut users = HashSet::new();
    let mut category = HashSet::new();
    let mut version = HashSet::new();
    let mut parents = HashSet::new();
    for j in journals {
        users.insert(j.journal.user_id);
        let Some(d) = &j.data else { continue };
        status.insert(d.status_id);
        types.insert(d.type_id);
        priority.insert(d.priority_id);
        project.insert(d.project_id);
        users.insert(d.author_id);
        users.extend(d.assigned_to_id);
        users.extend(d.responsible_id);
        category.extend(d.category_id);
        version.extend(d.version_id);
        parents.extend(d.parent_id);
    }
    let mut names = Names::default();
    for id in status {
        if let Ok(Some(r)) = StatusRepository::new(pool.clone()).find_by_id(id).await {
            names.status.insert(id, r.name);
        }
    }
    for id in types {
        if let Ok(Some(r)) = TypeRepository::new(pool.clone()).find_by_id(id).await {
            names.types.insert(id, r.name);
        }
    }
    for id in priority {
        if let Ok(Some(r)) = PriorityRepository::new(pool.clone()).find_by_id(id).await {
            names.priority.insert(id, r.name);
        }
    }
    for id in project {
        if let Ok(Some(r)) = ProjectRepository::new(pool.clone()).find_by_id(id).await {
            names.project.insert(id, r.name);
        }
    }
    for id in users {
        if let Ok(Some(r)) = UserRepository::new(pool.clone()).find_by_id(id).await {
            names.user.insert(id, r.full_name());
        }
    }
    for id in category {
        if let Ok(Some(r)) = CategoryRepository::new(pool.clone()).find_by_id(id).await {
            names.category.insert(id, r.name);
        }
    }
    for id in version {
        if let Ok(Some(r)) = VersionRepository::new(pool.clone()).find_by_id(id).await {
            names.version.insert(id, r.name);
        }
    }
    let parents: Vec<i64> = parents.into_iter().collect();
    if let Ok(rows) = op_db::WorkPackageRepository::new(pool.clone())
        .find_subjects(&parents)
        .await
    {
        names.parent.extend(rows);
    }
    names
}

/// Shared page for the non-overview tabs: the same existence check (404 for an
/// unknown id) and the same toolbar as the detail page, so the view permission
/// is the detail page's.
async fn tab_page(
    id: i64,
    tab: Tab,
    state: Arc<AppState>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
) -> Response {
    let Some(pool) = state.db.clone() else {
        return not_connected_page(crate::i18n::t("label_work_package"), "this page")
            .into_response();
    };
    let wp_repo = op_db::WorkPackageRepository::new(pool.clone());
    let wp = match lookup_wp(wp_repo.find_by_id(id).await) {
        Ok(wp) => wp,
        Err(resp) => return resp,
    };

    let body = match tab {
        Tab::Activity => {
            // The newest journals; when cut, the first row is the diff base of
            // the oldest one shown and is not displayed itself.
            let (journals, total) = match JournalRepository::new(pool.clone())
                .find_newest_work_package_journals_with_data(id, PAGE_LIMIT)
                .await
            {
                Ok(r) => r,
                Err(e) => return internal_error(e),
            };
            let cut = total > PAGE_LIMIT;
            let (base, shown) = match journals.split_first() {
                Some((first, rest)) if cut => (first.data.as_ref(), rest),
                _ => (None, journals.as_slice()),
            };
            let names = resolve_names(&pool, &journals).await;
            render_activity(
                &build_entries(base, shown, &names),
                cut.then_some((PAGE_LIMIT, total)),
            )
        }
        Tab::Relations => {
            let rels = match RelationRepository::new(pool.clone())
                .find_by_work_package(
                    id,
                    Pagination {
                        limit: PAGE_LIMIT,
                        offset: 0,
                    },
                )
                .await
            {
                Ok(r) => r.items,
                Err(e) => return internal_error(e),
            };
            let mut ids: HashSet<i64> = rels
                .iter()
                .map(|r| if r.from_id == id { r.to_id } else { r.from_id })
                .collect();
            ids.extend(wp.parent_id);
            let ids: Vec<i64> = ids.into_iter().collect();
            let subjects: HashMap<i64, String> = match wp_repo.find_subjects(&ids).await {
                Ok(rows) => rows.into_iter().collect(),
                Err(e) => return internal_error(e),
            };
            let children = match wp_repo.find_child_subjects(id).await {
                Ok(c) => c,
                Err(e) => return internal_error(e),
            };
            let parent = wp
                .parent_id
                .and_then(|p| subjects.get(&p).map(|s| (p, s.clone())));
            render_relations(&group_relations(id, &rels, &subjects, parent, &children))
        }
        Tab::Overview => String::new(),
    };

    let who = who.map(|Extension(w)| w);
    let ctx = WriteCtx::from_request(who.as_ref(), &headers);
    let toolbar = wp_detail_toolbar(&PgWpStore { pool: pool.clone() }, &ctx, id).await;
    let resp = private_no_store(
        Html(page_shell_at(
            "/",
            &format!(
                "{} #{id} — {} — {}",
                crate::i18n::t("label_work_package"),
                esc(&wp.subject),
                tab.label()
            ),
            &format!(
                "{}<main><h2>#{id} {}</h2>{}{body}</main>",
                toolbar.html,
                esc(&wp.subject),
                tab_bar(id, tab)
            ),
        ))
        .into_response(),
    );
    // The toolbar carries the watch form: set the cookie its token is bound to.
    super::with_form_cookie(resp, toolbar.fresh_cookie.as_deref(), ctx.secure_cookie)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{NaiveDate, TimeZone};
    use op_db::JournalRow;

    fn data(subject: &str) -> WorkPackageJournalRow {
        WorkPackageJournalRow {
            id: 1,
            type_id: 1,
            project_id: 1,
            subject: subject.to_string(),
            description: None,
            due_date: None,
            category_id: None,
            status_id: 1,
            assigned_to_id: None,
            priority_id: 1,
            version_id: None,
            author_id: 1,
            done_ratio: Some(0),
            estimated_hours: None,
            start_date: None,
            parent_id: None,
            responsible_id: None,
            derived_estimated_hours: None,
            schedule_manually: None,
            duration: None,
            ignore_non_working_days: false,
            derived_remaining_hours: None,
            derived_done_ratio: None,
            remaining_hours: None,
        }
    }

    fn journal(
        version: i32,
        user: i64,
        notes: Option<&str>,
        d: WorkPackageJournalRow,
    ) -> JournalWithWorkPackageData {
        JournalWithWorkPackageData {
            journal: JournalRow {
                id: i64::from(version),
                journable_type: "WorkPackage".into(),
                journable_id: 1,
                user_id: user,
                notes: notes.map(str::to_string),
                version,
                data_type: "Journal::WorkPackageJournal".into(),
                data_id: 1,
                cause: serde_json::json!({}),
                restricted: false,
                created_at: Utc
                    .with_ymd_and_hms(2026, 11, version as u32, 9, 30, 0)
                    .unwrap(),
                updated_at: Utc::now(),
            },
            data: Some(d),
        }
    }

    fn names() -> Names {
        let mut n = Names::default();
        n.status.insert(1, "New".into());
        n.status.insert(2, "In progress".into());
        n.user.insert(7, "Ada Lovelace".into());
        n.user.insert(8, "Grace Hopper".into());
        n.parent.insert(40, "Epic <one>".into());
        n
    }

    #[test]
    fn the_tab_bar_marks_the_current_tab_and_links_plain_urls() {
        for (tab, current) in [
            (Tab::Overview, "/work_packages/5"),
            (Tab::Activity, "/work_packages/5/activity"),
            (Tab::Relations, "/work_packages/5/relations"),
        ] {
            let html = tab_bar(5, tab);
            assert_eq!(html.matches("aria-current=\"page\"").count(), 1, "{html}");
            assert!(
                html.contains(&format!("<a href=\"{current}\" aria-current=\"page\">")),
                "{html}"
            );
        }
        let html = tab_bar(5, Tab::Overview);
        let (o, a, r) = (
            html.find(">Overview<").unwrap(),
            html.find(">Activity<").unwrap(),
            html.find(">Relations<").unwrap(),
        );
        assert!(o < a && a < r, "{html}");
    }

    #[test]
    fn activity_renders_change_sentences_notes_and_oldest_first() {
        let v1 = data("Login bug");
        let mut v2 = data("Login bug");
        v2.status_id = 2;
        v2.assigned_to_id = Some(7);
        let mut v3 = v2.clone();
        v3.subject = "Login <bug>".into();
        v3.done_ratio = Some(40);
        v3.description = Some("text".into());
        // Out of order on purpose: the page sorts oldest first.
        let journals = vec![
            journal(3, 8, Some("Looks <b>good</b>"), v3),
            journal(1, 7, None, v1),
            journal(2, 7, None, v2),
        ];
        let entries = build_entries(None, &journals, &names());
        assert_eq!(
            entries.iter().map(|e| e.version).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert!(entries[0].created && entries[0].changes.is_empty());
        let html = render_activity(&entries, None);
        assert!(
            html.contains("<strong>Status</strong> changed from <i>New</i> to <i>In progress</i>"),
            "{html}"
        );
        assert!(
            html.contains("<strong>Assignee</strong> set to <i>Ada Lovelace</i>"),
            "{html}"
        );
        assert!(
            html.contains(
                "<strong>Subject</strong> changed from <i>Login bug</i> to <i>Login &lt;bug&gt;</i>"
            ),
            "{html}"
        );
        assert!(
            html.contains("<strong>% Complete</strong> changed from <i>0%</i> to <i>40%</i>"),
            "{html}"
        );
        assert!(html.contains("<strong>Description</strong> set"), "{html}");
        let v2_at = html.find("data-version=\"2\"").unwrap();
        let v3_at = html.find("data-version=\"3\"").unwrap();
        assert!(html.find("In progress").unwrap() > v2_at, "{html}");
        assert!(html.find("% Complete").unwrap() > v3_at, "{html}");
        assert!(v2_at < v3_at);
        assert!(
            html.contains("Version 3 · Grace Hopper · 2026-11-03 09:30 UTC"),
            "{html}"
        );
        assert!(html.contains("id=\"activity-2\""), "{html}");
        assert!(html.contains("Looks &lt;b&gt;good&lt;/b&gt;"), "{html}");
        assert!(!html.contains("<b>good"), "{html}");
        assert!(html.contains("created this work package"), "{html}");
        assert!(!html.contains("class=\"cut\""), "{html}");
    }

    #[test]
    fn activity_formats_hours_dates_scheduling_and_working_days() {
        let mut a = data("S");
        a.start_date = NaiveDate::from_ymd_opt(2026, 11, 1);
        a.estimated_hours = Some(3.5);
        a.derived_estimated_hours = Some(1.0);
        a.derived_remaining_hours = Some(2.0);
        a.remaining_hours = Some(1.5);
        a.derived_done_ratio = Some(10);
        let mut b = data("S");
        b.start_date = None;
        b.estimated_hours = Some(4.0);
        b.derived_estimated_hours = Some(2.5);
        b.derived_remaining_hours = Some(0.5);
        b.remaining_hours = Some(1.0);
        b.derived_done_ratio = Some(20);
        b.ignore_non_working_days = true;
        b.schedule_manually = Some(true);
        let s = change_sentences(&a, &b, &names()).join("|");
        assert!(
            s.contains("<strong>Start date</strong> deleted (<strike><i>2026-11-01</i></strike>)"),
            "{s}"
        );
        assert!(
            s.contains("<strong>Work</strong> changed from <i>3.5h</i> to <i>4h</i>"),
            "{s}"
        );
        assert!(
            s.contains("<strong>Total work</strong> changed from <i>1h</i> to <i>2.5h</i>"),
            "{s}"
        );
        assert!(
            s.contains("<strong>Remaining work</strong> changed from <i>1.5h</i> to <i>1h</i>"),
            "{s}"
        );
        assert!(
            s.contains(
                "<strong>Total remaining work</strong> changed from <i>2h</i> to <i>0.5h</i>"
            ),
            "{s}"
        );
        assert!(
            s.contains("<strong>Total % complete</strong> changed from <i>10%</i> to <i>20%</i>"),
            "{s}"
        );
        assert!(
            s.contains("<strong>Scheduling mode</strong> set to Manual"),
            "{s}"
        );
        assert!(
            s.contains("<strong>Working days</strong> set to <i>include non-working days</i>"),
            "{s}"
        );
        assert!(change_sentences(&a, &a, &names()).is_empty());
        // And back: automatic, working days only.
        let back = change_sentences(&b, &a, &names()).join("|");
        assert!(
            back.contains("<strong>Scheduling mode</strong> set to Automatic"),
            "{back}"
        );
        assert!(
            back.contains("<strong>Working days</strong> set to <i>working days only</i>"),
            "{back}"
        );
    }

    #[test]
    fn a_missing_record_reads_as_blank_not_as_its_id() {
        // Known -> unknown: "deleted (old)". Unknown -> known: "set to".
        // Unknown -> unknown: "deleted" with no detail.
        let mut a = data("S");
        a.assigned_to_id = Some(7);
        a.responsible_id = Some(98);
        a.category_id = Some(55);
        let mut b = data("S");
        b.assigned_to_id = Some(99);
        b.responsible_id = Some(8);
        b.category_id = Some(56);
        let s = change_sentences(&a, &b, &names()).join("|");
        assert!(
            s.contains("<strong>Assignee</strong> deleted (<strike><i>Ada Lovelace</i></strike>)"),
            "{s}"
        );
        assert!(
            s.contains("<strong>Accountable</strong> set to <i>Grace Hopper</i>"),
            "{s}"
        );
        assert!(
            s.contains("<strong>Category</strong> deleted|")
                || s.ends_with("<strong>Category</strong> deleted"),
            "{s}"
        );
        assert!(!s.contains('#'), "no raw ids: {s}");
        assert!(!s.contains("99") && !s.contains("98"), "{s}");
    }

    #[test]
    fn a_parent_change_prints_the_parent_subject() {
        let a = data("S");
        let mut b = data("S");
        b.parent_id = Some(40);
        let s = change_sentences(&a, &b, &names()).join("|");
        assert!(
            s.contains("<strong>Parent</strong> set to <i>Epic &lt;one&gt;</i>"),
            "{s}"
        );
    }

    #[test]
    fn an_internal_journal_is_left_out_but_still_the_diff_base() {
        let v1 = data("S");
        let mut v2 = data("S");
        v2.status_id = 2;
        let mut internal = journal(2, 7, Some("secret"), v2.clone());
        internal.journal.restricted = true;
        let mut v3 = v2;
        v3.assigned_to_id = Some(8);
        let entries = build_entries(
            None,
            &[journal(1, 7, None, v1), internal, journal(3, 7, None, v3)],
            &names(),
        );
        assert_eq!(
            entries.iter().map(|e| e.version).collect::<Vec<_>>(),
            [1, 3]
        );
        let html = render_activity(&entries, None);
        assert!(!html.contains("secret"), "{html}");
        assert!(!html.contains("Status"), "{html}");
        assert!(
            html.contains("Assignee</strong> set to <i>Grace Hopper</i>"),
            "{html}"
        );
    }

    #[test]
    fn a_journal_with_only_untracked_changes_and_no_notes_is_skipped() {
        let v1 = data("S");
        let mut v2 = v1.clone();
        v2.id = 2; // a new data row, no tracked field changed
        let mut v3 = v2.clone();
        v3.status_id = 2;
        let entries = build_entries(
            None,
            &[
                journal(1, 7, None, v1),
                journal(2, 7, None, v2),
                journal(3, 7, Some("note only"), v3.clone()),
                journal(4, 7, None, v3),
            ],
            &names(),
        );
        // v2 and v4 changed nothing tracked and have no notes: left out.
        assert_eq!(
            entries.iter().map(|e| e.version).collect::<Vec<_>>(),
            [1, 3]
        );
    }

    #[test]
    fn the_oldest_shown_entry_diffs_against_its_base_or_shows_no_details() {
        let mut base = data("S");
        base.status_id = 1;
        let mut v5 = base.clone();
        v5.status_id = 2;
        let with_base = build_entries(Some(&base), &[journal(5, 7, None, v5.clone())], &names());
        assert_eq!(with_base.len(), 1);
        assert_eq!(with_base[0].changes.len(), 1, "{with_base:?}");
        // Without a base there is no honest diff: no details, and (no notes) no entry.
        assert!(build_entries(None, &[journal(5, 7, None, v5.clone())], &names()).is_empty());
        // With a note the entry stays but carries no invented details.
        let noted = build_entries(None, &[journal(5, 7, Some("hi"), v5)], &names());
        assert_eq!(noted.len(), 1);
        assert!(noted[0].changes.is_empty());
    }

    #[test]
    fn a_cut_list_says_how_many_of_how_many() {
        let html = render_activity(&[], Some((1000, 1500)));
        assert!(
            html.contains("Showing the newest 1000 of 1500 changes"),
            "{html}"
        );
        assert!(!render_activity(&[], None).contains("Showing the newest"));
    }

    #[test]
    fn activity_escapes_author_and_empty_state() {
        let mut n = names();
        n.user.insert(5, "<script>x</script>".to_string());
        let entries = build_entries(None, &[journal(1, 5, None, data("S"))], &n);
        let html = render_activity(&entries, None);
        assert!(!html.contains("<script>"), "{html}");
        assert!(html.contains("&lt;script&gt;"), "{html}");
        assert!(render_activity(&[], None).contains("No activity to display"));
    }

    fn rel(id: i64, from: i64, to: i64, t: &str) -> RelationRow {
        RelationRow {
            id,
            from_id: from,
            to_id: to,
            relation_type: t.to_string(),
            lag: None,
            description: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn subjects() -> HashMap<i64, String> {
        HashMap::from([
            (2, "Two".to_string()),
            (3, "Three <i>".to_string()),
            (4, "Four".to_string()),
            (5, "Five".to_string()),
            (6, "Six".to_string()),
        ])
    }

    /// Every German word was checked against `config/locales/crowdin/de.yml`.
    #[test]
    fn the_tabs_and_relation_groups_are_german_by_default() {
        let _g = i18n::use_locale(i18n::Locale::from_env_value(None));
        let html = tab_bar(5, Tab::Overview);
        let (o, a, r) = (
            html.find(">Übersicht<").unwrap(),
            html.find(">Aktivität<").unwrap(),
            html.find(">Beziehungen<").unwrap(),
        );
        assert!(o < a && a < r, "{html}");
        let groups = group_relations(
            1,
            &[
                rel(1, 1, 2, "blocks"),
                rel(2, 3, 1, "blocks"),
                rel(3, 1, 4, "relates"),
            ],
            &subjects(),
            Some((40, "Epic".into())),
            &[(60, "Kid".into())],
        );
        assert_eq!(
            labels(&groups),
            [
                "Verwandt mit",
                "Blockiert",
                "Blockiert durch",
                "Übergeordnetes Arbeitspaket",
                "Unteraufgaben"
            ]
        );
        assert!(render_relations(&[]).contains("Keine Beziehungen"));
        assert!(render_activity(&[], None).contains("Keine Aktivität anzuzeigen"));
        assert_eq!(lag_text(1), "Verzögerung: 1 Tag");
        assert_eq!(lag_text(3), "Verzögerung: 3 Tage");
    }

    #[test]
    fn journal_sentences_are_openproject_german_by_default() {
        let _g = i18n::use_locale(i18n::Locale::from_env_value(None));
        let v1 = data("Alt");
        let mut v2 = data("Neu");
        v2.status_id = 2;
        v2.assigned_to_id = Some(7);
        let entries = build_entries(
            None,
            &[journal(1, 7, None, v1), journal(2, 7, None, v2)],
            &names(),
        );
        let changes = &entries[1].changes;
        assert!(
            changes.contains(
                &"<strong>Thema</strong> geändert von <i>Alt</i> zu <i>Neu</i>".to_string()
            ),
            "{changes:?}"
        );
        assert!(
            changes.contains(
                &"<strong>Status</strong> geändert von <i>New</i> zu <i>In progress</i>"
                    .to_string()
            ),
            "{changes:?}"
        );
        assert!(
            changes.contains(
                &"<strong>Zugewiesen an</strong> wurde auf <i>Ada Lovelace</i> gesetzt".to_string()
            ),
            "{changes:?}"
        );
        assert!(
            render_activity(&entries, None).contains("<h3>Version 2 · Ada Lovelace"),
            "version has the same word in German"
        );
        // A removed value and a cleared field, as `text_journal_deleted*` words them.
        assert_eq!(
            sentence("Thema", Some("x".into()), None),
            "<strong>Thema</strong> <strike><i>x</i></strike> wurde gelöscht"
        );
        assert_eq!(
            sentence("Thema", None, None),
            "<strong>Thema</strong> aktualisiert"
        );
    }

    /// With `en` the sentences are the old English ones, built from `en.yml`.
    #[test]
    fn english_journal_sentences_keep_their_old_words() {
        let _g = i18n::use_locale(i18n::Locale::En);
        assert_eq!(sentence("L", None, None), "<strong>L</strong> deleted");
        assert_eq!(
            sentence("L", Some("a".into()), None),
            "<strong>L</strong> deleted (<strike><i>a</i></strike>)"
        );
        assert_eq!(
            sentence("L", None, Some("b".into())),
            "<strong>L</strong> set to <i>b</i>"
        );
        assert_eq!(
            sentence("L", Some("a".into()), Some("b".into())),
            "<strong>L</strong> changed from <i>a</i> to <i>b</i>"
        );
        assert_eq!(text_sentence("D", false, true), "<strong>D</strong> set");
        assert_eq!(text_sentence("D", true, true), "<strong>D</strong> changed");
        assert_eq!(
            text_sentence("D", true, false),
            "<strong>D</strong> deleted"
        );
        assert_eq!(lag_text(1), "Lag: 1 day");
        assert_eq!(lag_text(2), "Lag: 2 days");
    }

    fn labels(groups: &[RelationGroup]) -> Vec<&str> {
        groups.iter().map(|g| g.label.as_str()).collect()
    }

    #[test]
    fn relations_are_labelled_from_both_directions() {
        // Viewed WP is 1. 1 blocks 2 (from side), 3 blocks 1 (to side).
        let groups = group_relations(
            1,
            &[rel(1, 1, 2, "blocks"), rel(2, 3, 1, "blocks")],
            &subjects(),
            None,
            &[],
        );
        assert_eq!(labels(&groups), ["Blocks", "Blocked by"]);
        let html = render_relations(&groups);
        assert!(html.contains("<h3 class=\"relation-type\">Blocked by</h3><ul><li><a href=\"/work_packages/3\">#3 Three &lt;i&gt;</a>"), "{html}");
        assert!(
            html.contains("<a href=\"/work_packages/2\">#2 Two</a>"),
            "{html}"
        );
        assert!(!html.contains("Three <i>"), "{html}");
        assert!(render_relations(&[]).contains("No relations"));
    }

    #[test]
    fn groups_follow_ordered_types_with_follows_before_precedes() {
        // ORDERED_TYPES: relates, follows, precedes, duplicates, duplicated,
        // blocks, blocked, includes, partof, requires, required, parent, child.
        // 1 precedes 4 (precedes), 5 precedes 1 (reads "follows"), 1 relates 2,
        // 1 blocks 3, 6 requires 1 (reads "required").
        let groups = group_relations(
            1,
            &[
                rel(1, 1, 4, "precedes"),
                rel(2, 5, 1, "precedes"),
                rel(3, 1, 3, "blocks"),
                rel(4, 1, 2, "relates"),
                rel(5, 6, 1, "requires"),
            ],
            &subjects(),
            Some((40, "Epic".into())),
            &[(60, "Kid".into())],
        );
        assert_eq!(
            labels(&groups),
            [
                "Related to",
                "Predecessors (before)",
                "Successors (after)",
                "Blocks",
                "Required by",
                "Parent",
                "Children"
            ]
        );
    }

    #[test]
    fn group_titles_are_the_plural_labels_upcased() {
        let titles: Vec<String> = RELATION_TYPES.iter().map(|(_, k)| i18n::tu(k)).collect();
        assert_eq!(
            titles,
            [
                "Related to",
                "Predecessors (before)",
                "Successors (after)",
                "Duplicates",
                "Duplicated by",
                "Blocks",
                "Blocked by",
                "Includes",
                "Part of",
                "Requires",
                "Required by"
            ]
        );
        let types: Vec<&str> = RELATION_TYPES.iter().map(|(t, _)| *t).collect();
        assert_eq!(
            types,
            [
                "relates",
                "follows",
                "precedes",
                "duplicates",
                "duplicated",
                "blocks",
                "blocked",
                "includes",
                "partof",
                "requires",
                "required"
            ]
        );
    }

    #[test]
    fn items_inside_a_group_are_ordered_by_relation_id() {
        let groups = group_relations(
            1,
            &[
                rel(9, 1, 2, "relates"),
                rel(2, 1, 4, "relates"),
                rel(5, 3, 1, "relates"),
            ],
            &subjects(),
            None,
            &[],
        );
        let ids: Vec<i64> = groups[0].items.iter().map(|i| i.other_id).collect();
        assert_eq!(ids, [4, 3, 2], "relation ids 2, 5, 9");
    }

    #[test]
    fn lag_shows_for_follows_and_precedes_only() {
        let mut follows = rel(1, 1, 2, "follows");
        follows.lag = Some(3);
        let mut precedes = rel(2, 1, 3, "precedes");
        precedes.lag = Some(1);
        let mut relates = rel(3, 1, 4, "relates");
        relates.lag = Some(5);
        let mut zero = rel(4, 5, 1, "follows");
        zero.lag = Some(0);
        let html = render_relations(&group_relations(
            1,
            &[follows, precedes, relates, zero],
            &subjects(),
            None,
            &[],
        ));
        assert!(html.contains("Lag: 3 days"), "{html}");
        assert!(html.contains("Lag: 1 day<"), "{html}");
        assert_eq!(html.matches("Lag:").count(), 2, "{html}");
        assert!(!html.contains("Lag: 5"), "{html}");
        assert!(!html.contains("Lag: 0"), "{html}");
    }

    #[test]
    fn hierarchy_groups_list_parent_and_sorted_children() {
        let html = render_relations(&group_relations(
            1,
            &[],
            &subjects(),
            Some((40, "Epic <x>".into())),
            &[(62, "B".into()), (61, "A".into())],
        ));
        assert!(html.contains("<h3 class=\"relation-type\">Parent</h3><ul><li><a href=\"/work_packages/40\">#40 Epic &lt;x&gt;</a>"), "{html}");
        assert!(
            html.find("#61 A").unwrap() < html.find("#62 B").unwrap(),
            "{html}"
        );
        assert!(html.contains(">Children<"), "{html}");
    }

    #[test]
    fn relations_skip_unknown_targets_and_unrelated_rows() {
        let groups = group_relations(
            1,
            &[
                rel(1, 1, 99, "relates"),
                rel(2, 7, 8, "relates"),
                rel(3, 1, 1, "relates"),
            ],
            &subjects(),
            None,
            &[],
        );
        assert!(groups.is_empty(), "{groups:?}");
    }

    #[tokio::test]
    async fn the_tab_routes_exist_and_answer_without_a_database() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;
        for uri in ["/work_packages/1/activity", "/work_packages/1/relations"] {
            let state = Arc::new(AppState {
                health: Arc::new(crate::health::HealthChecker::new(
                    crate::health::HealthConfig::default(),
                )),
                config: op_core::config::AppConfig::default(),
                db: None,
                desk: crate::desk_pages::shared(
                    crate::desk_pages::load_desk(|_| None).expect("demo desk"),
                ),
            });
            let app = crate::build_router(state, Arc::new(crate::metrics::Metrics::new()));
            let resp = app
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(
                String::from_utf8_lossy(&body).contains("Database not connected"),
                "{uri}"
            );
        }
    }
}
