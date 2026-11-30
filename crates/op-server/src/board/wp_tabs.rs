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

use std::collections::{HashMap, HashSet};

use axum::extract::{Extension, Path, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Response};
use chrono::{DateTime, Utc};
use std::sync::Arc;

use op_db::journals::{JournalWithWorkPackageData, WorkPackageJournalRow};
use op_db::repository::Repository;
use op_db::{
    CategoryRepository, JournalRepository, Pagination, PriorityRepository, ProjectRepository,
    RelationRepository, RelationRow, StatusRepository, TypeRepository, UserRepository,
    VersionRepository,
};

use super::{
    esc, internal_error, lookup, not_connected_page, page_shell_at, private_no_store,
    wp_detail_toolbar, WriteCtx,
};
use crate::health::AppState;
use crate::signin::Who;
use crate::write_guard::PgWpStore;

/// Upper bound on journals / relations read for one page (no paging UI yet).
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
            Tab::Overview => "Overview",
            Tab::Activity => "Activity",
            Tab::Relations => "Relations",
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

/// Display names for the ids a journal diff mentions.
#[derive(Debug, Default)]
pub struct Names {
    pub status: HashMap<i64, String>,
    pub types: HashMap<i64, String>,
    pub priority: HashMap<i64, String>,
    pub project: HashMap<i64, String>,
    pub user: HashMap<i64, String>,
    pub category: HashMap<i64, String>,
    pub version: HashMap<i64, String>,
}

fn named(map: &HashMap<i64, String>, id: i64) -> String {
    map.get(&id).cloned().unwrap_or_else(|| format!("#{id}"))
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
        (None, None) => format!("{label} deleted"),
        (Some(old), None) => format!("{label} deleted (<strike><i>{}</i></strike>)", esc(&old)),
        (None, Some(new)) => format!("{label} set to <i>{}</i>", esc(&new)),
        (Some(old), Some(new)) => format!(
            "{label} changed from <i>{}</i> to <i>{}</i>",
            esc(&old),
            esc(&new)
        ),
    }
}

/// `Diff` formatter (description): the label with a changed/set/deleted verb;
/// OpenProject appends a "Details" link to a diff view this port has no page for.
fn text_sentence(label: &str, old: bool, new: bool) -> String {
    let label = format!("<strong>{}</strong>", esc(label));
    match (old, new) {
        (_, false) => format!("{label} deleted"),
        (false, true) => format!("{label} set"),
        (true, true) => format!("{label} changed"),
    }
}

fn diff<T: PartialEq>(
    out: &mut Vec<String>,
    label: &str,
    old: Option<T>,
    new: Option<T>,
    show: impl Fn(T) -> String,
) {
    if old != new {
        out.push(sentence(label, old.map(&show), new.map(show)));
    }
}

fn hours(h: f64) -> String {
    let s = format!("{h:.2}");
    format!("{}h", s.trim_end_matches('0').trim_end_matches('.'))
}

/// The detail sentences of journal `cur` against its predecessor `prev`
/// (`Journal#details` is the data diff of consecutive versions). Labels are
/// OpenProject's `human_attribute_name`s (`config/locales/en.yml:551-640`,
/// `Status`, `Assignee`, `Start date`, `Finish date`, `% Complete`, ...); the
/// value shapes follow the formatters registered in
/// `app/models/work_package/journalized.rb:108-143` (named association, public
/// named association, datetime, plaintext, percentage, duration, diff).
/// Columns this port does not model get `<label> changed`, never invented text.
pub fn change_sentences(
    prev: &WorkPackageJournalRow,
    cur: &WorkPackageJournalRow,
    n: &Names,
) -> Vec<String> {
    let mut out = Vec::new();
    diff(
        &mut out,
        "Subject",
        Some(prev.subject.clone()),
        Some(cur.subject.clone()),
        |s| s,
    );
    diff(
        &mut out,
        "Type",
        Some(prev.type_id),
        Some(cur.type_id),
        |i| named(&n.types, i),
    );
    diff(
        &mut out,
        "Status",
        Some(prev.status_id),
        Some(cur.status_id),
        |i| named(&n.status, i),
    );
    diff(
        &mut out,
        "Priority",
        Some(prev.priority_id),
        Some(cur.priority_id),
        |i| named(&n.priority, i),
    );
    diff(
        &mut out,
        "Assignee",
        prev.assigned_to_id,
        cur.assigned_to_id,
        |i| named(&n.user, i),
    );
    diff(
        &mut out,
        "Accountable",
        prev.responsible_id,
        cur.responsible_id,
        |i| named(&n.user, i),
    );
    diff(
        &mut out,
        "Project",
        Some(prev.project_id),
        Some(cur.project_id),
        |i| named(&n.project, i),
    );
    diff(&mut out, "Parent", prev.parent_id, cur.parent_id, |i| {
        format!("#{i}")
    });
    diff(
        &mut out,
        "Category",
        prev.category_id,
        cur.category_id,
        |i| named(&n.category, i),
    );
    diff(&mut out, "Version", prev.version_id, cur.version_id, |i| {
        named(&n.version, i)
    });
    diff(
        &mut out,
        "Start date",
        prev.start_date,
        cur.start_date,
        |d| d.to_string(),
    );
    diff(&mut out, "Finish date", prev.due_date, cur.due_date, |d| {
        d.to_string()
    });
    diff(&mut out, "Duration", prev.duration, cur.duration, |d| {
        format!("{d} day{}", if d == 1 { "" } else { "s" })
    });
    diff(
        &mut out,
        "Work",
        prev.estimated_hours.map(f64::to_bits),
        cur.estimated_hours.map(f64::to_bits),
        |b| hours(f64::from_bits(b)),
    );
    diff(
        &mut out,
        "% Complete",
        prev.done_ratio,
        cur.done_ratio,
        |p| format!("{p}%"),
    );
    // Blank and absent are the same fact (OpenProject's `value.blank?`).
    let text = |d: &Option<String>| d.clone().filter(|s| !s.trim().is_empty());
    let (old_d, new_d) = (text(&prev.description), text(&cur.description));
    if old_d != new_d {
        out.push(text_sentence(
            "Description",
            old_d.is_some(),
            new_d.is_some(),
        ));
    }
    // Not modelled by this port: named, not described.
    let generic = |out: &mut Vec<String>, label: &str, changed: bool| {
        if changed {
            out.push(format!("<strong>{}</strong> changed", esc(label)));
        }
    };
    generic(
        &mut out,
        "Manual scheduling",
        prev.schedule_manually != cur.schedule_manually,
    );
    generic(
        &mut out,
        "Ignore non working days",
        prev.ignore_non_working_days != cur.ignore_non_working_days,
    );
    generic(
        &mut out,
        "Total work",
        prev.derived_estimated_hours.map(f64::to_bits)
            != cur.derived_estimated_hours.map(f64::to_bits),
    );
    generic(
        &mut out,
        "Total remaining work",
        prev.derived_remaining_hours.map(f64::to_bits)
            != cur.derived_remaining_hours.map(f64::to_bits),
    );
    generic(
        &mut out,
        "Total % complete",
        prev.derived_done_ratio != cur.derived_done_ratio,
    );
    if prev.author_id != cur.author_id {
        out.push(sentence(
            "Author",
            Some(named(&n.user, prev.author_id)),
            Some(named(&n.user, cur.author_id)),
        ));
    }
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
/// "Newest at the bottom", `config/locales/en.yml` `label_sort_asc`). Each
/// journal diffs against the previous version in the full list, including an
/// internal (`restricted`) journal, which is itself left out of the page: this
/// port has no `view_internal_comments` permission to show it under.
pub fn build_entries(
    journals: &[JournalWithWorkPackageData],
    authors: &HashMap<i64, String>,
    names: &Names,
) -> Vec<ActivityEntry> {
    let mut sorted: Vec<&JournalWithWorkPackageData> = journals.iter().collect();
    sorted.sort_by_key(|j| j.journal.version);
    let mut prev: Option<&WorkPackageJournalRow> = None;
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
        let at: DateTime<Utc> = j.journal.created_at;
        out.push(ActivityEntry {
            version: j.journal.version,
            author: named(authors, j.journal.user_id),
            when: at.format("%Y-%m-%d %H:%M UTC").to_string(),
            notes: j.journal.notes.clone().filter(|s| !s.trim().is_empty()),
            created,
            changes,
        });
    }
    out
}

/// The activity tab body: version, author, date, change sentences, notes.
pub fn render_activity(entries: &[ActivityEntry]) -> String {
    if entries.is_empty() {
        return "<section class=\"wp-activity\"><p class=\"empty\">No activity to display</p></section>"
            .to_string();
    }
    let mut out = String::from("<section class=\"wp-activity\"><ol class=\"journals\">");
    for e in entries {
        // OpenProject's anchor is `activity-{version - 1}` (`JournalRow::anchor`).
        out.push_str(&format!(
            "<li class=\"journal\" id=\"activity-{}\" data-version=\"{}\"><h3>Version {} · {} · {}</h3>",
            e.version - 1,
            e.version,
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

/// `(type, label, order)` in `Relation::TYPES` order (`app/models/relation.rb:54-99`);
/// the label is the `name` (`label_*`, `config/locales/en.yml`) of the type read
/// from the work package that is the `from` side. `order` is OpenProject's
/// `order`, which sorts the relations tab.
const RELATION_TYPES: [(&str, &str, u8); 11] = [
    ("relates", "related to", 1),
    ("follows", "follows", 7),
    ("precedes", "precedes", 6),
    ("duplicates", "duplicates", 6),
    ("duplicated", "duplicated by", 7),
    ("blocks", "blocks", 4),
    ("blocked", "blocked by", 5),
    ("includes", "includes", 8),
    ("partof", "part of", 9),
    ("requires", "requires", 10),
    ("required", "required", 11),
];

/// One related work package.
#[derive(Debug, Clone, PartialEq)]
pub struct RelatedItem {
    pub other_id: i64,
    pub subject: String,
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
/// reads as the symmetric type (`Relation::TYPES[..][:sym]`, mirrored by
/// `relation_type::symmetric_type`), so `A blocks B` shows as "blocks" on A and
/// "blocked by" on B. Groups follow OpenProject's `order`. A related work
/// package missing from `subjects` is left out (it cannot be linked or named).
pub fn group_relations(
    wp_id: i64,
    rels: &[RelationRow],
    subjects: &HashMap<i64, String>,
) -> Vec<RelationGroup> {
    let mut groups: Vec<(usize, String, Vec<RelatedItem>)> = Vec::new();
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
        let (rank, label) = match RELATION_TYPES.iter().position(|(t, _, _)| *t == kind) {
            Some(i) => (i, RELATION_TYPES[i].1.to_string()),
            None => (RELATION_TYPES.len(), kind.to_string()),
        };
        let item = RelatedItem {
            other_id,
            subject: subject.clone(),
            lag: r.lag,
            description: r.description.clone().filter(|d| !d.trim().is_empty()),
        };
        match groups
            .iter_mut()
            .find(|(rk, l, _)| *rk == rank && *l == label)
        {
            Some((_, _, items)) => items.push(item),
            None => groups.push((rank, label, vec![item])),
        }
    }
    groups.sort_by_key(|(rank, _, _)| {
        let order = RELATION_TYPES.get(*rank).map_or(u8::MAX, |t| t.2);
        (order, *rank)
    });
    groups
        .into_iter()
        .map(|(_, label, items)| RelationGroup { label, items })
        .collect()
}

/// The relations tab body: one heading per group, each related work package a
/// link `#id subject` to its page.
pub fn render_relations(groups: &[RelationGroup]) -> String {
    if groups.is_empty() {
        return "<section class=\"wp-relations\"><p class=\"empty\">No relations</p></section>"
            .to_string();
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
            if let Some(lag) = i.lag.filter(|l| *l != 0) {
                out.push_str(&format!(
                    " <span class=\"lag\">(lag {lag} day{})</span>",
                    if lag.abs() == 1 { "" } else { "s" }
                ));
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

/// Collect the display names a set of journals mentions.
async fn resolve_names(
    pool: &sqlx::PgPool,
    journals: &[JournalWithWorkPackageData],
) -> (Names, HashMap<i64, String>) {
    let mut status = HashSet::new();
    let mut types = HashSet::new();
    let mut priority = HashSet::new();
    let mut project = HashSet::new();
    let mut users = HashSet::new();
    let mut category = HashSet::new();
    let mut version = HashSet::new();
    let mut authors = HashSet::new();
    for j in journals {
        authors.insert(j.journal.user_id);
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
    let mut author_names = HashMap::new();
    for id in authors {
        if let Ok(Some(r)) = UserRepository::new(pool.clone()).find_by_id(id).await {
            author_names.insert(id, r.full_name());
        }
    }
    (names, author_names)
}

/// Shared page for the non-overview tabs: the same existence check (404 for an
/// unknown id) and the same toolbar as the detail page, so the view permission
/// is the detail page's. The detail page carries no per-work-package
/// visibility check, so neither do these tabs.
async fn tab_page(
    id: i64,
    tab: Tab,
    state: Arc<AppState>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
) -> Response {
    let Some(pool) = state.db.clone() else {
        return not_connected_page("Work package", "this page").into_response();
    };
    let wp = match lookup(
        op_db::WorkPackageRepository::new(pool.clone())
            .find_by_id(id)
            .await,
        "Work package",
        id,
    ) {
        Ok(wp) => wp,
        Err(resp) => return resp,
    };

    let body = match tab {
        Tab::Activity => {
            let journals = match JournalRepository::new(pool.clone())
                .find_work_package_journals_with_data(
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
            let (names, authors) = resolve_names(&pool, &journals).await;
            render_activity(&build_entries(&journals, &authors, &names))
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
            let mut subjects = HashMap::new();
            for r in &rels {
                let other = if r.from_id == id { r.to_id } else { r.from_id };
                if subjects.contains_key(&other) {
                    continue;
                }
                if let Ok(Some(w)) = op_db::WorkPackageRepository::new(pool.clone())
                    .find_by_id(other)
                    .await
                {
                    subjects.insert(other, w.subject);
                }
            }
            render_relations(&group_relations(id, &rels, &subjects))
        }
        Tab::Overview => String::new(),
    };

    let who = who.map(|Extension(w)| w);
    let ctx = WriteCtx::from_request(who.as_ref(), &headers);
    let toolbar = wp_detail_toolbar(&PgWpStore { pool: pool.clone() }, &ctx, id).await;
    private_no_store(
        Html(page_shell_at(
            "/",
            &format!(
                "Work package #{id} — {} — {}",
                esc(&wp.subject),
                tab.label()
            ),
            &format!(
                "{toolbar}<main><h2>#{id} {}</h2>{}{body}</main>",
                esc(&wp.subject),
                tab_bar(id, tab)
            ),
        ))
        .into_response(),
    )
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
        n
    }

    fn authors() -> HashMap<i64, String> {
        HashMap::from([
            (7, "Ada Lovelace".to_string()),
            (8, "Grace Hopper".to_string()),
        ])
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
            for href in [
                "/work_packages/5\"",
                "/work_packages/5/activity\"",
                "/work_packages/5/relations\"",
            ] {
                assert!(html.contains(&format!("href=\"{href}")), "{html}");
            }
        }
        // Order: Overview, Activity, Relations.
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
        let entries = build_entries(&journals, &authors(), &names());
        assert_eq!(
            entries.iter().map(|e| e.version).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert!(entries[0].created && entries[0].changes.is_empty());
        let html = render_activity(&entries);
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
        // Each sentence belongs to its own version, not the neighbour's.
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
        // Notes are text, escaped.
        assert!(html.contains("Looks &lt;b&gt;good&lt;/b&gt;"), "{html}");
        assert!(!html.contains("<b>good"), "{html}");
        assert!(html.contains("created this work package"), "{html}");
    }

    #[test]
    fn activity_covers_unset_removed_and_unmodelled_fields() {
        let mut a = data("S");
        a.start_date = NaiveDate::from_ymd_opt(2026, 11, 1);
        a.estimated_hours = Some(3.5);
        a.derived_done_ratio = Some(10);
        let mut b = data("S");
        b.start_date = None;
        b.estimated_hours = Some(4.0);
        b.derived_done_ratio = Some(20);
        b.ignore_non_working_days = true;
        b.priority_id = 9;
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
            s.contains("<strong>Total % complete</strong> changed"),
            "{s}"
        );
        assert!(
            s.contains("<strong>Ignore non working days</strong> changed"),
            "{s}"
        );
        // An id without a name is shown as its number, not invented.
        assert!(s.contains("to <i>#9</i>"), "{s}");
        // Equal data gives no sentence.
        assert!(change_sentences(&a, &a, &names()).is_empty());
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
            &[journal(1, 7, None, v1), internal, journal(3, 7, None, v3)],
            &authors(),
            &names(),
        );
        assert_eq!(
            entries.iter().map(|e| e.version).collect::<Vec<_>>(),
            [1, 3]
        );
        let html = render_activity(&entries);
        assert!(!html.contains("secret"), "{html}");
        // v3 diffs against v2 (status already changed there), so no Status line.
        assert!(!html.contains("Status"), "{html}");
        assert!(
            html.contains("Assignee</strong> set to <i>Grace Hopper</i>"),
            "{html}"
        );
    }

    #[test]
    fn activity_escapes_author_and_empty_state() {
        let entries = build_entries(
            &[journal(1, 5, None, data("S"))],
            &HashMap::from([(5, "<script>x</script>".to_string())]),
            &names(),
        );
        let html = render_activity(&entries);
        assert!(!html.contains("<script>"), "{html}");
        assert!(html.contains("&lt;script&gt;"), "{html}");
        assert!(render_activity(&[]).contains("No activity to display"));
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
        ])
    }

    #[test]
    fn relations_are_labelled_from_both_directions_and_ordered() {
        // Viewed WP is 1. Rows: 1 blocks 2 (from side), 3 blocks 1 (to side),
        // 1 relates 4, 5 follows 1 (to side: 1 precedes 5).
        let mut lagged = rel(4, 5, 1, "follows");
        lagged.lag = Some(3);
        let groups = group_relations(
            1,
            &[
                rel(1, 1, 2, "blocks"),
                rel(2, 3, 1, "blocks"),
                rel(3, 1, 4, "relates"),
                lagged,
            ],
            &subjects(),
        );
        let labels: Vec<_> = groups.iter().map(|g| g.label.as_str()).collect();
        // OpenProject order: relates 1, blocks 4, blocked 5, precedes 6.
        assert_eq!(labels, ["related to", "blocks", "blocked by", "precedes"]);
        let html = render_relations(&groups);
        assert!(html.contains("<h3 class=\"relation-type\">blocked by</h3><ul><li><a href=\"/work_packages/3\">#3 Three &lt;i&gt;</a>"), "{html}");
        assert!(
            html.contains("<a href=\"/work_packages/2\">#2 Two</a>"),
            "{html}"
        );
        assert!(html.contains("(lag 3 days)"), "{html}");
        assert!(!html.contains("Three <i>"), "{html}");
        assert!(render_relations(&[]).contains("No relations"));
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
