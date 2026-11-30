//! Kanban board page — server-rendered HTML at `/`.
//!
//! Renders the OGAR render-bake pipeline (`ClassView` × `FieldMask`
//! projected through `ogar_render_askama::render_list`, using the
//! `ogar_vocab::project_work_item` canonical concept) as a kanban-style
//! board: rows are work packages, grouped under a status header (ordered
//! by `Status::position`) so each status reads as a board "column"
//! within the render-bake list view. Real data comes from op-db via the
//! `Repository` trait against the shared `sqlx::PgPool`.

use std::collections::HashMap;
use std::sync::Arc;

use a2ui_layout::{LayoutMode, Region, RIGHT_SLIM_PX, ZONES_CSS};
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};

use ogar_render_askama::{
    render_detail, render_field_view, render_form, render_list, CellData, CellSource, ColumnKind,
    FieldView, FormFieldSource, FormSource, GroupHeader, InputData, RenderColumn, RowSource,
    SelectOptionOwned,
};
// `project` (the ogar_vocab canonical-class constructor) is aliased to
// `project_class` — the tests module below defines its own `fn project(...)`
// fake-row helper, and a bare `project` import would collide with it (same
// value namespace, same name, `use super::*;` would pull both in).
use ogar_vocab::{canonical_concept_id, project as project_class, project_work_item, Class};

use lance_graph_contract::class_view::WideFieldMask;

use op_db::repository::Repository;
use op_db::{
    relation_type, CategoryRepository, CreateRelationDto, MemberRepository, PriorityRepository,
    PriorityRow, ProjectRepository, ProjectRow, RelationRepository, StatusRepository, StatusRow,
    TypeRepository, TypeRow, UpdateProjectDto, UpdateWorkPackageDto, UserRepository, UserRow,
    VersionRepository,
};

use crate::health::AppState;
use crate::i18n;

pub mod desk_views;
pub mod time_log;
pub mod wp_tabs;
use crate::layout;
use crate::nav;
use crate::signin::Who;
use crate::viewfilter;
use crate::write_guard::{
    self, actor_key, EditOptions, GrantStore, PageStore, ParentStore, PgWpStore, Principal,
    StoreError, WpStore, CSRF_FIELD, EDIT_PROJECT,
};
use op_services::work_packages::mutation::{
    self, CreationStore, DeleteStore, MutationError, PgMutationStore, ADD_WORK_PACKAGES,
};
use op_services::work_packages::WorkPackageParams;

// ── Field basis + FieldMask-driven column projection ─────────────────
//
// A skin's column set is no longer hand-listed: it is a
// `WideFieldMask` over a per-class `basis` (position 0 = the class's
// first attribute, counting up through attributes then associations —
// mirroring `ClassView::fields`'s position convention), plus a small
// pragmatic tail of leaf fields (`subject`, `done_ratio`, the `_id`
// form-select keys, …) that exist on the DB row / form but are not
// (yet) modeled as `ogar_vocab::Attribute`s on the synthetic canonical
// classes (`project_work_item()` carries zero `Attribute`s today — see
// its doc comment; `project()` carries only `name`/`identifier`). The
// tail is appended, never interleaved, so the attributes-then-
// associations prefix stays a faithful `ClassView` mirror and every
// position is still a stable, addressable bit.

/// The field-order source for a class: `attributes[].name` then
/// `associations[].name`, in declaration order, plus `extra` leaf
/// field names appended (skipping any already present). THIS is the
/// position index a `WideFieldMask` bit refers to for this class.
fn basis(class: &Class, extra: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = class.attributes.iter().map(|a| a.name.clone()).collect();
    out.extend(class.associations.iter().map(|a| a.name.clone()));
    for name in extra {
        if !out.iter().any(|b| b == name) {
            out.push((*name).to_string());
        }
    }
    out
}

/// The extra leaf fields `project_work_item()` needs beyond its
/// (currently empty) `attributes` + its 6 direct family edges: the
/// DB-row scalars every skin renders (`subject` .. `description`), and
/// the raw FK-select keys the edit form posts under (`status_id` ..
/// `assigned_to_id`) — distinct positions from the association roles
/// (`status` .. `assignee`) because the form's `name=` attribute must
/// be the literal POST key `parse_wp_update` reads.
const WP_EXTRA_FIELDS: &[&str] = &[
    "subject",
    "start_date",
    "due_date",
    "estimated_hours",
    "done_ratio",
    "description",
    "status_id",
    "type_id",
    "priority_id",
    "assigned_to_id",
    "lock_version",
];

/// The extra leaf fields `project()` needs beyond its `name`/
/// `identifier` attributes: the remaining DB-row scalars.
const PROJECT_EXTRA_FIELDS: &[&str] = &["public", "active", "created_at", "description"];

fn wp_basis() -> Vec<String> {
    basis(&project_work_item(), WP_EXTRA_FIELDS)
}

fn project_basis() -> Vec<String> {
    basis(&project_class(), PROJECT_EXTRA_FIELDS)
}

/// Resolve the up-link href for a `belongs_to`-style association
/// (`role`) on `class`, IF its target concept has a live route (per
/// [`nav::route_for`] through [`nav::nav_edges`]) — `None` for a "dead
/// lane" association (a known, undeferred-but-unrouted target such as
/// `author`/`assignee` today). This is the
/// single source of truth [`kind_for`] also consults, so the column
/// kind and the cell's actual href never disagree.
fn nav_href(class: &Class, role: &str, fk_id: i64) -> Option<String> {
    nav::nav_edges(class)
        .into_iter()
        .find(|e| e.role == role)
        .and_then(|e| e.route)
        .map(|route| format!("{route}/{fk_id}"))
}

/// Field order + `WideFieldMask` for a skin. Order is what the skin
/// author writes (and drives display order via [`columns_for`]); the
/// mask (built from the same names' basis positions) is what actually
/// gates membership — the two are kept in one struct so a skin is
/// defined once.
struct Skin {
    order: &'static [&'static str],
    mask: WideFieldMask,
}

fn skin(basis: &[String], order: &'static [&'static str]) -> Skin {
    // Canonical mask minting (lance-graph #669): `from_universe_present`
    // sets bit `i` iff `basis[i] ∈ order` — the SAME sort-agnostic
    // membership rule odoo-rs's `mint_wide_mask` and the Rails/ERB
    // `ViewFieldSet` use, so op-nexgen mints the IDENTICAL mask as every
    // other ClassView consumer (the DTO-Lego-brick interchange guarantee).
    // The basis is far under the 256-field SOC-split cap, so the mint
    // cannot error here — a >256 universe would be a "split this class"
    // signal, not a mask to widen (the rolling-bucket overflow path for
    // un-split God objects lives in `crate::viewfilter::bucketized_masks`).
    let universe: Vec<&str> = basis.iter().map(String::as_str).collect();
    let view = WideFieldMask::from_universe_present(&universe, order)
        .expect("class basis is well under the 256-field SOC cap");
    // The facet-presence gate: every basis field exists in memory today,
    // so `present` = the full basis — minted on-brick, and the seam where
    // a disabled facet would narrow what a tenant's ClassView carries.
    let present = WideFieldMask::from_universe_present(&universe, &universe)
        .expect("class basis is well under the 256-field SOC cap");
    // The ViewFilter (one brick, three sources): rbac ∩ present ∩ view.
    // Anonymous demo posture → every addressable position today; when a
    // role store lands, columns drop per role with no change here.
    Skin {
        order,
        mask: viewfilter::view_filter(&viewfilter::current_rbac_field_mask(), &present, &view),
    }
}

/// Board (list, standalone) skin: the kanban card columns.
const WP_BOARD_ORDER: &[&str] = &["subject", "project", "done_ratio"];

/// Detail skin: the fuller work-package detail page.
const WP_DETAIL_ORDER: &[&str] = &[
    "status",
    "project",
    "type",
    "priority",
    "author",
    "assignee",
    "start_date",
    "due_date",
    "estimated_hours",
    "done_ratio",
    "description",
];

/// Form skin: the editable work-package fields (posted under their raw
/// `_id` FK keys, not the association role names — see
/// [`WP_EXTRA_FIELDS`]).
/// The new-work-package form: the edit form without `done_ratio` (derived) and
/// `lock_version` (there is no record yet). Type and status may be left blank:
/// the boundary then takes the project's first enabled type and `Status.default`.
const WP_NEW_ORDER: &[&str] = &[
    "subject",
    "type_id",
    "status_id",
    "priority_id",
    "assigned_to_id",
    "start_date",
    "due_date",
    "estimated_hours",
    "description",
];

const WP_FORM_ORDER: &[&str] = &[
    "subject",
    "status_id",
    "type_id",
    "priority_id",
    "assigned_to_id",
    "start_date",
    "due_date",
    "estimated_hours",
    "done_ratio",
    "description",
    "lock_version",
];

/// Stacked skin: the board mask, minus the `project` column — used
/// when a work-package list is embedded UNDER a project detail page
/// (the parent context already names the project, so repeating it in
/// every row is noise). Built by intersecting `WP_BOARD_ORDER`'s mask
/// with a "context" mask of every basis field EXCEPT `project` —
/// demonstrating `WideFieldMask` composition (the stud algebra) rather
/// than hand-editing a second literal field list. Both operands are
/// minted through the canonical `from_universe_present` brick — no raw
/// `from_positions`, so the SOC-cap guard applies to every mask here.
fn wp_stacked_skin(basis: &[String]) -> Skin {
    let board = skin(basis, WP_BOARD_ORDER);
    // The "in-project context" universe: present = every basis field but
    // `project`. Minted on-brick (identical rule to odoo-rs/ViewFieldSet).
    let universe: Vec<&str> = basis.iter().map(String::as_str).collect();
    let context_present: Vec<&str> = universe
        .iter()
        .copied()
        .filter(|&n| n != "project")
        .collect();
    let without_project = WideFieldMask::from_universe_present(&universe, &context_present)
        .expect("class basis is well under the 256-field SOC cap");
    Skin {
        order: WP_BOARD_ORDER,
        mask: board.mask.intersect(&without_project),
    }
}

/// Project detail skin.
const PROJECT_DETAIL_ORDER: &[&str] = &[
    "identifier",
    "public",
    "active",
    "created_at",
    "description",
];

/// Project form skin.
const PROJECT_FORM_ORDER: &[&str] = &["name", "public", "active", "description"];

/// Project index (list) skin.
const PROJECT_INDEX_ORDER: &[&str] = &["identifier", "public", "active"];

/// Intern the app's REAL route skins into a [`viewfilter::ViewRegistry`]
/// — every route arm's `(concept, mask)` becomes an interned node, so two
/// operations minting the same projection resolve to ONE node (route-arm
/// dedup + constructor amortization), and the one genuine stack today
/// (`/projects/:id` composing the stacked work-package list) is a child
/// edge interned children-first. Called at boot (`main`) where the
/// once-pass construction-order check and the forward/backward bijective
/// round trip run over exactly what the routes serve.
pub fn view_registry() -> viewfilter::ViewRegistry {
    let wp_basis = wp_basis();
    let project_basis = project_basis();
    let mut reg = viewfilter::ViewRegistry::new();
    let leaf = |reg: &mut viewfilter::ViewRegistry, concept, mask| {
        reg.intern(concept, mask, vec![])
            .expect("leaf nodes have no children — cannot violate construction order")
    };
    // Leaf skins first (children before parents — the construction order
    // IS the topological order, so the stack is acyclic by construction).
    leaf(
        &mut reg,
        "ProjectWorkItem",
        skin(&wp_basis, WP_BOARD_ORDER).mask,
    ); // `/`
    let wp_stacked = leaf(&mut reg, "ProjectWorkItem", wp_stacked_skin(&wp_basis).mask);
    leaf(
        &mut reg,
        "ProjectWorkItem",
        skin(&wp_basis, WP_DETAIL_ORDER).mask,
    ); // `/work_packages/:id`
    leaf(
        &mut reg,
        "ProjectWorkItem",
        skin(&wp_basis, WP_FORM_ORDER).mask,
    ); // `…/edit`
    leaf(
        &mut reg,
        "Project",
        skin(&project_basis, PROJECT_INDEX_ORDER).mask,
    ); // `/projects`
    leaf(
        &mut reg,
        "Project",
        skin(&project_basis, PROJECT_FORM_ORDER).mask,
    ); // `…/edit`
       // The real nesting: project detail stacks the WP list (child already
       // interned above — children-first, checked by `intern` itself).
    reg.intern(
        "Project",
        skin(&project_basis, PROJECT_DETAIL_ORDER).mask,
        vec![wp_stacked],
    )
    .expect("wp_stacked is interned above — construction order holds");
    // The desk-backed pages: a list and a detail skin each (leaves).
    for view in desk_views::VIEWS {
        for mask in desk_views::masks(view) {
            leaf(&mut reg, view.concept, mask);
        }
    }
    reg
}

/// Boot-time proof that the rolling-bucket overflow path is equivalent to
/// the direct mint on the app's REAL bases (both fit one bucket today) —
/// so the God-object path is already proven before any basis grows past
/// the 256-field cap.
pub fn bases_bucket_roundtrip() -> bool {
    let wp_basis = wp_basis();
    let project_basis = project_basis();
    let wp_universe: Vec<&str> = wp_basis.iter().map(String::as_str).collect();
    let project_universe: Vec<&str> = project_basis.iter().map(String::as_str).collect();
    viewfilter::buckets_match_direct(&wp_universe, WP_BOARD_ORDER)
        && viewfilter::buckets_match_direct(&wp_universe, WP_DETAIL_ORDER)
        && viewfilter::buckets_match_direct(&project_universe, PROJECT_DETAIL_ORDER)
}

/// Human caption for a basis field name — mirrors the captions the
/// hand-listed `RenderColumn` vecs used to carry verbatim.
fn caption_for(name: &str) -> &'static str {
    use crate::i18n::{t, tl};
    match name {
        "subject" => t("attributes.subject"),
        "project" => t("attributes.project"),
        "status" | "status_id" => t("attributes.status"),
        "type" | "type_id" => t("attributes.type"),
        "priority" | "priority_id" => t("attributes.priority"),
        "author" => t("attributes.author"),
        "assignee" | "assigned_to_id" => t("attributes.assigned_to"),
        "start_date" => t("attributes.start_date"),
        // The port's English differs from `en.yml` ("Finish date", "Work",
        // "% Complete", "Created on"); English keeps the port's word.
        "due_date" => tl("attributes.due_date", "Due date"),
        "estimated_hours" => tl("attributes.estimated_hours", "Estimated hours"),
        "done_ratio" => tl("activerecord.attributes.work_package.done_ratio", "% Done"),
        "description" => t("attributes.description"),
        "lock_version" => t("attributes.lock_version"),
        "name" => t("attributes.name"),
        "identifier" => t("activerecord.attributes.project.identifier"),
        "public" => t("attributes.public"),
        "active" => t("attributes.active"),
        "created_at" => tl("attributes.created_at", "Created"),
        // No OpenProject key says "Work items" or "Field".
        "work_items" => "Work items",
        _ => "Field",
    }
}

/// Cell-kind dispatch for a basis field name, in the context of `class`.
/// A field that is one of `class`'s associations renders as
/// [`ColumnKind::RecordRef`] IF the association's target concept
/// resolves to a live route via [`nav::route_for`] (through
/// [`nav::nav_edges`]) — otherwise it stays [`ColumnKind::Plain`] (a
/// "dead lane": the label shows, but there's nowhere to link to yet).
/// This is the topology-driven half of (B): a new page landing for a
/// concept that already has an association edge lights the link up
/// without touching this function. Non-association fields keep the
/// small fixed kind table the hand-listed columns used to carry.
fn kind_for(name: &str, class: &Class) -> ColumnKind {
    match name {
        "id" => ColumnKind::IdLink,
        "subject" => ColumnKind::PrimaryLink,
        "done_ratio" => ColumnKind::ProgressBar,
        "description" => ColumnKind::RichText,
        _ => {
            let is_routed_assoc = nav::nav_edges(class)
                .into_iter()
                .find(|e| e.role == name)
                .is_some_and(|e| e.route.is_some());
            if is_routed_assoc {
                ColumnKind::RecordRef
            } else {
                ColumnKind::Plain
            }
        }
    }
}

/// Build the `RenderColumn` list a mask selects out of `basis`,
/// ordered per `order` (a skin's own field-order list) rather than raw
/// basis-position order — `order` is what a skin author writes (and
/// what the previous hand-listed `RenderColumn` vecs encoded
/// implicitly via `vec![...]` element order); `mask` is what actually
/// gates inclusion. A name in `order` that the mask doesn't select
/// (e.g. `stacked_mask` dropping `project`) is silently skipped — same
/// as a name not present in `basis` at all.
fn columns_for(
    basis: &[String],
    mask: &WideFieldMask,
    order: &[&str],
    class: &Class,
) -> Vec<RenderColumn> {
    order
        .iter()
        .filter_map(|name| {
            let pos = basis.iter().position(|b| b == name)?;
            if !mask.has(pos as u8) {
                return None;
            }
            let mut col = RenderColumn::new(
                (*name).to_string(),
                caption_for(name),
                kind_for(name, class),
            );
            if *name == "subject" {
                col = col.sortable();
            }
            if *name == "description" {
                col = col.block();
            }
            Some(col)
        })
        .collect()
}

/// Owned per-row data, built BEFORE any `RowSource`/`CellSource` borrows
/// are taken. `RowSource<'a>`/`CellSource<'a>` borrow `&str` data, so the
/// owned strings (and this `Vec`) must outlive the `Vec<RowSource>` that
/// references them — hence two passes: build owned data, then build rows.
struct OwnedRow {
    id: u64,
    subject: String,
    wp_href: String,
    project: String,
    project_href: String,
    done: u8,
    status_label: String,
    group_count: u32,
    is_group_head: bool,
}

/// The board's title: the product name and OpenProject's word for a board.
fn board_title() -> String {
    format!("OpenProject RS — {}", i18n::t("boards.label_board"))
}

/// GET `/` — the kanban board.
pub async fn board_page(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Html<String> {
    let Some(pool) = state.db.clone() else {
        return not_connected_page(&board_title(), "the board");
    };

    let statuses = StatusRepository::new(pool.clone())
        .find_all(200, 0)
        .await
        .unwrap_or_default();
    let wps = op_db::WorkPackageRepository::new(pool.clone())
        .find_all(500, 0)
        .await
        .unwrap_or_default();
    let projects = ProjectRepository::new(pool)
        .find_all(200, 0)
        .await
        .unwrap_or_default();

    let header = format!(
        "<header><h1>{}</h1><p>{} {} · {} {} · {} {}</p></header>",
        esc(&board_title()),
        wps.len(),
        i18n::tl("label_work_package_plural", "work packages"),
        projects.len(),
        i18n::tl("label_project_plural", "projects"),
        statuses.len(),
        i18n::tl("label_status_plural", "statuses"),
    );
    let fragment = render_board(&statuses, &wps, &projects, sort_order(&query, "subject"));

    Html(page_shell_at(
        "/",
        &board_title(),
        &format!("{header}<main>{fragment}</main>"),
    ))
}

/// Build the kanban board fragment from status/work-package/project rows.
///
/// Statuses are sorted by `position` (the OpenProject/Redmine board-column
/// order); work packages are grouped under their status so the first row
/// of each status carries a `GroupHeader` (rendered as the `tr.group`
/// separator by the `html_list_view` spine template) — that separator is
/// the kanban "column" boundary within the render-bake list view.
fn render_board(
    statuses: &[StatusRow],
    wps: &[op_db::work_packages::WorkPackageRow],
    projects: &[ProjectRow],
    subject_order: Option<bool>,
) -> String {
    let class = project_work_item();
    let basis = wp_basis();
    let board = skin(&basis, WP_BOARD_ORDER);
    let mut inline_columns: Vec<RenderColumn> =
        vec![RenderColumn::new("id", "#", ColumnKind::IdLink)];
    inline_columns.extend(columns_for(&basis, &board.mask, board.order, &class));
    let block_columns: Vec<RenderColumn> = Vec::new();

    let project_names: HashMap<i64, String> =
        projects.iter().map(|p| (p.id, p.name.clone())).collect();

    let mut sorted_statuses: Vec<&StatusRow> = statuses.iter().collect();
    sorted_statuses.sort_by_key(|s| s.position);

    // Pass 1: owned data, in kanban (status, then work-package) order.
    let mut owned: Vec<OwnedRow> = Vec::new();
    for status in &sorted_statuses {
        let mut in_status: Vec<&op_db::work_packages::WorkPackageRow> =
            wps.iter().filter(|w| w.status_id == status.id).collect();
        in_status.sort_by_key(|w| w.id);
        // `?sort=subject:asc|desc` orders each status column by subject.
        if let Some(asc) = subject_order {
            sort_by_text(&mut in_status, asc, |w| w.subject.clone());
        }
        let count = in_status.len() as u32;

        for (i, wp) in in_status.into_iter().enumerate() {
            let project = project_names
                .get(&wp.project_id)
                .cloned()
                .unwrap_or_else(|| format!("#{}", wp.project_id));
            owned.push(OwnedRow {
                id: wp.id as u64,
                subject: wp.subject.clone(),
                wp_href: format!("/work_packages/{}", wp.id),
                project,
                project_href: format!("/projects/{}", wp.project_id),
                done: wp.done_ratio.clamp(0, 100) as u8,
                status_label: status.name.clone(),
                group_count: count,
                is_group_head: i == 0,
            });
        }
    }

    // Pass 2: rows borrowing from `owned` + `inline_columns`.
    let rows: Vec<RowSource> = owned
        .iter()
        .map(|o| RowSource {
            record_id: o.id,
            css_classes: "",
            group: if o.is_group_head {
                Some(GroupHeader {
                    label: &o.status_label,
                    count: o.group_count,
                })
            } else {
                None
            },
            inline: vec![
                CellSource {
                    column: &inline_columns[0],
                    css_classes: "",
                    data: CellData::IdLink {
                        id: o.id,
                        href: &o.wp_href,
                    },
                },
                CellSource {
                    column: &inline_columns[1],
                    css_classes: "",
                    data: CellData::PrimaryLink {
                        label: &o.subject,
                        href: &o.wp_href,
                    },
                },
                CellSource {
                    column: &inline_columns[2],
                    css_classes: "",
                    data: CellData::RecordRef {
                        label: &o.project,
                        href: &o.project_href,
                        target_concept: "project",
                    },
                },
                CellSource {
                    column: &inline_columns[3],
                    css_classes: "",
                    data: CellData::ProgressBar { pct: o.done },
                },
            ],
            block: vec![],
        })
        .collect();

    let concept = class.canonical_concept.clone().unwrap_or_default();
    let class_id = canonical_concept_id(&concept).unwrap_or(0);

    render_list(
        i18n::t("label_work_package_plural"),
        class_id,
        &concept,
        &inline_columns,
        &block_columns,
        &rows,
    )
    .unwrap_or_else(|e| format!("<pre>render error: {e}</pre>"))
}

/// Minimal HTML-escape for untrusted text interpolated into `headline_html`
/// / page `<title>` / `RichText` bodies — the only three spots the
/// render-bake spine does NOT auto-escape for us (see `html_detail_view.rs`
/// doc comment on `render_detail`'s `headline_html` param, and `cells.rs`'s
/// `RichTextCell` which is `escape = "none"` by design so pre-rendered
/// prose HTML can pass through). Order matters: `&` first.
fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Marks a response as per-user: the pages show tools by the caller's permissions, so no
/// shared cache may keep them.
fn private_no_store(mut resp: Response) -> Response {
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    resp
}

/// Shared "database not connected" fallback page — used by the board and
/// both detail routes when `state.db` is `None`.
fn not_connected_page(title: &str, subject: &str) -> Html<String> {
    Html(page_shell(
        title,
        &format!(
            "<main><p class=\"empty\">Database not connected — {subject} needs a live DB pool.</p></main>"
        ),
    ))
}

/// A small breadcrumb back to the board, prepended above every detail page.
fn breadcrumb() -> String {
    format!(
        "<p class=\"breadcrumb\"><a href=\"/\">{}</a></p>",
        back_to_board()
    )
}

/// `Edit work package #12` (`label_work_package_edit`, which takes the name).
fn wp_edit_title(id: i64) -> String {
    i18n::interp(
        i18n::t("label_work_package_edit"),
        &[("name", &format!("#{id}"))],
    )
}

/// `Edit project #12` (the words of `permission_edit_project`).
fn project_edit_title(id: i64) -> String {
    format!("{} #{id}", i18n::t("permission_edit_project"))
}

/// The "← Board" back link text.
fn back_to_board() -> String {
    format!("← {}", esc(crate::i18n::t("boards.label_board")))
}

/// Breadcrumb, plus an "Edit" link to the render-bake `HtmlForm` edit route
/// when the caller may edit the record. The link is shown exactly when the
/// edit form would open (the same authorization), so it never leads to a 403.
#[cfg(test)]
fn detail_toolbar(edit_href: Option<&str>) -> String {
    let edit = format!("✎ {}", i18n::t("button_edit"));
    toolbar(&[edit_href.map(|h| (edit.as_str(), h, "edit-link"))])
}

/// Breadcrumb plus each present `(label, href, class)` action link, in order.
/// With no action present it is exactly [`breadcrumb`].
fn toolbar(actions: &[Option<(&str, &str, &str)>]) -> String {
    toolbar_with(actions, "")
}

/// [`toolbar`] with `extra` trusted HTML (a form the caller built, every value escaped)
/// after the links. A form may not sit inside a `<p>`, so a toolbar with extra markup is
/// a `<div class="breadcrumb">`, styled the same.
fn toolbar_with(actions: &[Option<(&str, &str, &str)>], extra: &str) -> String {
    let links: String = actions
        .iter()
        .flatten()
        .map(|(label, href, class)| {
            format!(
                " · <a href=\"{}\" class=\"{}\">{}</a>",
                esc(href),
                esc(class),
                esc(label)
            )
        })
        .collect();
    if !extra.is_empty() {
        return format!(
            "<div class=\"breadcrumb\"><a href=\"/\">{}</a>{links}{extra}</div>",
            back_to_board()
        );
    }
    if links.is_empty() {
        return breadcrumb();
    }
    format!(
        "<p class=\"breadcrumb\"><a href=\"/\">{}</a>{links}</p>",
        back_to_board()
    )
}

/// The order a `?sort=<column>:asc|desc` query asks for on `column`
/// (`Some(true)` ascending), as the list template's sortable header links it.
/// Any other value, or another column, asks for nothing.
fn sort_order(query: &HashMap<String, String>, column: &str) -> Option<bool> {
    let (col, dir) = query.get("sort")?.split_once(':')?;
    if col != column {
        return None;
    }
    match dir {
        "asc" => Some(true),
        "desc" => Some(false),
        _ => None,
    }
}

/// Sorts `items` by the lower-cased `key`, ascending or descending, keeping
/// equal keys in their incoming order in both directions.
fn sort_by_text<T>(items: &mut [T], ascending: bool, key: impl Fn(&T) -> String) {
    if ascending {
        items.sort_by_cached_key(|i| key(i).to_lowercase());
    } else {
        items.sort_by_cached_key(|i| std::cmp::Reverse(key(i).to_lowercase()));
    }
}

/// The detail toolbar for work package `id`: an Edit link only when the edit
/// handlers would accept this caller (the same `authorize_update` they run).
/// A store fault hides the link and is logged; the page still renders.
async fn wp_detail_toolbar<S: WpStore>(store: &S, ctx: &WriteCtx<'_>, id: i64) -> DetailToolbar {
    let (may_edit, may_delete) = wp_edit_delete_rights(store, ctx, id, "detail toolbar").await;
    let may_copy = wp_may_copy(store, ctx, id, "detail toolbar").await;
    // "Create child" opens the new form for this work package's project, so it is offered
    // exactly when that form would open: a signed-in caller who may add work packages there.
    // It is not offered on a milestone (the representer: `next if represented.milestone?`) nor
    // where the form would refuse the parent (a caller who may not view it).
    // "Log time" opens the form that `time_log::form_core` serves, so it is offered exactly when
    // that form would open (and the post accept): the same `authorize_log_time`.
    let may_log_time = time_log::authorize_log_time(store, ctx, id).await.is_ok();
    let may_add_child = match store.find_wp(id).await {
        Ok(Some(wp)) => match store.type_is_milestone(wp.type_id).await {
            Ok(false) => {
                rail_may_add(store, ctx, wp.project_id).await
                    && rail_may_view(store, ctx, wp.project_id).await
            }
            Ok(true) => false,
            Err(e) => {
                tracing::warn!(id, error = %e.0, "detail toolbar: Create child hidden, type not read");
                false
            }
        },
        Ok(None) => false,
        Err(e) => {
            tracing::warn!(id, error = %e.0, "detail toolbar: Create child hidden, work package not read");
            false
        }
    };
    let edit_href = format!("/work_packages/{id}/edit");
    let copy_href = format!("/work_packages/{id}/copy");
    let delete_href = format!("/work_packages/{id}/delete");
    let child_href = format!("/work_packages/new?parent_id={id}");
    let log_time_href = format!("/work_packages/{id}/time_entries/dialog");
    let (watch_form, fresh_cookie) = match watch_form(store, ctx, id).await {
        Some((form, fresh)) => (form, fresh),
        None => (String::new(), None),
    };
    let edit_label = format!("✎ {}", i18n::t("button_edit"));
    let child_label = format!(
        "+ {}",
        i18n::tl(
            "work_package_relations_tab.relations.new_child",
            "Create child"
        )
    );
    DetailToolbar {
        html: toolbar_with(
            &[
                may_edit.then_some((edit_label.as_str(), edit_href.as_str(), "edit-link")),
                may_copy.then_some((
                    i18n::t("button_duplicate"),
                    copy_href.as_str(),
                    "duplicate-link",
                )),
                may_add_child.then_some((child_label.as_str(), child_href.as_str(), "new-link")),
                may_log_time.then_some((
                    i18n::t("button_add_time_entry"),
                    log_time_href.as_str(),
                    "log-time-link",
                )),
                may_delete.then_some((
                    i18n::t("button_delete"),
                    delete_href.as_str(),
                    "delete-link",
                )),
            ],
            &watch_form,
        ),
        fresh_cookie,
    }
}

/// The detail toolbar and, when its Watch form needed a token for a browser that has no
/// form cookie yet, the cookie the response must set for the post to validate.
struct DetailToolbar {
    html: String,
    fresh_cookie: Option<String>,
}

/// The permission that makes a work package visible, and with it watchable: OpenProject
/// `acts_as_watchable(permission: :view_work_packages)` (`app/models/work_package.rb:136`),
/// checked by `Watcher#validate_user_allowed_to_watch` and, on the page route, by
/// `WatchersController#deny_access_unless_visible`.
const VIEW_WORK_PACKAGES: &str = "view_work_packages";

const SIGN_IN_TO_WATCH: &str =
    "Watching needs a signed-in user. Sign in, or ask the administrator to configure sign-in.";

/// Who may watch or unwatch work package `id`, as the page routes decide it: a signed-in,
/// provisioned person (`WatchersController` `require_login`; the anonymous caller never
/// writes, decision 0001, demo posture or not) who may view the work package in its active
/// project. Returns the person's `users.login`; the `Err` is the ready-to-send page.
#[expect(
    clippy::result_large_err,
    reason = "the Err is the ready-to-send error page, returned straight to the handler"
)]
async fn authorize_watch<S: WpStore>(
    store: &S,
    ctx: &WriteCtx<'_>,
    id: i64,
) -> Result<String, Response> {
    let mutation::Caller::Actor { login } = write_guard::caller_of(ctx.who, ctx.allow_anonymous)
    else {
        return Err(sign_in_required(SIGN_IN_TO_WATCH));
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
        return Err(not_authorized(
            "You are not allowed to watch this work package.",
        ));
    }
    Ok(login)
}

/// The Watch / Unwatch form for the detail toolbar, shown exactly when [`watch_core`] would
/// accept this caller; the second value is a fresh form cookie to set, if one was minted.
/// A store fault hides the button and is logged; the page still renders.
async fn watch_form<S: WpStore>(
    store: &S,
    ctx: &WriteCtx<'_>,
    id: i64,
) -> Option<(String, Option<String>)> {
    let login = authorize_watch(store, ctx, id).await.ok()?;
    let watching = match store.is_watching(&login, id).await {
        Ok(w) => w,
        Err(e) => {
            tracing::warn!(work_package = id, error = %e, "watch state not read");
            return None;
        }
    };
    let (cookie, fresh) = match write_guard::cookie_from_headers(ctx.headers) {
        Some(c) => (c, false),
        None => (write_guard::new_cookie_value(), true),
    };
    let token = write_guard::token_for(ctx.secret, &cookie, &actor_key(ctx.who));
    let (action, label) = if watching {
        ("unwatch", i18n::t("button_unwatch"))
    } else {
        ("watch", i18n::t("button_watch"))
    };
    let form = format!(
        " · <form method=\"post\" action=\"/work_packages/{id}/{action}\" class=\"watch-form\">\
<input type=\"hidden\" name=\"{CSRF_FIELD}\" value=\"{token}\">\
<button type=\"submit\" class=\"watch-btn\">{label}</button></form>",
        token = esc(&token),
    );
    Some((form, fresh.then_some(cookie)))
}

/// POST `/work_packages/:id/watch`: the signed-in caller starts watching.
pub async fn work_package_watch(
    Path(id): Path<i64>,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    watch_handler(id, state, headers, who, form, true).await
}

/// POST `/work_packages/:id/unwatch`: the signed-in caller stops watching.
pub async fn work_package_unwatch(
    Path(id): Path<i64>,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    watch_handler(id, state, headers, who, form, false).await
}

async fn watch_handler(
    id: i64,
    state: Arc<AppState>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
    form: HashMap<String, String>,
    watching: bool,
) -> Response {
    let Some(pool) = state.db.clone() else {
        return not_connected_page("Watch work package", "this action").into_response();
    };
    let who = who.map(|Extension(w)| w);
    let ctx = WriteCtx::from_request(who.as_ref(), &headers);
    watch_core(&PgWpStore { pool }, id, &ctx, &form, watching).await
}

/// Core of the watch and unwatch posts: authorize, then CSRF, then write, then 303 back to
/// the work package. Both directions are idempotent, as in OpenProject
/// (`WatchersController#set_watcher`, `redirect_back` with `see_other`).
async fn watch_core<S: WpStore>(
    store: &S,
    id: i64,
    ctx: &WriteCtx<'_>,
    form: &HashMap<String, String>,
    watching: bool,
) -> Response {
    let login = match authorize_watch(store, ctx, id).await {
        Ok(login) => login,
        Err(page) => return page,
    };
    if !ctx.csrf_ok(form) {
        return forbidden("Missing or invalid form token. Reload the page and try again.");
    }
    match store.set_watching(&login, id, watching).await {
        Ok(()) => Redirect::to(&format!("/work_packages/{id}")).into_response(),
        Err(e) => internal_error(e),
    }
}

/// Whether the caller may edit and may delete work package `id`: the decisions the
/// edit and delete handlers take (`authorize_update`, `authorize_delete`), shared by
/// the detail toolbar and the dual page's rail so they cannot drift apart. A store
/// fault means "may not" and is logged.
async fn wp_edit_delete_rights<S: WpStore>(
    store: &S,
    ctx: &WriteCtx<'_>,
    id: i64,
    context: &'static str,
) -> (bool, bool) {
    let caller = write_guard::caller_of(ctx.who, ctx.allow_anonymous);
    let may_edit = match mutation::authorize_update(&PageStore(store), &caller, id).await {
        Ok(_) => true,
        Err(MutationError::Store(e)) => {
            tracing::warn!(work_package = id, context, error = %e, "edit permission not checked");
            false
        }
        Err(_) => false,
    };
    let may_delete = !matches!(caller, mutation::Caller::Anonymous { .. })
        && mutation::authorize_delete(&PageStore(store), &caller, id)
            .await
            .is_ok();
    (may_edit, may_delete)
}

/// One icon of the dual page's rail: a plain link to an existing, permission-checked page.
struct RailTool {
    icon: &'static str,
    label: &'static str,
    href: String,
}

/// Where the rail's "New work package" icon points and which projects it asks about.
enum RailNew {
    /// A project's own list: the new form for that project.
    Project(i64),
    /// The global list: the new form that asks for a project. `active` are the active
    /// projects the list knows (an admin may add in any of them).
    Global { active: Vec<i64> },
}

/// Whether the caller is signed in and may add work packages to `project_id`: what
/// [`new_form_core`] requires before it opens the form for a fixed project.
async fn rail_may_add<S: WpStore>(store: &S, ctx: &WriteCtx<'_>, project_id: i64) -> bool {
    let caller = write_guard::caller_of(ctx.who, ctx.allow_anonymous);
    if !matches!(caller, mutation::Caller::Actor { .. }) {
        return false;
    }
    let page_store = PageStore(store);
    match (
        mutation::MutationStore::project_active(&page_store, project_id).await,
        mutation::MutationStore::principal(&page_store, &caller, project_id).await,
    ) {
        (Ok(active), Ok(principal)) => write_guard::may(&principal, active, ADD_WORK_PACKAGES),
        _ => false,
    }
}

/// Whether the caller may view work packages in `project_id` ([`VIEW_WORK_PACKAGES`]).
async fn rail_may_view<S: WpStore>(store: &S, ctx: &WriteCtx<'_>, project_id: i64) -> bool {
    let caller = write_guard::caller_of(ctx.who, ctx.allow_anonymous);
    let page_store = PageStore(store);
    match (
        mutation::MutationStore::project_active(&page_store, project_id).await,
        mutation::MutationStore::principal(&page_store, &caller, project_id).await,
    ) {
        (Ok(active), Ok(principal)) => write_guard::may(&principal, active, VIEW_WORK_PACKAGES),
        _ => false,
    }
}

/// Whether the caller may add work packages in at least one project, for the global list:
/// [`rail_may_add`] for some project, answered from [`WpStore::add_grants`] in at most two
/// queries. An admin may add in any of `active`; anyone else in the active projects their
/// roles grant it in. A store fault hides the icon and is logged.
async fn rail_may_add_anywhere<S: WpStore>(store: &S, ctx: &WriteCtx<'_>, active: &[i64]) -> bool {
    match store.add_grants(ctx.who, ctx.allow_anonymous).await {
        Ok(write_guard::AddGrants::Nobody) => false,
        Ok(write_guard::AddGrants::Admin) => !active.is_empty(),
        Ok(write_guard::AddGrants::Projects(ids)) => !ids.is_empty(),
        Err(e) => {
            tracing::warn!(error = %e, "dual page rail: add permission not checked");
            false
        }
    }
}

/// The tools the caller may use on the dual page, in rail order: with a selected
/// work package Edit, Delete and Open full page; then New work package when any
/// candidate project accepts an add. Each is gated exactly as its target page is;
/// an anonymous caller gets no Edit, Delete or New.
async fn rail_tools<S: WpStore>(
    store: &S,
    ctx: &WriteCtx<'_>,
    selected: Option<i64>,
    new: Option<RailNew>,
) -> Vec<RailTool> {
    let signed_in = matches!(
        write_guard::caller_of(ctx.who, ctx.allow_anonymous),
        mutation::Caller::Actor { .. }
    );
    let mut tools = Vec::new();
    if let Some(id) = selected {
        let (may_edit, may_delete) = if signed_in {
            wp_edit_delete_rights(store, ctx, id, "dual page rail").await
        } else {
            (false, false)
        };
        if may_edit {
            tools.push(RailTool {
                icon: "✏️",
                label: i18n::t("button_edit"),
                href: format!("/work_packages/{id}/edit"),
            });
        }
        if may_delete {
            tools.push(RailTool {
                icon: "🗑️",
                label: i18n::t("button_delete"),
                href: format!("/work_packages/{id}/delete"),
            });
        }
        tools.push(RailTool {
            icon: "↗",
            label: "Open full page",
            href: format!("/work_packages/{id}"),
        });
    }
    if let Some(new) = new {
        let (may_add, href) = match new {
            RailNew::Project(id) => (
                rail_may_add(store, ctx, id).await,
                format!("/work_packages/new?project_id={id}"),
            ),
            RailNew::Global { active } => (
                rail_may_add_anywhere(store, ctx, &active).await,
                "/work_packages/new".to_string(),
            ),
        };
        if may_add {
            tools.push(RailTool {
                icon: "➕",
                label: i18n::t("label_work_package_new"),
                href,
            });
        }
    }
    tools
}

/// The rail's contents: a vertical `<nav class="rail-tools">` of icon links (the
/// text label is each link's `title` and `aria-label`). Empty tools give an empty nav.
fn render_rail_tools(tools: &[RailTool]) -> String {
    let links: String = tools
        .iter()
        .map(|t| {
            format!(
                "<a href=\"{}\" title=\"{l}\" aria-label=\"{l}\">{}</a>",
                esc(&t.href),
                t.icon,
                l = esc(t.label)
            )
        })
        .collect();
    format!("<nav class=\"rail-tools\" aria-label=\"Tools\">{links}</nav>")
}

/// The `open` id when it names a work package of the list (open, in scope), else none.
fn selected_wp(
    wps: &[op_db::work_packages::WorkPackageRow],
    names: &WpListNames<'_>,
    open: Option<i64>,
) -> Option<i64> {
    let id = open?;
    open_sorted(wps, names, None)
        .iter()
        .any(|w| w.id == id)
        .then_some(id)
}

/// The detail toolbar for a project: an Edit link only when the edit handlers
/// would accept this caller (the same principal and permission check). A store
/// fault hides the link and is logged; the page still renders.
async fn project_detail_toolbar(
    pool: &sqlx::PgPool,
    ctx: &WriteCtx<'_>,
    row: &ProjectRow,
) -> String {
    let principal = match write_guard::load_principal(pool, ctx.who, row.id, ctx.allow_anonymous)
        .await
    {
        Ok(principal) => Some(principal),
        Err(e) => {
            tracing::warn!(project = row.id, error = %e.0, "detail page: edit permission not checked");
            None
        }
    };
    project_toolbar(row, principal.as_ref(), ctx)
}

/// The project toolbar for a resolved principal (`None`: the store could not
/// say, so nothing is offered). "New work package" needs what
/// `mutation::create` needs: a signed-in person and `add_work_packages`.
fn project_toolbar(row: &ProjectRow, principal: Option<&Principal>, ctx: &WriteCtx<'_>) -> String {
    let may = |permission| principal.is_some_and(|p| write_guard::may(p, row.active, permission));
    let signed_in = matches!(
        write_guard::caller_of(ctx.who, ctx.allow_anonymous),
        mutation::Caller::Actor { .. }
    );
    let edit_href = format!("/projects/{}/edit", row.id);
    let new_href = format!("/work_packages/new?project_id={}", row.id);
    let edit_label = format!("✎ {}", i18n::t("button_edit"));
    let new_label = format!("+ {}", i18n::t("label_work_package_new"));
    toolbar(&[
        may(EDIT_PROJECT).then_some((edit_label.as_str(), edit_href.as_str(), "edit-link")),
        (signed_in && may(ADD_WORK_PACKAGES)).then_some((
            new_label.as_str(),
            new_href.as_str(),
            "new-link",
        )),
    ])
}

// ── Work package detail ──────────────────────────────────────────────

/// The work package the detail page shows: `Ok(None)` is the not-found page, a store fault 500.
/// Generic over the store so the handler's lookup is tested without a database.
#[expect(
    clippy::result_large_err,
    reason = "the Err is the ready-to-send error page, returned straight to the handler"
)]
async fn detail_lookup<S: WpStore>(
    store: &S,
    id: i64,
) -> Result<op_db::work_packages::WorkPackageRow, Response> {
    lookup_wp(store.find_wp(id).await)
}

/// GET `/work_packages/:id` — rendered detail page for one work package.
///
/// Resolves the work package's family-edge ids (status/project/type/
/// priority/author/assignee) to display names via their repositories,
/// then hands off to [`render_wp_detail`] (the pure, DB-less render path
/// covered by the unit test below).
pub async fn work_package_detail(
    Path(id): Path<i64>,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(pool) = state.db.clone() else {
        return not_connected_page(i18n::t("label_work_package"), "this page").into_response();
    };

    // `Ok(None)` is 404; a database error is 500 (never collapsed into "not found").
    let wp = match detail_lookup(&PgWpStore { pool: pool.clone() }, id).await {
        Ok(wp) => wp,
        Err(resp) => return resp,
    };

    let status_name = StatusRepository::new(pool.clone())
        .find_by_id(wp.status_id)
        .await
        .ok()
        .flatten()
        .map(|s: StatusRow| s.name)
        .unwrap_or_else(|| format!("#{}", wp.status_id));

    let project_name = ProjectRepository::new(pool.clone())
        .find_by_id(wp.project_id)
        .await
        .ok()
        .flatten()
        .map(|p: ProjectRow| p.name)
        .unwrap_or_else(|| format!("#{}", wp.project_id));

    let type_name = TypeRepository::new(pool.clone())
        .find_by_id(wp.type_id)
        .await
        .ok()
        .flatten()
        .map(|t| t.name)
        .unwrap_or_else(|| format!("#{}", wp.type_id));

    let priority_name = match wp.priority_id {
        Some(pid) => PriorityRepository::new(pool.clone())
            .find_by_id(pid)
            .await
            .ok()
            .flatten()
            .map(|p| p.name)
            .unwrap_or_else(|| format!("#{pid}")),
        None => "—".to_string(),
    };

    let author_name = UserRepository::new(pool.clone())
        .find_by_id(wp.author_id)
        .await
        .ok()
        .flatten()
        .map(|u| u.full_name())
        .unwrap_or_else(|| format!("#{}", wp.author_id));

    let assignee_name = match wp.assigned_to_id {
        Some(uid) => UserRepository::new(pool.clone())
            .find_by_id(uid)
            .await
            .ok()
            .flatten()
            .map(|u| u.full_name())
            .unwrap_or_else(|| format!("#{uid}")),
        None => "—".to_string(),
    };

    let fragment = render_wp_detail(
        &wp,
        &status_name,
        &project_name,
        &type_name,
        &priority_name,
        &author_name,
        &assignee_name,
    );

    let who = who.map(|Extension(w)| w);
    let ctx = WriteCtx::from_request(who.as_ref(), &headers);
    let toolbar = wp_detail_toolbar(&PgWpStore { pool: pool.clone() }, &ctx, id).await;
    let resp = private_no_store(
        Html(page_shell_at(
            "/",
            &format!(
                "{} #{id} — {}",
                i18n::t("label_work_package"),
                esc(&wp.subject)
            ),
            &format!(
                "{}<main>{}{}{fragment}</main>",
                toolbar.html,
                copy_dropped_notice(&query),
                wp_tabs::tab_bar(id, wp_tabs::Tab::Overview)
            ),
        ))
        .into_response(),
    );
    with_form_cookie(resp, toolbar.fresh_cookie.as_deref(), ctx.secure_cookie)
}

/// `resp` with the CSRF cookie set when the page minted one (`fresh`): the cookie its form
/// tokens are bound to, which the browser must send back with the post.
fn with_form_cookie(mut resp: Response, fresh: Option<&str>, secure: bool) -> Response {
    if let Some(cookie) = fresh {
        if let Ok(v) = HeaderValue::from_str(&write_guard::set_cookie_value(cookie, secure)) {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    resp
}

/// Which part of the detail grid a field lives in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    /// Spans both columns, in its own row (Redmine has no slot for it
    /// in the split, or — like `description` — renders it full width).
    Full,
    /// Redmine's `splitcontentleft`.
    Left,
    /// Redmine's `splitcontentright`.
    Right,
}

/// Declarative layout of the work-package field view, mirroring
/// Redmine's `issues/show.html.erb` (lines 73-108) /
/// `IssueFieldsRows` (`issues_helper.rb` 326-400): `(wp_basis field
/// name, side, Redmine css class of the `div.attribute`)`. Table order
/// is row order within a side; a `Full` entry starts a new row below
/// everything placed so far.
///
/// * Left column: status, priority, assigned_to (op: `assignee`).
/// * Right column: start_date, due_date, done_ratio, estimated_hours.
/// * Redmine fields op's basis does not model, hence skipped:
///   `category` and `fixed_version` (left column) and `spent_time`
///   (right column). `WorkPackageRow` carries `category_id`/`version_id`
///   but `wp_basis()` has no such positions, so there is no address to
///   gate or render them at.
/// * Op fields Redmine has no split slot for (`type`, `project`,
///   `author`) are a full-width group ABOVE the split; `description`
///   is full width BELOW it (Redmine also renders it under the split).
///   `subject` is the section title, as in Redmine.
///
/// Redmine's `disabled_core_fields` is the `WideFieldMask` of the detail
/// skin: a field whose position bit is off is never emitted.
const WP_FIELD_SPLIT: &[(&str, Side, &str)] = &[
    ("type", Side::Full, "tracker"),
    ("project", Side::Full, "project"),
    ("author", Side::Full, "author"),
    ("status", Side::Left, "status"),
    ("priority", Side::Left, "priority"),
    ("assignee", Side::Left, "assigned-to"),
    ("start_date", Side::Right, "start-date"),
    ("due_date", Side::Right, "due-date"),
    ("done_ratio", Side::Right, "progress"),
    ("estimated_hours", Side::Right, "estimated-hours"),
    ("description", Side::Full, "description"),
];

/// One placed field: its basis position (the `data-field-pos` address),
/// name, side, redmine css class and 1-based grid row.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PlacedField {
    pos: u8,
    name: &'static str,
    side: Side,
    css: &'static str,
    row: u32,
}

/// Place every `WP_FIELD_SPLIT` entry that exists in `basis` AND whose
/// position bit is on in `mask`. Pure; rows are assigned per column so
/// masked-out fields leave no gap.
fn wp_split_layout(basis: &[String], mask: &WideFieldMask) -> Vec<PlacedField> {
    let (mut left, mut right) = (1u32, 1u32);
    let mut out = Vec::new();
    for &(name, side, css) in WP_FIELD_SPLIT {
        let Some(pos) = basis.iter().position(|b| b == name) else {
            continue;
        };
        let Ok(pos) = u8::try_from(pos) else { continue };
        if !mask.has(pos) {
            continue;
        }
        let row = match side {
            Side::Left => {
                left += 1;
                left - 1
            }
            Side::Right => {
                right += 1;
                right - 1
            }
            Side::Full => {
                let r = left.max(right);
                left = r + 1;
                right = r + 1;
                r
            }
        };
        out.push(PlacedField {
            pos,
            name,
            side,
            css,
            row,
        });
    }
    out
}

/// Scoped `<style>` placing each `[data-field-pos="N"]` in its grid
/// column/row. Layout is a renderer concern: the fieldview markup
/// stays one flat `<dl>`; this derives from `placed` only.
fn wp_split_css(placed: &[PlacedField]) -> String {
    let mut css = String::from(
        ".ogar-fieldview .fieldview-fields{display:grid;grid-template-columns:1fr 1fr;gap:.25rem 2rem}\
.ogar-fieldview .fieldview-field{display:flex;gap:.5rem}\
.ogar-fieldview .fieldview-label{font-weight:600;min-width:9rem}\
.ogar-fieldview .fieldview-label::after{content:\":\"}\
.ogar-fieldview .fieldview-value{margin:0;white-space:pre-wrap}\n",
    );
    for p in placed {
        let col = match p.side {
            Side::Left => "1",
            Side::Right => "2",
            Side::Full => "1 / -1",
        };
        css.push_str(&format!(
            "/* .attribute.{} */.ogar-fieldview .fieldview-field[data-field-pos=\"{}\"]{{grid-column:{col};grid-row:{}}}\n",
            p.css, p.pos, p.row
        ));
    }
    css.push_str(
        "@media (max-width:640px){.ogar-fieldview .fieldview-fields{grid-template-columns:1fr}\
.ogar-fieldview .fieldview-field{grid-column:1 !important;grid-row:auto !important}}\n",
    );
    css
}

/// Render the work-package detail fragment (pure — no DB access), given
/// the row plus the already-resolved display names for its family-edge
/// fields (status/project/type/priority/author/assignee). Kept separate
/// from the async handler so it's testable without a live DB pool
/// (mirrors [`render_board`]'s split).
///
/// Renders through OGAR's addressed field view
/// ([`ogar_render_askama::render_field_view`]): one section, one key,
/// every field at its basis position. The Redmine two-column ergonomics
/// come from [`WP_FIELD_SPLIT`] + a scoped grid `<style>`; the record's
/// own link and the project link (which a fieldview cannot carry — it
/// has no `|safe` content) sit in a context line above it.
fn render_wp_detail(
    wp: &op_db::work_packages::WorkPackageRow,
    status_name: &str,
    project_name: &str,
    type_name: &str,
    priority_name: &str,
    author_name: &str,
    assignee_name: &str,
) -> String {
    let class = project_work_item();
    let basis = wp_basis();
    let detail = skin(&basis, WP_DETAIL_ORDER);
    let placed = wp_split_layout(&basis, &detail.mask);

    let dash = || "—".to_string();
    let value_for = |name: &str| -> String {
        match name {
            "status" => status_name.to_string(),
            "project" => project_name.to_string(),
            "type" => type_name.to_string(),
            "priority" => priority_name.to_string(),
            "author" => author_name.to_string(),
            "assignee" => assignee_name.to_string(),
            "start_date" => wp.start_date.map(|d| d.to_string()).unwrap_or_else(dash),
            "due_date" => wp.due_date.map(|d| d.to_string()).unwrap_or_else(dash),
            "estimated_hours" => wp
                .estimated_hours
                .map(|h| format!("{h:.2}"))
                .unwrap_or_else(dash),
            "done_ratio" => format!("{}%", wp.done_ratio.clamp(0, 100)),
            "description" => wp.description.clone().unwrap_or_else(dash),
            _ => dash(),
        }
    };

    let concept = class.canonical_concept.clone().unwrap_or_default();
    let class_id = canonical_concept_id(&concept).unwrap_or(0);

    let fields: Vec<FieldView> = placed
        .iter()
        .map(|p| FieldView {
            position: p.pos,
            label: caption_for(p.name).to_string(),
            predicate: format!("{concept}:{}", p.name),
            value: value_for(p.name),
        })
        .collect();

    // INTERIM node key: class id (8 hex) ++ work-package id (24 hex) —
    // deterministic and stable, but NOT the canonical OGAR GUID mint
    // (op-nexgen has no `NodeGuid` minter yet). Replace when it does.
    let key_hex = format!("{:08x}{:024x}", class_id, wp.id as u64);

    // Title is raw: `render_field_view` escapes every interpolation.
    let title = wp.subject.as_str();
    let view = render_field_view(class_id, &concept, &key_hex, title, &fields, &[])
        .unwrap_or_else(|e| format!("<pre>render error: {e}</pre>"));

    let wp_href = format!("/work_packages/{}", wp.id);
    let project_href = nav_href(&class, "project", wp.project_id)
        .unwrap_or_else(|| format!("/projects/{}", wp.project_id));
    // The family edges whose targets have a page link from the context line
    // too (the fieldview cannot carry links); the hrefs come from
    // `nav::route_for`, so a target without a page stays unlinked.
    let mut related = String::new();
    for (role, id, name) in [
        ("status", Some(wp.status_id), status_name),
        ("type", Some(wp.type_id), type_name),
        ("priority", wp.priority_id, priority_name),
        ("author", Some(wp.author_id), author_name),
        ("assignee", wp.assigned_to_id, assignee_name),
    ] {
        if let Some(href) = id.and_then(|id| nav_href(&class, role, id)) {
            related.push_str(&format!(
                " · <a href=\"{href}\" data-role=\"{role}\">{}</a>",
                esc(name)
            ));
        }
    }
    let context = format!(
        "<p class=\"wp-context\"><a href=\"{wp_href}\">#{}</a> · <a href=\"{project_href}\">{}</a>{related}</p>",
        wp.id,
        esc(project_name),
    );

    format!(
        "{context}<style>{}</style>{view}{}",
        wp_split_css(&placed),
        has_many_links(&class)
    )
}

/// Links to the list pages of `class`'s `has_many` targets that have a
/// desk-backed list (journals, relations, time entries, members), with
/// hrefs from `nav::route_for`. Empty when none has a page.
fn has_many_links(class: &Class) -> String {
    let links: Vec<String> = nav::nav_edges(class)
        .into_iter()
        .filter(|e| e.has_many)
        .filter_map(|e| {
            let view = desk_views::VIEWS
                .iter()
                .find(|v| v.concept == e.target_concept)?;
            let route = e.route?;
            Some(format!(
                "<a href=\"{route}\" data-role=\"{}\">{}</a>",
                esc(&e.role),
                esc(view.title)
            ))
        })
        .collect();
    if links.is_empty() {
        String::new()
    } else {
        format!("<p class=\"related\">{}</p>", links.join(" · "))
    }
}

// ── Work package edit ────────────────────────────────────────────────

/// GET `/work_packages/:id/edit` — the render-bake `HtmlForm` edit page,
/// pre-filled from the record. `<select>` options are sourced from the
/// same family-edge lookup tables [`work_package_detail`] resolves names
/// from, but kept as `(id, label)` pairs here instead of collapsing to a
/// single resolved string.
///
/// Only someone who may edit the work package gets the form (403 otherwise);
/// the form carries a CSRF token bound to this browser and actor.
pub async fn work_package_edit_form(
    Path(id): Path<i64>,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
) -> Response {
    let Some(pool) = state.db.clone() else {
        return not_connected_page("Edit work package", "this page").into_response();
    };
    let who = who.map(|Extension(w)| w);
    let ctx = WriteCtx::from_request(who.as_ref(), &headers);
    edit_form_core(&PgWpStore { pool }, id, &ctx).await
}

/// Request-derived inputs of a guarded write: the signed-in identity, the request headers (for
/// the CSRF cookie), and the process-level policy (anonymous opt-in, CSRF secret, cookie flags).
struct WriteCtx<'a> {
    who: Option<&'a Who>,
    headers: &'a HeaderMap,
    allow_anonymous: bool,
    secret: &'a [u8],
    secure_cookie: bool,
}

impl<'a> WriteCtx<'a> {
    fn from_request(who: Option<&'a Who>, headers: &'a HeaderMap) -> Self {
        WriteCtx {
            who,
            headers,
            allow_anonymous: crate::env_flag("OP_ALLOW_ANONYMOUS"),
            secret: write_guard::secret(),
            secure_cookie: write_guard::deploy_is_https(),
        }
    }

    /// Does the submitted form carry a token issued to this browser for this actor?
    fn csrf_ok(&self, form: &HashMap<String, String>) -> bool {
        write_guard::token_valid(
            self.secret,
            write_guard::cookie_from_headers(self.headers).as_deref(),
            form.get(CSRF_FIELD).map(String::as_str),
            &actor_key(self.who),
        )
    }
}

/// A plain status page (the body text is escaped).
fn status_page(status: StatusCode, title: &str, message: &str) -> Response {
    (
        status,
        Html(page_shell(
            title,
            &format!("<main><p class=\"empty\">{}</p></main>", esc(message)),
        )),
    )
        .into_response()
}

fn forbidden(message: &str) -> Response {
    status_page(StatusCode::FORBIDDEN, "Forbidden", message)
}

/// The 403 for a caller who may not do what the page offers. English keeps the port's
/// sentence (`legacy_en`); German is OpenProject's own refusal text
/// (`notice_not_authorized`, what `render_403` shows).
fn not_authorized(legacy_en: &'static str) -> Response {
    forbidden(i18n::tl("notice_not_authorized", legacy_en))
}

/// The 403 for a signed-out caller who needs to sign in. English keeps the port's sentence;
/// German is OpenProject's `label_please_login`.
fn sign_in_required(legacy_en: &'static str) -> Response {
    forbidden(i18n::tl("label_please_login", legacy_en))
}

/// Log a store failure and answer 500 without echoing the database error to the page.
fn internal_error(e: impl std::fmt::Display) -> Response {
    tracing::error!("write path: store error: {e}");
    // German is OpenProject's `notice_internal_server_error`, which names the application.
    let message = i18n::interp(
        i18n::tl(
            "notice_internal_server_error",
            "Something went wrong on the server.",
        ),
        &[("app_title", "OpenProject")],
    );
    status_page(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Internal error",
        &message,
    )
}

/// Turn a repository lookup into the record or the right error page: `Ok(None)` is 404,
/// `Err(_)` is 500. (A database failure must never read as "not found".)
#[expect(
    clippy::result_large_err,
    reason = "the Err is the ready-to-send error page, returned straight to the handler"
)]
fn lookup<T, E: std::fmt::Display>(
    r: Result<Option<T>, E>,
    what: &str,
    id: i64,
) -> Result<T, Response> {
    match r {
        Ok(Some(v)) => Ok(v),
        Ok(None) => Err(status_page(
            StatusCode::NOT_FOUND,
            &not_found_title(match what {
                "Project" => i18n::t("label_project"),
                "Work package" => i18n::t("label_work_package"),
                other => other,
            }),
            &format!("{what} #{id} not found."),
        )),
        Err(e) => Err(internal_error(e)),
    }
}

/// OpenProject's flash for a page that does not exist (`notice_file_not_found`,
/// `config/locales/en.yml:5646`), shown when a work package id names nothing.
fn notice_file_not_found() -> &'static str {
    i18n::t("notice_file_not_found")
}

/// `Work package not found` (`label_work_package` + `label_not_found`).
fn not_found_title(what: &str) -> String {
    format!("{what} {}", i18n::t("label_not_found"))
}

/// The 404 page for a work package id that names nothing.
fn work_package_not_found() -> Response {
    status_page(
        StatusCode::NOT_FOUND,
        &not_found_title(i18n::t("label_work_package")),
        notice_file_not_found(),
    )
}

/// [`lookup`] for a work package: `Ok(None)` is the 404 page above, `Err(_)` is 500. Shared by the
/// detail page and its tabs so an unknown id answers the same way everywhere.
#[expect(
    clippy::result_large_err,
    reason = "the Err is the ready-to-send error page, returned straight to the handler"
)]
fn lookup_wp<T, E: std::fmt::Display>(r: Result<Option<T>, E>) -> Result<T, Response> {
    match r {
        Ok(Some(v)) => Ok(v),
        Ok(None) => Err(work_package_not_found()),
        Err(e) => Err(internal_error(e)),
    }
}

/// The answer to a signed-out edit attempt, for work packages and projects alike.
const SIGN_IN_TO_EDIT: &str =
    "Editing needs a signed-in user. Sign in, or ask the administrator to configure sign-in.";

/// The page answer to a work-package mutation the boundary refused or could not perform.
///
/// Authorization is decided by `op_services::work_packages::mutation` (the same decision the JSON
/// API makes): an anonymous or unauthorized caller is 403 here, an unknown record 404, a store
/// fault 500 without the database error echoed. Nothing else reaches a page from the boundary.
fn mutation_error_page(e: MutationError) -> Response {
    match e {
        MutationError::Unauthenticated => sign_in_required(SIGN_IN_TO_EDIT),
        MutationError::Forbidden => {
            not_authorized("You are not allowed to edit this work package.")
        }
        MutationError::NotFound => work_package_not_found(),
        MutationError::Invalid(v) => internal_error(format!("{v:?}")),
        MutationError::Unresolved(m) | MutationError::Conflict(m) | MutationError::Store(m) => {
            internal_error(m)
        }
    }
}

/// Core of [`work_package_edit_form`], generic over the store so it is testable without a DB.
async fn edit_form_core<S: WpStore>(store: &S, id: i64, ctx: &WriteCtx<'_>) -> Response {
    let caller = write_guard::caller_of(ctx.who, ctx.allow_anonymous);
    let wp = match mutation::authorize_update(&PageStore(store), &caller, id).await {
        Ok(ticket) => ticket.existing().clone(),
        Err(e) => return mutation_error_page(e),
    };

    let EditOptions {
        statuses,
        types,
        priorities,
        users,
    } = store.edit_options().await;

    // Reuse the browser's CSRF cookie when it has one; otherwise issue one with this response.
    let existing = write_guard::cookie_from_headers(ctx.headers);
    let (cookie, fresh) = match existing {
        Some(c) => (c, false),
        None => (write_guard::new_cookie_value(), true),
    };
    let token = write_guard::token_for(ctx.secret, &cookie, &actor_key(ctx.who));

    let fragment = render_wp_edit(&wp, &statuses, &types, &priorities, &users, &token);
    let mut resp = Html(page_shell_at(
        "/",
        &wp_edit_title(id),
        &format!("{}<main>{fragment}</main>", breadcrumb()),
    ))
    .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if fresh {
        if let Ok(v) =
            HeaderValue::from_str(&write_guard::set_cookie_value(&cookie, ctx.secure_cookie))
        {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    resp
}

/// Render the work-package edit form fragment (pure — no DB access),
/// given the row plus the family-edge lookup tables (status/type/
/// priority/user) it renders as `<select>` options. Kept separate from
/// the async handler so it's testable without a live DB pool (mirrors
/// [`render_wp_detail`]).
///
/// `status_id`/`type_id` are required `<select>`s (the row always has a
/// valid FK); `priority_id`/`assigned_to_id` are optional `<select>`s —
/// left `required: false` so `dispatch/input/select.askama` (OGAR
/// `templates/dispatch/input/select.askama:3-5`) auto-emits the blank
/// `<option value="">—</option>` itself; a hand-added blank option here
/// would double it up.
fn render_wp_edit(
    wp: &op_db::work_packages::WorkPackageRow,
    statuses: &[StatusRow],
    types: &[TypeRow],
    priorities: &[PriorityRow],
    users: &[UserRow],
    csrf_token: &str,
) -> String {
    let class = project_work_item();
    let basis = wp_basis();
    let form = skin(&basis, WP_FORM_ORDER);
    // `columns_for` sets `subject`/`description` to Sortable/Block —
    // both irrelevant to a form's `RenderColumn` (form dispatch reads
    // `name`/`caption`, not `sortable`/`block`), so they're harmless
    // here; kept identical to the list/detail skins for one shared
    // helper rather than a second near-duplicate.
    let columns: Vec<RenderColumn> = columns_for(&basis, &form.mask, form.order, &class);

    let status_options: Vec<SelectOptionOwned> = statuses
        .iter()
        .map(|s| SelectOptionOwned {
            value: s.id.to_string(),
            label: s.name.clone(),
        })
        .collect();
    let type_options: Vec<SelectOptionOwned> = types
        .iter()
        .map(|t| SelectOptionOwned {
            value: t.id.to_string(),
            label: t.name.clone(),
        })
        .collect();
    let priority_options: Vec<SelectOptionOwned> = priorities
        .iter()
        .map(|p| SelectOptionOwned {
            value: p.id.to_string(),
            label: p.name.clone(),
        })
        .collect();
    let assignee_options: Vec<SelectOptionOwned> = users
        .iter()
        .map(|u| SelectOptionOwned {
            value: u.id.to_string(),
            label: u.full_name(),
        })
        .collect();

    let action = format!("/work_packages/{}/edit", wp.id);
    let legend = wp_edit_title(wp.id);
    let cancel_href = format!("/work_packages/{}", wp.id);
    let priority_value = wp.priority_id.map(|id| id.to_string()).unwrap_or_default();
    let assignee_value = wp
        .assigned_to_id
        .map(|id| id.to_string())
        .unwrap_or_default();
    let start_date = wp.start_date.map(|d| d.to_string()).unwrap_or_default();
    let due_date = wp.due_date.map(|d| d.to_string()).unwrap_or_default();
    let estimated_hours = wp
        .estimated_hours
        .map(|h| h.to_string())
        .unwrap_or_default();
    let description = wp.description.clone().unwrap_or_default();

    let fields: Vec<FormFieldSource<'_>> = vec![
        FormFieldSource {
            column: &columns[0],
            css_classes: "",
            hint: "",
            data: InputData::Text {
                value: wp.subject.clone(),
                required: true,
                placeholder: String::new(),
            },
        },
        FormFieldSource {
            column: &columns[1],
            css_classes: "",
            hint: "",
            data: InputData::Select {
                value: wp.status_id.to_string(),
                required: true,
                options: status_options,
            },
        },
        FormFieldSource {
            column: &columns[2],
            css_classes: "",
            hint: "",
            data: InputData::Select {
                value: wp.type_id.to_string(),
                required: true,
                options: type_options,
            },
        },
        FormFieldSource {
            column: &columns[3],
            css_classes: "",
            hint: "",
            data: InputData::Select {
                value: priority_value,
                required: false,
                options: priority_options,
            },
        },
        FormFieldSource {
            column: &columns[4],
            css_classes: "",
            hint: "",
            data: InputData::Select {
                value: assignee_value,
                required: false,
                options: assignee_options,
            },
        },
        FormFieldSource {
            column: &columns[5],
            css_classes: "",
            hint: "",
            data: InputData::Date {
                value: start_date,
                required: false,
            },
        },
        FormFieldSource {
            column: &columns[6],
            css_classes: "",
            hint: "",
            data: InputData::Date {
                value: due_date,
                required: false,
            },
        },
        FormFieldSource {
            column: &columns[7],
            css_classes: "",
            hint: "",
            data: InputData::Number {
                value: estimated_hours,
                required: false,
                step: "0.01".to_string(),
            },
        },
        FormFieldSource {
            column: &columns[8],
            css_classes: "",
            hint: "",
            data: InputData::Range {
                value: wp.done_ratio.clamp(0, 100).to_string(),
                min: 0,
                max: 100,
                step: 5,
                suffix: "%".to_string(),
            },
        },
        FormFieldSource {
            column: &columns[9],
            css_classes: "",
            hint: "",
            data: InputData::TextArea {
                value: description,
                rows: 6,
                required: false,
                placeholder: String::new(),
            },
        },
        FormFieldSource {
            column: &columns[10],
            css_classes: "",
            hint: "",
            data: InputData::Hidden {
                value: wp.lock_version.to_string(),
            },
        },
    ];

    let src = FormSource {
        method: "post",
        action: &action,
        // Signed double-submit token (see `write_guard`): the POST handler
        // rejects a missing or wrong `authenticity_token` with 403. An empty
        // token would make the form emit no field at all, so callers always
        // pass a real one.
        csrf_token,
        record_id: Some(wp.id as u64),
        legend: &legend,
        submit_label: i18n::t("button_save"),
        cancel_label: i18n::t("button_cancel"),
        cancel_href: &cancel_href,
        fields,
    };

    let concept = class.canonical_concept.clone().unwrap_or_default();
    let class_id = canonical_concept_id(&concept).unwrap_or(0);

    render_form(class_id, &concept, &src)
        .unwrap_or_else(|e| format!("<pre>render error: {e}</pre>"))
}

/// POST `/work_packages/:id/edit` — apply the submitted edit form and
/// redirect back to the detail page. `existing` is re-fetched (rather
/// than trusted from the form) both to 404 cleanly on a deleted record
/// and to supply [`parse_wp_update`] with the family-edge fields the
/// edit form doesn't surface.
///
/// Guards, in order, each answering before anything is written: missing
/// record 404 / lookup failure 500, not allowed to edit 403, bad CSRF token
/// 403, malformed field 422.
pub async fn work_package_update(
    Path(id): Path<i64>,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let Some(pool) = state.db.clone() else {
        return not_connected_page("Update work package", "this action").into_response();
    };
    let who = who.map(|Extension(w)| w);
    let ctx = WriteCtx::from_request(who.as_ref(), &headers);
    update_core(&PgWpStore { pool }, id, &ctx, &form).await
}

/// Core of [`work_package_update`], generic over the store so every guard is testable without a
/// DB. `store.update_unit_of_work` is reached only after all of them pass.
async fn update_core<S: WpStore>(
    store: &S,
    id: i64,
    ctx: &WriteCtx<'_>,
    form: &HashMap<String, String>,
) -> Response {
    // Authorization first, through the boundary the JSON API uses; the write is reachable only
    // through the ticket it returns, and only after CSRF and parsing pass.
    let caller = write_guard::caller_of(ctx.who, ctx.allow_anonymous);
    let page_store = PageStore(store);
    let ticket = match mutation::authorize_update(&page_store, &caller, id).await {
        Ok(ticket) => ticket,
        Err(e) => return mutation_error_page(e),
    };
    if !ctx.csrf_ok(form) {
        return forbidden("Missing or invalid form token. Reload the edit page and try again.");
    }
    let dto = match parse_wp_update(form, ticket.existing()) {
        Ok(dto) => dto,
        Err(e) => return unprocessable(id, &e),
    };

    match ticket.commit(&page_store, dto).await {
        Ok(_) => Redirect::to(&format!("/work_packages/{id}")).into_response(),
        Err(e) => mutation_error_page(e),
    }
}

/// A submitted field that is present but unreadable.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FieldError {
    /// The form key, e.g. `start_date`.
    field: &'static str,
    /// What was submitted.
    value: String,
    /// What the field accepts, in words.
    expected: &'static str,
}

/// HTTP 422 naming the offending field; nothing was saved.
fn unprocessable(id: i64, e: &FieldError) -> Response {
    let body = format!(
        "<main><p class=\"empty\">Could not save: <strong>{caption}</strong> (<code>{field}</code>) \
is not valid. Expected {expected}; got “{value}”. No changes were saved.</p>\
<p><a href=\"/work_packages/{id}/edit\">← Back to the form</a></p></main>",
        caption = esc(caption_for(e.field)),
        field = esc(e.field),
        expected = esc(e.expected),
        value = esc(&e.value),
    );
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Html(page_shell("Invalid work package field", &body)),
    )
        .into_response()
}

/// Read one optional form field. Blank (or absent) is `Ok(None)`; a non-blank value that `p`
/// cannot read is an error naming the field — never silently `None`.
fn parse_field<T>(
    form: &HashMap<String, String>,
    key: &'static str,
    expected: &'static str,
    p: fn(&str) -> Option<T>,
) -> Result<Option<T>, FieldError> {
    match form.get(key).map(|s| s.trim()).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(raw) => p(raw).map(Some).ok_or_else(|| FieldError {
            field: key,
            value: raw.to_string(),
            expected,
        }),
    }
}

/// Parse a submitted work-package edit form into an
/// [`UpdateWorkPackageDto`] (pure — no DB access). `existing` supplies
/// the family-edge fields the edit form does NOT surface
/// (`responsible_id` / `parent_id` / `version_id` / `category_id`):
/// unlike `subject`/`status_id`/`type_id`/`priority_id`/`done_ratio`,
/// `WorkPackageRepository::update`'s `UPDATE` does **not** `COALESCE`
/// those four columns (op-db `work_packages.rs::update`, roughly
/// lines 339-391 — `assigned_to_id`/`responsible_id`/`start_date`/
/// `due_date`/`estimated_hours`/`parent_id`/`version_id`/`category_id`
/// are bound straight into the `SET` list), so a bare `None` in the DTO
/// would silently NULL them out on every save. Carrying the current
/// value forward for the ones this form doesn't expose avoids that;
/// `assigned_to_id`/`start_date`/`due_date`/`estimated_hours` (which
/// ARE on the form) intentionally pass their parsed `Option` straight
/// through, since an empty field there is meant to clear the value.
fn parse_wp_update(
    form: &HashMap<String, String>,
    existing: &op_db::work_packages::WorkPackageRow,
) -> Result<UpdateWorkPackageDto, FieldError> {
    let non_empty = |k: &str| form.get(k).map(|s| s.trim()).filter(|s| !s.is_empty());
    let int: fn(&str) -> Option<i64> = |s| s.parse().ok();
    let date: fn(&str) -> Option<chrono::NaiveDate> =
        |s| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok();

    let subject = non_empty("subject").map(str::to_string);
    let description = non_empty("description").map(str::to_string);
    let type_id = parse_field(form, "type_id", "a whole number", int)?;
    let status_id = parse_field(form, "status_id", "a whole number", int)?;
    let priority_id = parse_field(form, "priority_id", "a whole number", int)?;
    let assigned_to_id = parse_field(form, "assigned_to_id", "a whole number", int)?;
    let start_date = parse_field(form, "start_date", "a date as YYYY-MM-DD", date)?;
    let due_date = parse_field(form, "due_date", "a date as YYYY-MM-DD", date)?;
    let estimated_hours = parse_field(form, "estimated_hours", "a number", |s| {
        s.parse::<f64>().ok().filter(|h| h.is_finite())
    })?;
    let done_ratio = parse_field(form, "done_ratio", "a whole number", |s| {
        s.parse::<i32>().ok()
    })?;
    let lock_version = parse_field(form, "lock_version", "a whole number", |s| {
        s.parse::<i32>().ok()
    })?
    .unwrap_or(existing.lock_version);

    Ok(UpdateWorkPackageDto {
        subject,
        description,
        type_id,
        status_id,
        priority_id,
        assigned_to_id,
        responsible_id: existing.responsible_id,
        start_date,
        due_date,
        estimated_hours,
        done_ratio,
        parent_id: existing.parent_id,
        version_id: existing.version_id,
        category_id: existing.category_id,
        lock_version,
    })
}

// ── Work package create ──────────────────────────────────────────────

/// GET `/work_packages/new` — the new-work-package form. With `?project_id=`
/// the project is fixed (hidden field); without it the form offers the active
/// projects. Only a signed-in person gets the form, and with a fixed project
/// only one who may add work packages there: the same checks
/// [`work_package_create`] runs, so the form never leads to a refusal.
pub async fn work_package_new_form(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
) -> Response {
    let Some(pool) = state.db.clone() else {
        return not_connected_page(i18n::t("label_work_package_new"), "this page").into_response();
    };
    let who = who.map(|Extension(w)| w);
    let ctx = WriteCtx::from_request(who.as_ref(), &headers);
    // Every active project, page by page: a select that stopped at one page would hide the rest.
    let repo = ProjectRepository::new(pool.clone());
    let mut projects = Vec::new();
    loop {
        const PAGE: i64 = 500;
        let page = match repo
            .find_active(op_db::repository::Pagination::new(
                PAGE,
                projects.len() as i64,
            ))
            .await
        {
            Ok(p) => p,
            Err(e) => return internal_error(e),
        };
        let got = page.items.len();
        projects.extend(page.items);
        if got < PAGE as usize || projects.len() as i64 >= page.total {
            break;
        }
    }
    new_form_core(&PgWpStore { pool }, &ctx, &query, &projects).await
}

/// Core of [`work_package_new_form`], generic over the store.
async fn new_form_core<S: WpStore>(
    store: &S,
    ctx: &WriteCtx<'_>,
    query: &HashMap<String, String>,
    projects: &[ProjectRow],
) -> Response {
    let caller = write_guard::caller_of(ctx.who, ctx.allow_anonymous);
    if !matches!(caller, mutation::Caller::Actor { .. }) {
        return sign_in_required(SIGN_IN_TO_EDIT);
    }
    // `?parent_id=` opens the form for a child (`po:full_work_package_create.rb:55-56`): the
    // project is the parent's and the parent travels as a hidden field. The dates are NOT
    // prefilled: see `render_wp_new`.
    let parent = match query
        .get("parent_id")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        None => None,
        Some(raw) => {
            let Ok(parent_id) = raw.parse::<i64>() else {
                return work_package_not_found();
            };
            // A parent the caller may not view answers like one that does not exist, so the
            // form does not leak it; a milestone cannot have children.
            // NOTE: parent validation belongs in op-services and moves there with the next
            // Charon batch.
            match check_parent(&PageStore(store), &caller, ParentUse::Form, parent_id).await {
                Ok(row) => Some(ParentPrefill {
                    id: row.id,
                    project_id: row.project_id,
                    subject: row.subject,
                }),
                Err(ParentRefusal::Missing | ParentRefusal::Hidden) => {
                    return work_package_not_found()
                }
                Err(ParentRefusal::Store(e)) => return internal_error(e),
                Err(refusal) => {
                    return status_page(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "Parent refused",
                        &refusal.message(),
                    )
                }
            }
        }
    };
    let fixed = match query
        .get("project_id")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        None => None,
        Some(raw) => match raw.parse::<i64>() {
            Ok(id) => Some(id),
            Err(_) => {
                return status_page(
                    StatusCode::NOT_FOUND,
                    &not_found_title(i18n::t("label_project")),
                    "No project has that id.",
                );
            }
        },
    };
    // A child is created in its parent's project, whatever `project_id` says.
    let fixed = parent.as_ref().map(|p| p.project_id).or(fixed);
    if let Some(project_id) = fixed {
        // Unknown, archived and foreign projects all answer the same 403, as `create` does.
        let page_store = PageStore(store);
        let allowed = match (
            mutation::MutationStore::project_active(&page_store, project_id).await,
            mutation::MutationStore::principal(&page_store, &caller, project_id).await,
        ) {
            (Ok(active), Ok(principal)) => write_guard::may(&principal, active, ADD_WORK_PACKAGES),
            (Err(e), _) | (_, Err(e)) => return internal_error(format!("{e:?}")),
        };
        if !allowed {
            return not_authorized(NOT_ALLOWED_TO_ADD);
        }
    }

    let options = store.edit_options().await;
    let (cookie, fresh) = match write_guard::cookie_from_headers(ctx.headers) {
        Some(c) => (c, false),
        None => (write_guard::new_cookie_value(), true),
    };
    let token = write_guard::token_for(ctx.secret, &cookie, &actor_key(ctx.who));
    let fragment = render_wp_new(fixed, parent.as_ref(), projects, &options, &token, None);
    let parent_line = parent.as_ref().map_or_else(String::new, |p| {
        format!(
            "<p class=\"parent-breadcrumb\">Parent: <a href=\"/work_packages/{id}\">#{id} {subject}</a></p>",
            id = p.id,
            subject = esc(&p.subject),
        )
    });
    let mut resp = Html(page_shell_at(
        "/",
        i18n::t("label_work_package_new"),
        &format!("{}<main>{parent_line}{fragment}</main>", breadcrumb()),
    ))
    .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if fresh {
        if let Ok(v) =
            HeaderValue::from_str(&write_guard::set_cookie_value(&cookie, ctx.secure_cookie))
        {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    resp
}

// ── Work package duplicate ───────────────────────────────────────────

/// The permission OpenProject's route map gives the `copy` page
/// (`config/initializers/permissions.rb:339-347`, `work_packages: %i[copy]`).
const COPY_WORK_PACKAGES: &str = "copy_work_packages";

/// The permission the relation API asks for when the copy is related to its original:
/// `POST /api/v3/work_packages/:id/relations`, what the browser calls after the copy is saved
/// (`wp-copy.controller.ts:55-61`, `wp-relations.service.ts:185-204`).
const MANAGE_WORK_PACKAGE_RELATIONS: &str = "manage_work_package_relations";

/// What the create contract asks to write a version (the generated admission table:
/// `target_versions` needs `assign_versions`; `parent` needs `manage_subtasks`, below).
const ASSIGN_VERSIONS: &str = "assign_versions";

const NOT_ALLOWED_TO_COPY: &str = "You are not allowed to duplicate this work package.";

/// Why a duplicate of a work package is refused.
enum CopyRefusal {
    SignedOut,
    NotFound,
    Forbidden,
    Store(String),
}

/// The one decision behind the Duplicate link, the copy form and the create that carries a
/// `copied_from`.
///
/// OpenProject opens the page `GET /work_packages/:id/copy` after a global authorization,
/// `do_authorize(..., global: true)`: `copy_work_packages` in *any* project (or on any shared
/// work package) is enough (`work_packages_controller.rb:51,124-131`,
/// `accounts/authorization.rb:83-87`, `permissions.rb:339-347`). The page then loads the
/// original through the API as the caller and saves the copy through the create form, so
/// reading the original needs `view_work_packages` and saving needs `add_work_packages`, both
/// in the original's project (the project the copy is saved in). The port asks for exactly
/// those three, in that order:
///
/// 1. signed in (the demo posture `allow_anonymous` does not count, see the sign-in guard);
/// 2. `view_work_packages` in the original's project, or the same 404 as for an id that names
///    nothing, so the answer is not an existence oracle;
/// 3. `add_work_packages` in the original's project, else 403;
/// 4. `copy_work_packages` through a membership in any active project, else 403.
///
/// OpenProject shows the toolbar link on `add_work_packages` alone
/// (`work_package_representer.rb:110-120`) and lets the page refuse; the port shows it only
/// where the page opens (`docs/decisions/0005-duplicate-follows-the-page-permission.md`).
async fn authorize_copy<M: mutation::MutationStore + GrantStore>(
    store: &M,
    caller: &mutation::Caller,
    id: i64,
) -> Result<op_db::work_packages::WorkPackageRow, CopyRefusal> {
    let fault = |e: String| CopyRefusal::Store(e);
    if !matches!(caller, mutation::Caller::Actor { .. }) {
        return Err(CopyRefusal::SignedOut);
    }
    let original = store
        .find_wp(id)
        .await
        .map_err(|e| fault(format!("{e:?}")))?
        .ok_or(CopyRefusal::NotFound)?;
    let active = store
        .project_active(original.project_id)
        .await
        .map_err(|e| fault(format!("{e:?}")))?;
    let principal = store
        .principal(caller, original.project_id)
        .await
        .map_err(|e| fault(format!("{e:?}")))?;
    // A work package the caller may not view, in an archived project or not, answers as one
    // that does not exist.
    if !write_guard::may(&principal, active, VIEW_WORK_PACKAGES) {
        return Err(CopyRefusal::NotFound);
    }
    if !write_guard::may(&principal, active, ADD_WORK_PACKAGES) {
        return Err(CopyRefusal::Forbidden);
    }
    let copy_anywhere = match store.grants_for(caller, COPY_WORK_PACKAGES).await {
        Ok(write_guard::AddGrants::Nobody) => false,
        Ok(write_guard::AddGrants::Admin) => true,
        Ok(write_guard::AddGrants::Projects(ids)) => !ids.is_empty(),
        Err(e) => return Err(fault(e.0)),
    };
    if copy_anywhere {
        Ok(original)
    } else {
        Err(CopyRefusal::Forbidden)
    }
}

fn copy_refusal_page(r: CopyRefusal) -> Response {
    match r {
        CopyRefusal::SignedOut => sign_in_required(SIGN_IN_TO_EDIT),
        CopyRefusal::Forbidden => not_authorized(NOT_ALLOWED_TO_COPY),
        CopyRefusal::NotFound => work_package_not_found(),
        CopyRefusal::Store(e) => internal_error(e),
    }
}

/// Whether the Duplicate link is offered for work package `id`: exactly when
/// [`copy_form_core`] opens the form. A store fault hides the link and is logged.
async fn wp_may_copy<S: WpStore>(
    store: &S,
    ctx: &WriteCtx<'_>,
    id: i64,
    context: &'static str,
) -> bool {
    let caller = write_guard::caller_of(ctx.who, ctx.allow_anonymous);
    match authorize_copy(&PageStore(store), &caller, id).await {
        Ok(_) => true,
        Err(CopyRefusal::Store(e)) => {
            tracing::warn!(work_package = id, context, error = %e, "copy permission not checked");
            false
        }
        Err(_) => false,
    }
}

/// GET `/work_packages/:id/copy` — the create form prefilled from work package `id`
/// (OpenProject `GET /work_packages/:id/copy`, `config/routes.rb:1391`). It posts to the
/// normal create with the original's id as `copied_from`.
pub async fn work_package_copy_form(
    Path(id): Path<i64>,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
) -> Response {
    let Some(pool) = state.db.clone() else {
        return not_connected_page("Duplicate work package", "this page").into_response();
    };
    let who = who.map(|Extension(w)| w);
    let ctx = WriteCtx::from_request(who.as_ref(), &headers);
    copy_form_core(&PgWpStore { pool }, id, &ctx).await
}

/// Core of [`work_package_copy_form`], generic over the store.
async fn copy_form_core<S: WpStore>(store: &S, id: i64, ctx: &WriteCtx<'_>) -> Response {
    let caller = write_guard::caller_of(ctx.who, ctx.allow_anonymous);
    let original = match authorize_copy(&PageStore(store), &caller, id).await {
        Ok(o) => o,
        Err(r) => return copy_refusal_page(r),
    };
    let options = store.edit_options().await;
    let (cookie, fresh) = match write_guard::cookie_from_headers(ctx.headers) {
        Some(c) => (c, false),
        None => (write_guard::new_cookie_value(), true),
    };
    let token = write_guard::token_for(ctx.secret, &cookie, &actor_key(ctx.who));
    let fragment = render_wp_new(
        Some(original.project_id),
        None,
        &[],
        &options,
        &token,
        Some(&original),
    );
    let mut resp = Html(page_shell_at(
        "/",
        &format!("Duplicate work package #{id}"),
        &format!("{}<main>{fragment}</main>", breadcrumb()),
    ))
    .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if fresh {
        if let Ok(v) =
            HeaderValue::from_str(&write_guard::set_cookie_value(&cookie, ctx.secure_cookie))
        {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    resp
}

/// What a duplicate asks of the store besides the create itself: the relation between copy and
/// original, and the lists the create contract checks the carried attributes against.
#[allow(async_fn_in_trait)]
trait CopyStore {
    async fn insert_relation(&self, dto: CreateRelationDto) -> Result<(), String>;
    /// The versions a work package of `project_id` may be given: open and shared with the
    /// project, scope by scope as `Version.shared_with` (`WorkPackage#assignable_versions`,
    /// `work_package/versions.rb:143-150`, `Project#assignable_versions`,
    /// `projects/versions.rb:67-76`; `VersionRepository::find_open_assignable_for_project`).
    async fn assignable_version_ids(&self, project_id: i64) -> Result<Vec<i64>, String>;
    /// The people who may be assigned work in `project_id` (`Principal.possible_assignee`), the
    /// list `assigned_to` and `responsible` are validated against.
    async fn assignable_user_ids(&self, project_id: i64) -> Result<Vec<i64>, String>;
    /// The project's own categories (`validate_category`, `base_contract.rb:386-392`).
    async fn category_ids(&self, project_id: i64) -> Result<Vec<i64>, String>;
}

impl CopyStore for PgMutationStore {
    async fn insert_relation(&self, dto: CreateRelationDto) -> Result<(), String> {
        RelationRepository::new(self.pool.clone())
            .create(dto)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    async fn assignable_version_ids(&self, project_id: i64) -> Result<Vec<i64>, String> {
        VersionRepository::new(self.pool.clone())
            .find_open_assignable_for_project(project_id)
            .await
            .map(|rows| rows.into_iter().map(|v| v.id).collect())
            .map_err(|e| e.to_string())
    }

    async fn assignable_user_ids(&self, project_id: i64) -> Result<Vec<i64>, String> {
        MemberRepository::new(self.pool.clone())
            .assignable_user_ids(project_id)
            .await
            .map_err(|e| e.to_string())
    }

    async fn category_ids(&self, project_id: i64) -> Result<Vec<i64>, String> {
        CategoryRepository::new(self.pool.clone())
            .find_all_by_project(project_id)
            .await
            .map(|rows| rows.into_iter().map(|c| c.id).collect())
            .map_err(|e| e.to_string())
    }
}

/// The attributes a duplicate starts with that its form has no field for: parent, version,
/// category and responsible, read from the original on the server.
///
/// OpenProject's Duplicate posts the original's whole `$source` to the create form
/// (`wp-create.service.ts:139-160`, `copyWorkPackage`), and the create contract then validates
/// each attribute for the new work package: the parent (`check_parent`: viewable, not a
/// milestone, same project, `manage_subtasks`), the version (`assign_versions`, and in
/// `assignable_versions`: open and shared with the project), the category (one of the
/// project's) and the responsible person (in `assignable_responsibles`,
/// `base_contract.rb:111-116`). Where the contract would answer with an error the browser shows
/// it on the form. The port has no form field to show it on, so it drops the attribute instead
/// and names it in the notice on the page the create redirects to: that is the divergence, a
/// copy that exists without the attribute where OpenProject refuses until the user clears it.
///
/// Returns the dropped attribute names. A fault reading a list is an `Err`, never a silent drop.
async fn carry_from_original<S: CreationStore + ParentStore + CopyStore>(
    store: &S,
    caller: &mutation::Caller,
    original: &op_db::work_packages::WorkPackageRow,
    params: &mut WorkPackageParams,
) -> Result<Vec<&'static str>, String> {
    let project = original.project_id;
    let principal = mutation::MutationStore::principal(store, caller, project)
        .await
        .map_err(|e| format!("{e:?}"))?;
    let mut dropped = Vec::new();
    // A parent posted by hand stays with the check the create runs on it.
    if let (None, Some(parent_id)) = (params.parent_id, original.parent_id) {
        let by = ParentUse::Create {
            child_project: Some(project),
        };
        match check_parent(store, caller, by, parent_id).await {
            Ok(_) => params.parent_id = Some(parent_id),
            Err(ParentRefusal::Store(e)) => return Err(e),
            Err(_) => dropped.push("parent"),
        }
    }
    if let Some(version_id) = original.version_id {
        let allowed = write_guard::may(&principal, true, ASSIGN_VERSIONS)
            && store
                .assignable_version_ids(project)
                .await?
                .contains(&version_id);
        if allowed {
            params.version_id = Some(version_id);
        } else {
            dropped.push("version");
        }
    }
    if let Some(category_id) = original.category_id {
        if store.category_ids(project).await?.contains(&category_id) {
            params.category_id = Some(category_id);
        } else {
            dropped.push("category");
        }
    }
    if let Some(responsible_id) = original.responsible_id {
        if store
            .assignable_user_ids(project)
            .await?
            .contains(&responsible_id)
        {
            params.responsible_id = Some(responsible_id);
        } else {
            dropped.push("responsible");
        }
    }
    Ok(dropped)
}

/// Relate the new copy to its original, as the browser does after a copy is saved:
/// `addCommonRelation(copy, 'relates', original)` (`wp-copy.controller.ts:55-61`) posts
/// `from = copy`, `to = original`, `type = relates` (`wp-relations.service.ts:185-204`). That
/// call is its own request and needs `manage_work_package_relations`; a person without it
/// still gets the copy, with no relation (the relation API refuses it). A failed insert is
/// logged and the copy stands, as it does when the browser's second request fails.
async fn relate_copy_to_original<S: CreationStore + CopyStore>(
    store: &S,
    caller: &mutation::Caller,
    copy: &op_db::work_packages::WorkPackageRow,
    original_id: i64,
) {
    // The relation request is made against the project as it is now: archiving it refuses the
    // relation, as it refuses any write (`write_guard::may`'s project-active flag).
    let project_active = match mutation::MutationStore::project_active(store, copy.project_id).await
    {
        Ok(active) => active,
        Err(e) => {
            tracing::warn!(copy = copy.id, error = ?e, "copy relation skipped: project state unreadable");
            return;
        }
    };
    let allowed = match store.principal(caller, copy.project_id).await {
        Ok(principal) => {
            write_guard::may(&principal, project_active, MANAGE_WORK_PACKAGE_RELATIONS)
        }
        Err(e) => {
            tracing::warn!(copy = copy.id, error = ?e, "copy relation permission not checked");
            false
        }
    };
    if !allowed {
        return;
    }
    let dto = CreateRelationDto {
        from_id: copy.id,
        to_id: original_id,
        relation_type: relation_type::RELATES.to_string(),
        lag: None,
        description: None,
    };
    if let Err(e) = store.insert_relation(dto).await {
        tracing::warn!(copy = copy.id, original = original_id, error = %e, "copy not related to its original");
    }
}

/// The answer when the caller may not add work packages in the chosen project.
const NOT_ALLOWED_TO_ADD: &str = "You are not allowed to add work packages in this project.";

fn select_options<T>(rows: &[T], f: impl Fn(&T) -> (i64, String)) -> Vec<SelectOptionOwned> {
    rows.iter()
        .map(|r| {
            let (id, label) = f(r);
            SelectOptionOwned {
                value: id.to_string(),
                label,
            }
        })
        .collect()
}

/// What the new form takes from the parent when it is opened with `?parent_id=`: the id, the
/// project and the subject shown. Not the dates (see `render_wp_new`).
struct ParentPrefill {
    id: i64,
    project_id: i64,
    subject: String,
}

/// Render the new-work-package form fragment (pure — no DB access).
fn render_wp_new(
    fixed_project: Option<i64>,
    parent: Option<&ParentPrefill>,
    projects: &[ProjectRow],
    options: &EditOptions,
    csrf_token: &str,
    copy_of: Option<&op_db::work_packages::WorkPackageRow>,
) -> String {
    let class = project_work_item();
    let basis = wp_basis();
    let form = skin(&basis, WP_NEW_ORDER);
    let columns: Vec<RenderColumn> = columns_for(&basis, &form.mask, form.order, &class);
    let project_col = RenderColumn::new(
        "project_id".to_string(),
        caption_for("project"),
        kind_for("project_id", &class),
    );
    let col = |name: &str| columns.iter().find(|c| c.name == name);

    let mut fields: Vec<FormFieldSource<'_>> = Vec::new();
    fields.push(FormFieldSource {
        column: &project_col,
        css_classes: "",
        hint: "",
        data: match fixed_project {
            Some(id) => InputData::Hidden {
                value: id.to_string(),
            },
            None => InputData::Select {
                value: String::new(),
                required: true,
                options: select_options(projects, |p| (p.id, p.name.clone())),
            },
        },
    });
    let parent_col = RenderColumn::new(
        "parent_id".to_string(),
        caption_for("parent"),
        kind_for("parent_id", &class),
    );
    if let Some(p) = parent {
        fields.push(FormFieldSource {
            column: &parent_col,
            css_classes: "",
            hint: "",
            data: InputData::Hidden {
                value: p.id.to_string(),
            },
        });
    }
    // The dates of a child form are deliberately blank, though OpenProject prefills the
    // parent's (`new_work_package_spec.rb:504-528`). The boundary (`default_dates_for_new`)
    // reads a blank field as "not submitted" and copies the parent's date back, so a prefilled
    // field the user clears would be restored: OpenProject keys on `attributes.has_key?`
    // (`set_attributes_service.rb:241,251`) and keeps the cleared date empty. Known divergence:
    // a child cannot be created with a blank date, because the boundary fills it from the
    // parent. The fix is in op-services and belongs in the next Charon batch; until then a
    // blank field gets the parent's date exactly as before.
    // The values a duplicate starts from; a plain new form starts blank.
    let first = |pick: fn(&op_db::work_packages::WorkPackageRow) -> Option<String>| {
        copy_of.and_then(pick).unwrap_or_default()
    };
    let text = |value: String, required| InputData::Text {
        value,
        required,
        placeholder: String::new(),
    };
    // The original's own value is always an option, even when the option list lacks it (a store
    // fault leaves the list empty, and the list is capped), so a duplicate does not silently
    // lose the type, status, priority or assignee it started from. The label is the bare id.
    let pick = |value: String, mut opts: Vec<SelectOptionOwned>, required| {
        if !value.is_empty() && !opts.iter().any(|o| o.value == value) {
            opts.push(SelectOptionOwned {
                label: format!("#{value}"),
                value: value.clone(),
            });
        }
        InputData::Select {
            value,
            required,
            options: opts,
        }
    };
    for name in WP_NEW_ORDER {
        let Some(column) = col(name) else { continue };
        let data = match *name {
            "subject" => text(first(|w| Some(w.subject.clone())), true),
            "type_id" => pick(
                first(|w| Some(w.type_id.to_string())),
                select_options(&options.types, |t| (t.id, t.name.clone())),
                false,
            ),
            "status_id" => pick(
                first(|w| Some(w.status_id.to_string())),
                select_options(&options.statuses, |s| (s.id, s.name.clone())),
                false,
            ),
            "priority_id" => pick(
                first(|w| w.priority_id.map(|v| v.to_string())),
                select_options(&options.priorities, |p| (p.id, p.name.clone())),
                false,
            ),
            "assigned_to_id" => pick(
                first(|w| w.assigned_to_id.map(|v| v.to_string())),
                select_options(&options.users, |u| (u.id, u.full_name())),
                false,
            ),
            "start_date" => InputData::Date {
                value: first(|w| w.start_date.map(|d| d.to_string())),
                required: false,
            },
            "due_date" => InputData::Date {
                value: first(|w| w.due_date.map(|d| d.to_string())),
                required: false,
            },
            "estimated_hours" => InputData::Number {
                value: first(|w| w.estimated_hours.map(|h| h.to_string())),
                required: false,
                step: "0.01".to_string(),
            },
            "description" => InputData::TextArea {
                value: first(|w| w.description.clone()),
                rows: 6,
                required: false,
                placeholder: String::new(),
            },
            _ => continue,
        };
        fields.push(FormFieldSource {
            column,
            css_classes: "",
            hint: "",
            data,
        });
    }

    // A duplicate posts to the normal create and says which work package it copies.
    let copied_col = RenderColumn::new(
        "copied_from".to_string(),
        caption_for("copied_from"),
        kind_for("copied_from", &class),
    );
    if let Some(original) = copy_of {
        fields.push(FormFieldSource {
            column: &copied_col,
            css_classes: "",
            hint: "",
            data: InputData::Hidden {
                value: original.id.to_string(),
            },
        });
    }
    let cancel_href = match (copy_of, fixed_project) {
        (Some(original), _) => format!("/work_packages/{}", original.id),
        (None, Some(id)) => format!("/projects/{id}"),
        (None, None) => "/".to_string(),
    };
    let legend = match copy_of {
        Some(original) => format!("Duplicate work package #{}", original.id),
        None => i18n::t("label_work_package_new").to_string(),
    };
    let src = FormSource {
        method: "post",
        action: "/work_packages",
        csrf_token,
        record_id: None,
        legend: &legend,
        submit_label: i18n::t("button_create"),
        cancel_label: i18n::t("button_cancel"),
        cancel_href: &cancel_href,
        fields,
    };
    let concept = class.canonical_concept.clone().unwrap_or_default();
    let class_id = canonical_concept_id(&concept).unwrap_or(0);
    render_form(class_id, &concept, &src)
        .unwrap_or_else(|e| format!("<pre>render error: {e}</pre>"))
}

/// POST `/work_packages` — create a work package through `mutation::create`
/// (the boundary the JSON API uses) and redirect to it.
///
/// Guards, in order, each answering before anything is written: not signed in
/// 403, bad CSRF token 403, malformed field 422; then the boundary decides
/// (no project / invalid attributes 422, not allowed in the project 403).
pub async fn work_package_create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let Some(pool) = state.db.clone() else {
        return not_connected_page(i18n::t("label_work_package_new"), "this action")
            .into_response();
    };
    let who = who.map(|Extension(w)| w);
    let ctx = WriteCtx::from_request(who.as_ref(), &headers);
    create_core(&PgMutationStore { pool }, &ctx, &form).await
}

/// Core of [`work_package_create`], generic over the store.
async fn create_core<S: CreationStore + ParentStore + CopyStore + GrantStore>(
    store: &S,
    ctx: &WriteCtx<'_>,
    form: &HashMap<String, String>,
) -> Response {
    let caller = write_guard::caller_of(ctx.who, ctx.allow_anonymous);
    if !matches!(caller, mutation::Caller::Actor { .. }) {
        return sign_in_required(SIGN_IN_TO_EDIT);
    }
    if !ctx.csrf_ok(form) {
        return forbidden("Missing or invalid form token. Reload the form and try again.");
    }
    let field_error = |e: FieldError| {
        create_unprocessable(
            form,
            &[format!(
                "{} ({}) is not valid. Expected {}; got “{}”.",
                caption_for(e.field),
                e.field,
                e.expected,
                e.value
            )],
        )
    };
    let mut params = match parse_wp_create(form) {
        Ok(p) => p,
        Err(e) => return field_error(e),
    };
    let copied_from = match parse_copied_from(form) {
        Ok(c) => c,
        Err(e) => return field_error(e),
    };
    // A duplicate is checked against the original before anything is written, by the decision
    // the link and the form use, and is created in the original's project.
    let original = match copied_from {
        None => None,
        Some(oid) => match authorize_copy(store, &caller, oid).await {
            Ok(o) => Some(o),
            Err(r) => return copy_refusal_page(r),
        },
    };
    let posted_parent = params.parent_id;
    let mut dropped = Vec::new();
    if let Some(o) = &original {
        if params.project_id != Some(o.project_id) {
            return create_unprocessable(
                form,
                &["A duplicate is created in the project of its original.".to_string()],
            );
        }
    }
    // The assignee is checked like the responsible person (`validate_people_visible` with
    // `assignable_assignees`, `base_contract.rb:103-116,245-254`), for a plain create and a
    // duplicate alike. A duplicate's assignee is prefilled in the form but posted by the client,
    // so it is checked on the server.
    match check_assignee(store, &caller, params.project_id, params.assigned_to_id).await {
        Ok(None) => {}
        Ok(Some(message)) => return create_unprocessable(form, &[message]),
        Err(e) => return internal_error(e),
    }
    if let Some(o) = &original {
        dropped = match carry_from_original(store, &caller, o, &mut params).await {
            Ok(d) => d,
            Err(e) => return internal_error(e),
        };
    }
    // The boundary checks only `manage_subtasks` in the child's project; the parent validators
    // are in its NOT_EVALUATED list. NOTE: they belong in op-services and move there with the
    // next Charon batch. A parent carried from the original passed this check already.
    if let Some(parent_id) = posted_parent {
        let by = ParentUse::Create {
            child_project: params.project_id,
        };
        match check_parent(store, &caller, by, parent_id).await {
            Ok(_) => {}
            Err(ParentRefusal::Store(e)) => return internal_error(e),
            Err(refusal) => return create_unprocessable(form, &[refusal.message()]),
        }
    }
    match mutation::create(store, &caller, params).await {
        Ok(row) => {
            if let Some(o) = &original {
                relate_copy_to_original(store, &caller, &row, o.id).await;
            }
            Redirect::to(&created_location(row.id, &dropped)).into_response()
        }
        Err(MutationError::Unauthenticated) => sign_in_required(SIGN_IN_TO_EDIT),
        Err(MutationError::Forbidden) => not_authorized(NOT_ALLOWED_TO_ADD),
        Err(MutationError::Invalid(v)) => create_unprocessable(form, &validation_lines(&v)),
        Err(MutationError::Unresolved(m)) => create_unprocessable(form, &[m]),
        Err(MutationError::NotFound) => status_page(
            StatusCode::NOT_FOUND,
            "Not found",
            "A record the form refers to no longer exists.",
        ),
        Err(MutationError::Conflict(m) | MutationError::Store(m)) => internal_error(m),
    }
}

/// The refusal for an assignee who may not be assigned work in the project, or `None`.
///
/// OpenProject: `validate_people_visible :assigned_to, "assigned_to_id", assignable_assignees`
/// (`base_contract.rb:103-109,600-614`); a blank or zero id passes, and the message is
/// `api_v3.errors.validation.invalid_user_assigned_to_work_package` with the attribute name
/// "Assignee". The list is read only for a caller who may add work packages in the project: a
/// caller who may not gets the create's own refusal, and learns nothing about who is assignable.
/// A fault reading the list is an `Err`, never a pass.
async fn check_assignee<S: CreationStore + CopyStore>(
    store: &S,
    caller: &mutation::Caller,
    project_id: Option<i64>,
    assignee: Option<i64>,
) -> Result<Option<String>, String> {
    let (Some(project), Some(assignee)) = (project_id, assignee.filter(|id| *id != 0)) else {
        return Ok(None);
    };
    let (active, principal) = match (
        mutation::MutationStore::project_active(store, project).await,
        mutation::MutationStore::principal(store, caller, project).await,
    ) {
        (Ok(a), Ok(p)) => (a, p),
        (Err(e), _) | (_, Err(e)) => return Err(format!("{e:?}")),
    };
    if !write_guard::may(&principal, active, mutation::ADD_WORK_PACKAGES) {
        return Ok(None);
    }
    if store
        .assignable_user_ids(project)
        .await?
        .contains(&assignee)
    {
        Ok(None)
    } else {
        // `invalid_user_assigned_to_work_package` with the property named "Assignee".
        Ok(Some(i18n::interp(
            i18n::t("api_v3.errors.validation.invalid_user_assigned_to_work_package"),
            &[("property", i18n::t("attributes.assigned_to"))],
        )))
    }
}

/// Where a create redirects: the new work package, with the attributes a duplicate could not
/// carry over named in `copy_dropped` (see [`carry_from_original`]).
fn created_location(id: i64, dropped: &[&str]) -> String {
    if dropped.is_empty() {
        format!("/work_packages/{id}")
    } else {
        format!("/work_packages/{id}?copy_dropped={}", dropped.join(","))
    }
}

/// The notice the detail page shows after a duplicate: which attributes of the original the
/// copy does not have, because the person may not set them on a new work package. Only the four
/// names a duplicate can drop are read from the query, in a fixed order; anything else is
/// ignored, so the page never echoes a posted string.
fn copy_dropped_notice(query: &HashMap<String, String>) -> String {
    const CARRIED: [(&str, &str); 4] = [
        ("parent", "parent"),
        ("version", "version"),
        ("category", "category"),
        ("responsible", "responsible person"),
    ];
    let asked = query.get("copy_dropped").map_or("", String::as_str);
    let names: Vec<&str> = CARRIED
        .iter()
        .filter(|(key, _)| asked.split(',').any(|a| a == *key))
        .map(|(_, label)| *label)
        .collect();
    if names.is_empty() {
        return String::new();
    }
    format!(
        "<p class=\"notice copy-notice\">Duplicated without the original's {}: not allowed or \
         not available for the new work package.</p>",
        names.join(", ")
    )
}

/// What a parent is wanted for.
#[derive(Clone, Copy)]
enum ParentUse {
    /// The child form (GET): the parent must be viewable and not a milestone.
    Form,
    /// The create (POST): also the same project and `manage_subtasks` in the parent's project.
    Create { child_project: Option<i64> },
}

/// Why a parent was refused (OpenProject `WorkPackages::BaseContract`).
enum ParentRefusal {
    /// `validate_parent_exists` (`base_contract.rb:309-313`).
    Missing,
    /// `user_allowed_to_change_parent` (`:353-362`): not viewable, or no `manage_subtasks` in
    /// the parent's project.
    Hidden,
    /// `validate_parent_not_milestone` (`:303-307`).
    Milestone,
    /// `validate_parent_in_same_project` (`:323-327`).
    OtherProject,
    Store(String),
}

impl ParentRefusal {
    /// OpenProject's full message (`en.yml` `does_not_exist`, `cannot_be_milestone`,
    /// `cannot_be_in_another_project`, `error_unauthorized`, with the attribute name "Parent").
    fn message(&self) -> String {
        const PARENT: &str = "activerecord.attributes.work_package.parent";
        match self {
            ParentRefusal::Missing => {
                i18n::full_message(PARENT, "activerecord.errors.messages.does_not_exist", &[])
            }
            ParentRefusal::Hidden => i18n::full_message(
                PARENT,
                "activerecord.errors.messages.error_unauthorized",
                &[],
            ),
            ParentRefusal::Milestone => i18n::full_message(
                PARENT,
                "activerecord.errors.models.work_package.attributes.parent.cannot_be_milestone",
                &[],
            ),
            ParentRefusal::OtherProject => i18n::full_message(
                PARENT,
                "activerecord.errors.models.work_package.attributes.parent.cannot_be_in_another_project",
                &[],
            ),
            ParentRefusal::Store(m) => m.clone(),
        }
    }
}

/// The parent work package, if the caller may use it as one.
///
/// The port has no settings store, so `cross_project_work_package_relations` (OpenProject
/// default: on) is not read: a parent must be in the child's project. The port's child form
/// only ever offers that case.
async fn check_parent<S: mutation::MutationStore + ParentStore>(
    store: &S,
    caller: &mutation::Caller,
    by: ParentUse,
    parent_id: i64,
) -> Result<op_db::work_packages::WorkPackageRow, ParentRefusal> {
    let store_err = |e: String| ParentRefusal::Store(e);
    let parent = match mutation::MutationStore::find_wp(store, parent_id).await {
        Ok(Some(p)) => p,
        Ok(None) => return Err(ParentRefusal::Missing),
        Err(e) => return Err(store_err(format!("{e:?}"))),
    };
    let (active, principal) = match (
        mutation::MutationStore::project_active(store, parent.project_id).await,
        mutation::MutationStore::principal(store, caller, parent.project_id).await,
    ) {
        (Ok(a), Ok(p)) => (a, p),
        (Err(e), _) | (_, Err(e)) => return Err(store_err(format!("{e:?}"))),
    };
    if !write_guard::may(&principal, active, VIEW_WORK_PACKAGES) {
        return Err(ParentRefusal::Hidden);
    }
    match ParentStore::type_is_milestone(store, parent.type_id).await {
        Ok(false) => {}
        Ok(true) => return Err(ParentRefusal::Milestone),
        Err(e) => return Err(store_err(e.0)),
    }
    if let ParentUse::Create { child_project } = by {
        if child_project.is_some_and(|p| p != parent.project_id) {
            return Err(ParentRefusal::OtherProject);
        }
        if !write_guard::may(&principal, active, MANAGE_SUBTASKS) {
            return Err(ParentRefusal::Hidden);
        }
    }
    Ok(parent)
}

/// The permission that lets a person set a parent (`base_contract.rb:359`).
const MANAGE_SUBTASKS: &str = "manage_subtasks";

/// `field: code` lines of a validation result, sorted so the page is stable.
fn validation_lines(v: &op_core::error::ValidationErrors) -> Vec<String> {
    let mut lines: Vec<String> = v
        .errors
        .iter()
        .flat_map(|(field, codes)| codes.iter().map(move |c| format!("{field}: {c}")))
        .chain(v.base_errors.iter().cloned())
        .collect();
    lines.sort();
    lines
}

/// HTTP 422 for a refused create; nothing was saved.
fn create_unprocessable(form: &HashMap<String, String>, lines: &[String]) -> Response {
    // The way back keeps the submitted project, so a form opened for a project reopens for it;
    // a child goes back to its child form and a duplicate to its own copy form.
    let id_of = |key: &str| form.get(key).and_then(|p| p.trim().parse::<i64>().ok());
    let back = match (
        id_of("copied_from"),
        id_of("parent_id"),
        id_of("project_id"),
    ) {
        (Some(original), _, _) => format!("/work_packages/{original}/copy"),
        (None, Some(parent), _) => format!("/work_packages/new?parent_id={parent}"),
        (None, None, Some(id)) => format!("/work_packages/new?project_id={id}"),
        (None, None, None) => "/work_packages/new".to_string(),
    };
    let items: String = lines
        .iter()
        .map(|l| format!("<li>{}</li>", esc(l)))
        .collect();
    let body = format!(
        "<main><p class=\"empty\">Could not create the work package. Nothing was saved.</p>\
<ul class=\"errors\">{items}</ul>\
<p><a href=\"{back}\">← Back to the form</a></p></main>"
    );
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Html(page_shell("Work package not created", &body)),
    )
        .into_response()
}

/// Parse a submitted new-work-package form (pure). Blank optional fields stay
/// `None` so the boundary applies Rails' defaults; a present but unreadable
/// value is an error naming the field.
fn parse_wp_create(form: &HashMap<String, String>) -> Result<WorkPackageParams, FieldError> {
    let non_empty = |k: &str| form.get(k).map(|s| s.trim()).filter(|s| !s.is_empty());
    let int: fn(&str) -> Option<i64> = |s| s.parse().ok();
    let date: fn(&str) -> Option<chrono::NaiveDate> =
        |s| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok();
    Ok(WorkPackageParams {
        subject: non_empty("subject").map(str::to_string),
        description: non_empty("description").map(str::to_string),
        project_id: parse_field(form, "project_id", "a whole number", int)?,
        type_id: parse_field(form, "type_id", "a whole number", int)?,
        status_id: parse_field(form, "status_id", "a whole number", int)?,
        priority_id: parse_field(form, "priority_id", "a whole number", int)?,
        assigned_to_id: parse_field(form, "assigned_to_id", "a whole number", int)?,
        start_date: parse_field(form, "start_date", "a date as YYYY-MM-DD", date)?,
        due_date: parse_field(form, "due_date", "a date as YYYY-MM-DD", date)?,
        estimated_hours: parse_field(form, "estimated_hours", "a number", |s| {
            s.parse::<f64>().ok().filter(|h| h.is_finite())
        })?,
        parent_id: parse_field(form, "parent_id", "a whole number", int)?,
        ..WorkPackageParams::default()
    })
}

/// The id of the work package a submitted form duplicates; blank means a plain create.
fn parse_copied_from(form: &HashMap<String, String>) -> Result<Option<i64>, FieldError> {
    parse_field(form, "copied_from", "a whole number", |s| {
        s.parse::<i64>().ok()
    })
}

// ── Short URLs ───────────────────────────────────────────────────────

/// The `Location` of OpenProject's short URL redirect (`config/routes.rb:73-77`): `/wp/<rest>`
/// goes to `/work_packages/<rest>`, the path escaped as `URI::RFC2396_Parser#escape` does, and a
/// trailing alphanumeric `.format` (Rails splits it off the wildcard) is kept on the target.
fn wp_short_target(rest: &str) -> String {
    let (path, format) = match rest.rsplit_once('.') {
        Some((p, f)) if !f.contains('/') && !f.is_empty() => (p, Some(f)),
        _ => (rest, None),
    };
    let mut target = String::from("/work_packages/");
    for b in path.bytes() {
        let keep = b.is_ascii_alphanumeric() || b"-_.!~*'();/?:@&=+$,[]".contains(&b);
        if keep {
            target.push(char::from(b));
        } else {
            target.push_str(&format!("%{b:02X}"));
        }
    }
    if let Some(f) = format.filter(|f| f.bytes().all(|b| b.is_ascii_alphanumeric())) {
        target.push('.');
        target.push_str(f);
    }
    target
}

/// A permanent redirect, as a Rails `redirect(...)` route answers (301).
fn moved_permanently(location: &str) -> Response {
    match HeaderValue::from_str(location) {
        Ok(v) => (StatusCode::MOVED_PERMANENTLY, [(header::LOCATION, v)]).into_response(),
        Err(_) => work_package_not_found(),
    }
}

/// GET `/wp/*rest` — OpenProject's work package short URL.
pub async fn wp_short_url(Path(rest): Path<String>) -> Response {
    moved_permanently(&wp_short_target(&rest))
}

/// GET `/wp` and `/wp/` — the short URL's root goes to the list (`config/routes.rb:72`).
pub async fn wp_short_url_root() -> Response {
    moved_permanently("/work_packages")
}

// ── Work package delete ──────────────────────────────────────────────

/// GET `/work_packages/:id/delete` — confirm before deleting. Only a caller
/// who may delete the work package gets the page.
pub async fn work_package_delete_form(
    Path(id): Path<i64>,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
) -> Response {
    let Some(pool) = state.db.clone() else {
        return not_connected_page(i18n::t("work_packages.delete_dialog.title"), "this page")
            .into_response();
    };
    let who = who.map(|Extension(w)| w);
    let ctx = WriteCtx::from_request(who.as_ref(), &headers);
    delete_form_core(&PgWpStore { pool }, id, &ctx).await
}

/// The page answer to a refused delete.
fn delete_error_page(e: MutationError) -> Response {
    match e {
        MutationError::Forbidden => {
            not_authorized("You are not allowed to delete this work package.")
        }
        other => mutation_error_page(other),
    }
}

/// The confirmation sentence. English keeps the port's; German names the work package and
/// asks OpenProject's own delete confirmation (`text_work_packages_destroy_confirmation`).
fn delete_question(id: i64, subject: &str) -> String {
    i18n::by_locale(
        format!("Delete work package #{id} “{subject}”? This cannot be undone."),
        || {
            format!(
                "{} #{id} “{subject}”: {}",
                i18n::t("label_work_package"),
                i18n::t("text_work_packages_destroy_confirmation")
            )
        },
    )
}

/// Core of [`work_package_delete_form`], generic over the store.
async fn delete_form_core<S: WpStore>(store: &S, id: i64, ctx: &WriteCtx<'_>) -> Response {
    let caller = write_guard::caller_of(ctx.who, ctx.allow_anonymous);
    if matches!(caller, mutation::Caller::Anonymous { .. }) {
        return sign_in_required(SIGN_IN_TO_EDIT);
    }
    let wp = match mutation::authorize_delete(&PageStore(store), &caller, id).await {
        Ok(ticket) => ticket.existing().clone(),
        Err(e) => return delete_error_page(e),
    };
    let (cookie, fresh) = match write_guard::cookie_from_headers(ctx.headers) {
        Some(c) => (c, false),
        None => (write_guard::new_cookie_value(), true),
    };
    let token = write_guard::token_for(ctx.secret, &cookie, &actor_key(ctx.who));
    let body = format!(
        "<main><form method=\"post\" action=\"/work_packages/{id}/delete\" class=\"confirm\">\
<p>{question}</p>\
<input type=\"hidden\" name=\"{CSRF_FIELD}\" value=\"{token}\">\
<button type=\"submit\" class=\"danger\">{delete}</button> \
<a href=\"/work_packages/{id}\">{cancel}</a></form></main>",
        question = esc(&delete_question(id, &wp.subject)),
        delete = esc(i18n::t("button_delete")),
        cancel = esc(i18n::t("button_cancel")),
        token = esc(&token),
    );
    let mut resp = Html(page_shell_at(
        "/",
        &format!("{} #{id}", i18n::t("work_packages.delete_dialog.title")),
        &format!("{}{body}", breadcrumb()),
    ))
    .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if fresh {
        if let Ok(v) =
            HeaderValue::from_str(&write_guard::set_cookie_value(&cookie, ctx.secure_cookie))
        {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    resp
}

/// POST `/work_packages/:id/delete` — delete through `mutation::authorize_delete`
/// and redirect to the work package's project.
pub async fn work_package_delete(
    Path(id): Path<i64>,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let Some(pool) = state.db.clone() else {
        return not_connected_page(i18n::t("work_packages.delete_dialog.title"), "this action")
            .into_response();
    };
    let who = who.map(|Extension(w)| w);
    let ctx = WriteCtx::from_request(who.as_ref(), &headers);
    delete_core(&PgMutationStore { pool }, id, &ctx, &form).await
}

/// Core of [`work_package_delete`]: authorize, then CSRF, then delete.
async fn delete_core<S: DeleteStore>(
    store: &S,
    id: i64,
    ctx: &WriteCtx<'_>,
    form: &HashMap<String, String>,
) -> Response {
    let caller = write_guard::caller_of(ctx.who, ctx.allow_anonymous);
    // The anonymous caller never deletes, demo posture or not (decision 0001 §2): a deletion
    // the history cannot attribute is not applied. The refusal now also lives in
    // `mutation::authorize_delete`; it is kept here too (defence in depth) so the page answers
    // with the sign-in message. The JSON API refuses it the same way (`verified_caller`) before
    // reaching the boundary.
    if matches!(caller, mutation::Caller::Anonymous { .. }) {
        return sign_in_required(SIGN_IN_TO_EDIT);
    }
    let ticket = match mutation::authorize_delete(store, &caller, id).await {
        Ok(ticket) => ticket,
        Err(e) => return delete_error_page(e),
    };
    if !ctx.csrf_ok(form) {
        return forbidden("Missing or invalid form token. Reload the page and try again.");
    }
    let project_id = ticket.existing().project_id;
    match ticket.commit(store).await {
        Ok(()) => Redirect::to(&format!("/projects/{project_id}")).into_response(),
        Err(e) => delete_error_page(e),
    }
}

// ── Work-package lists (global + per project) ────────────────────────

/// The id → name lookups a work-package list resolves its cells through.
struct WpListNames<'a> {
    statuses: &'a [StatusRow],
    types: &'a [TypeRow],
    users: &'a [UserRow],
    projects: &'a [ProjectRow],
    priorities: &'a [PriorityRow],
}

/// The owned lookup tables behind a [`WpListNames`].
struct WpListTables {
    statuses: Vec<StatusRow>,
    types: Vec<TypeRow>,
    users: Vec<UserRow>,
    projects: Vec<ProjectRow>,
    priorities: Vec<PriorityRow>,
}

impl WpListTables {
    fn names(&self) -> WpListNames<'_> {
        WpListNames {
            statuses: &self.statuses,
            types: &self.types,
            users: &self.users,
            projects: &self.projects,
            priorities: &self.priorities,
        }
    }
}

/// Every row of a paged `find_all`, page by page until a short page: a lookup
/// cut at one page would show ids or misread statuses past it.
async fn all_pages<T, F, Fut, E>(fetch: F) -> Result<Vec<T>, E>
where
    F: Fn(i64, i64) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<T>, E>>,
{
    const PAGE: i64 = 500;
    let mut out = Vec::new();
    loop {
        let page = fetch(PAGE, out.len() as i64).await?;
        let got = page.len();
        out.extend(page);
        if (got as i64) < PAGE {
            return Ok(out);
        }
    }
}

/// Fetch the lookup tables a work-package list needs. A database error is the
/// ready-to-send 500 page (never read as an empty list).
#[expect(
    clippy::result_large_err,
    reason = "the Err is the ready-to-send error page, returned straight to the handler"
)]
async fn wp_list_names(pool: &sqlx::PgPool) -> Result<WpListTables, Response> {
    let statuses_repo = StatusRepository::new(pool.clone());
    let statuses = all_pages(|l, o| statuses_repo.find_all(l, o))
        .await
        .map_err(internal_error)?;
    let types_repo = TypeRepository::new(pool.clone());
    let types = all_pages(|l, o| types_repo.find_all(l, o))
        .await
        .map_err(internal_error)?;
    let users_repo = UserRepository::new(pool.clone());
    let users = all_pages(|l, o| users_repo.find_all(l, o))
        .await
        .map_err(internal_error)?;
    let projects_repo = ProjectRepository::new(pool.clone());
    let projects = all_pages(|l, o| projects_repo.find_all(l, o))
        .await
        .map_err(internal_error)?;
    let priorities_repo = PriorityRepository::new(pool.clone());
    let priorities = all_pages(|l, o| priorities_repo.find_all(l, o))
        .await
        .map_err(internal_error)?;
    Ok(WpListTables {
        statuses,
        types,
        users,
        projects,
        priorities,
    })
}

/// The `?open=` work-package id of a list request, if it parses.
fn open_param(query: &HashMap<String, String>) -> Option<i64> {
    query.get("open")?.parse().ok()
}

/// GET `/work_packages` — the global work-package list. OpenProject's default
/// query: every work package whose status is not closed, newest first. Laid out
/// as the dual page: the projects as folders on the left, the selected work
/// package (or a status overview) on the right.
pub async fn work_package_list(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
) -> Response {
    let Some(pool) = state.db.clone() else {
        return not_connected_page(
            i18n::t("label_work_package_plural"),
            "the work package list",
        )
        .into_response();
    };
    let tables = match wp_list_names(&pool).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let page = match op_db::WorkPackageRepository::new(pool.clone())
        .find_open(None, op_db::repository::Pagination::new(LIST_LIMIT, 0))
        .await
    {
        Ok(page) => page,
        Err(e) => return internal_error(e),
    };
    let names = tables.names();
    let scope = WpNavScope {
        base_href: "/work_packages",
        only_project: None,
    };
    let open = open_param(&query);
    let sort = sort_order(&query, "subject");
    let view = pane_view(&query);
    let one = format!(
        "{}{}{}",
        breadcrumb(),
        render_wp_navigator(&page.items, &names, &scope, open, sort, &view),
        truncation_note(page.items.len(), page.total)
    );
    let two = render_wp_preview(&page.items, &names, &scope, open, sort, &view);
    let who = who.map(|Extension(w)| w);
    let ctx = WriteCtx::from_request(who.as_ref(), &headers);
    let new = RailNew::Global {
        active: tables
            .projects
            .iter()
            .filter(|p| p.active)
            .map(|p| p.id)
            .collect(),
    };
    let rail = render_rail_tools(
        &rail_tools(
            &PgWpStore { pool: pool.clone() },
            &ctx,
            selected_wp(&page.items, &names, open),
            Some(new),
        )
        .await,
    );
    private_no_store(
        Html(page_shell_duo_at(
            "/work_packages",
            i18n::t("label_work_package_plural"),
            &one,
            &two,
            &rail,
        ))
        .into_response(),
    )
}

/// GET `/projects/:id/work_packages` — one project's open work packages, as
/// the dual page with that project's folder open.
pub async fn project_work_package_list(
    Path(id): Path<i64>,
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
) -> Response {
    let Some(pool) = state.db.clone() else {
        return not_connected_page(
            i18n::t("label_work_package_plural"),
            "the work package list",
        )
        .into_response();
    };
    let project = match lookup(
        ProjectRepository::new(pool.clone()).find_by_id(id).await,
        "Project",
        id,
    ) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let tables = match wp_list_names(&pool).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let page = match op_db::WorkPackageRepository::new(pool.clone())
        .find_open(Some(id), op_db::repository::Pagination::new(LIST_LIMIT, 0))
        .await
    {
        Ok(page) => page,
        Err(e) => return internal_error(e),
    };

    let names = tables.names();
    let base_href = format!("/projects/{id}/work_packages");
    let scope = WpNavScope {
        base_href: &base_href,
        only_project: Some(id),
    };
    let open = open_param(&query);
    let sort = sort_order(&query, "subject");
    let view = pane_view(&query);
    let heading = format!(
        "<p class=\"breadcrumb\"><a href=\"/projects/{id}\">← {}</a></p>",
        esc(&project.name)
    );
    let one = format!(
        "{heading}{}{}",
        render_wp_navigator(&page.items, &names, &scope, open, sort, &view),
        truncation_note(page.items.len(), page.total)
    );
    let two = render_wp_preview(&page.items, &names, &scope, open, sort, &view);
    let who = who.map(|Extension(w)| w);
    let ctx = WriteCtx::from_request(who.as_ref(), &headers);
    let new = RailNew::Project(id);
    let rail = render_rail_tools(
        &rail_tools(
            &PgWpStore { pool: pool.clone() },
            &ctx,
            selected_wp(&page.items, &names, open),
            Some(new),
        )
        .await,
    );
    private_no_store(
        Html(page_shell_duo_at(
            "/projects",
            &format!(
                "{} — {}",
                i18n::t("label_work_package_plural"),
                esc(&project.name)
            ),
            &one,
            &two,
            &rail,
        ))
        .into_response(),
    )
}

/// The list's data rule, shared by every renderer over a list's rows: only the
/// packages whose status is not closed, newest id first, or by subject when
/// `subject_order` asks.
fn open_sorted<'a>(
    wps: &'a [op_db::work_packages::WorkPackageRow],
    names: &WpListNames<'_>,
    subject_order: Option<bool>,
) -> Vec<&'a op_db::work_packages::WorkPackageRow> {
    let closed: std::collections::HashSet<i64> = names
        .statuses
        .iter()
        .filter(|s| s.is_closed)
        .map(|s| s.id)
        .collect();
    let mut open: Vec<&op_db::work_packages::WorkPackageRow> = wps
        .iter()
        .filter(|w| !closed.contains(&w.status_id))
        .collect();
    open.sort_by_key(|w| std::cmp::Reverse(w.id));
    if let Some(asc) = subject_order {
        sort_by_text(&mut open, asc, |w| w.subject.clone());
    }
    open
}

/// Where a navigator's links point and which projects it lists.
struct WpNavScope<'a> {
    /// The list route, e.g. `/work_packages`; links add `?open=…[&sort=…]`.
    base_href: &'a str,
    /// `Some(id)`: only that project's folder (the per-project list).
    only_project: Option<i64>,
}

/// The `?open=…[&sort=…]` link to select work package `id` on `scope`'s list,
/// keeping the list's sort order.
fn wp_nav_href(scope: &WpNavScope<'_>, id: i64, sort: Option<bool>) -> String {
    format!("{}?open={id}{}", scope.base_href, sort_suffix(sort))
}

/// The `&amp;sort=…` tail that keeps a list's subject order in a link, or nothing.
///
/// Every href in this module separates its parameters with `&amp;`, the form HTML
/// wants for an `&` inside an attribute value.
fn sort_suffix(sort: Option<bool>) -> &'static str {
    match sort {
        Some(true) => "&amp;sort=subject:asc",
        Some(false) => "&amp;sort=subject:desc",
        None => "",
    }
}

/// The link to an overview of the list: `?pane=…`, plus `month=…` for the
/// calendar when one is given, plus the list's sort.
fn overview_href(
    scope: &WpNavScope<'_>,
    pane: WpPane,
    month: Option<chrono::NaiveDate>,
    sort: Option<bool>,
) -> String {
    let mut href = format!("{}?pane={}", scope.base_href, pane.key());
    if let (WpPane::Calendar, Some(m)) = (pane, month) {
        href.push_str(&format!("&amp;month={}", m.format("%Y-%m")));
    }
    href.push_str(sort_suffix(sort));
    href
}

/// The parameters that keep a link on the overview the request is showing: none
/// on the status overview, `pane=board`, or `pane=calendar` with its `month`.
fn pane_params(view: &WpPaneView) -> Vec<String> {
    match view.pane {
        WpPane::Status => Vec::new(),
        WpPane::Board => vec!["pane=board".to_string()],
        WpPane::Calendar => {
            let mut params = vec!["pane=calendar".to_string()];
            if let Some(m) = view.month {
                params.push(format!("month={}", m.format("%Y-%m")));
            }
            params
        }
    }
}

/// The link a board card or calendar entry uses to select work package `id`: it
/// carries the overview (`pane`, and `month` for the calendar) with `open` and the
/// sort, so the detail can lead back to that overview.
fn wp_pane_href(scope: &WpNavScope<'_>, id: i64, sort: Option<bool>, view: &WpPaneView) -> String {
    let mut params = vec![format!("open={id}")];
    params.extend(pane_params(view));
    format!(
        "{}?{}{}",
        scope.base_href,
        params.join("&amp;"),
        sort_suffix(sort)
    )
}

/// Which overview the right plane shows while no work package is selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WpPane {
    Status,
    Board,
    Calendar,
}

impl WpPane {
    const ALL: [WpPane; 3] = [WpPane::Status, WpPane::Board, WpPane::Calendar];

    fn key(self) -> &'static str {
        match self {
            WpPane::Status => "status",
            WpPane::Board => "board",
            WpPane::Calendar => "calendar",
        }
    }

    fn label(self) -> &'static str {
        match self {
            WpPane::Status => i18n::t("label_status"),
            WpPane::Board => i18n::t("boards.label_board"),
            WpPane::Calendar => i18n::t("label_calendar"),
        }
    }
}

/// The overview selection of a list request: the pane and, for the calendar,
/// the requested month (its first day).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WpPaneView {
    pane: WpPane,
    month: Option<chrono::NaiveDate>,
}

/// `?pane=status|board|calendar` (anything else is `status`) and `?month=YYYY-MM`
/// (anything else is no month).
fn pane_view(query: &HashMap<String, String>) -> WpPaneView {
    let pane = match query.get("pane").map(String::as_str) {
        Some("board") => WpPane::Board,
        Some("calendar") => WpPane::Calendar,
        _ => WpPane::Status,
    };
    let month = query.get("month").and_then(|m| parse_month(m));
    WpPaneView { pane, month }
}

/// `YYYY-MM` made of ASCII digits only, the year in 1..=9999 and the month in
/// 1..=12, as the first day of that month; anything else (a sign, a blank, year
/// 0000, month 13) is `None`.
fn parse_month(m: &str) -> Option<chrono::NaiveDate> {
    let (y, mo) = m.split_once('-')?;
    if y.len() != 4 || mo.len() != 2 || !y.bytes().chain(mo.bytes()).all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (y, mo): (i32, u32) = (y.parse().ok()?, mo.parse().ok()?);
    if !(1..=9999).contains(&y) || !(1..=12).contains(&mo) {
        return None;
    }
    chrono::NaiveDate::from_ymd_opt(y, mo, 1)
}

/// The navigator's sort control: newest first (the default), subject A–Z and
/// subject Z–A, each a plain link that keeps the selection; the current one
/// is marked `aria-current`. While the request shows the board or the calendar the
/// links keep that overview (`pane`, and `month` for the calendar).
fn wp_nav_sort_control(
    scope: &WpNavScope<'_>,
    open: Option<i64>,
    sort: Option<bool>,
    view: &WpPaneView,
) -> String {
    let open = open.map(|id| format!("open={id}"));
    let pane = pane_params(view);
    let link = |label: &str, value: Option<bool>| {
        let mut params: Vec<String> = open.iter().cloned().collect();
        params.extend(pane.iter().cloned());
        match value {
            Some(true) => params.push("sort=subject:asc".into()),
            Some(false) => params.push("sort=subject:desc".into()),
            None => {}
        }
        let href = if params.is_empty() {
            scope.base_href.to_string()
        } else {
            format!("{}?{}", scope.base_href, params.join("&amp;"))
        };
        let current = if value == sort {
            " aria-current=\"true\""
        } else {
            ""
        };
        format!("<a href=\"{href}\"{current}>{label}</a>")
    };
    format!(
        "<nav class=\"wp-nav-sort\" data-wp-nav=\"sort\">{}: {} · {} · {}</nav>",
        i18n::t("label_sort"),
        link(i18n::t("forums.show.sort.newest"), None),
        link("Subject A–Z", Some(true)),
        link("Subject Z–A", Some(false))
    )
}

/// Render the left pane (pure — no DB access): each project is a folder (📂
/// when it holds the selected work package or is the only project listed, 📁
/// otherwise) with its open work packages beneath, as a tree by `parent_id`.
/// A work package whose parent is not among the rows of its project is a root.
/// Rows follow [`open_sorted`]'s order at every level.
fn render_wp_navigator(
    wps: &[op_db::work_packages::WorkPackageRow],
    names: &WpListNames<'_>,
    scope: &WpNavScope<'_>,
    open: Option<i64>,
    sort: Option<bool>,
    view: &WpPaneView,
) -> String {
    let rows = open_sorted(wps, names, sort);
    let selected_project =
        open.and_then(|id| rows.iter().find(|w| w.id == id).map(|w| w.project_id));

    // Folders: every known project (or only the scoped one), plus any project id
    // a row names that the lookup does not hold.
    let mut folders: Vec<(i64, String)> = names
        .projects
        .iter()
        .map(|p| (p.id, p.name.clone()))
        .collect();
    for w in &rows {
        if !folders.iter().any(|(id, _)| *id == w.project_id) {
            folders.push((w.project_id, format!("#{}", w.project_id)));
        }
    }
    if let Some(only) = scope.only_project {
        folders.retain(|(id, _)| *id == only);
        if folders.is_empty() {
            folders.push((only, format!("#{only}")));
        }
    }
    sort_by_text(&mut folders, true, |f| f.1.clone());

    let mut html = wp_nav_sort_control(scope, open, sort, view);
    html.push_str("<ul class=\"wp-nav\" data-wp-nav=\"folders\">");
    for (project_id, name) in &folders {
        let members: Vec<&op_db::work_packages::WorkPackageRow> = rows
            .iter()
            .copied()
            .filter(|w| w.project_id == *project_id)
            .collect();
        let is_open =
            scope.only_project == Some(*project_id) || selected_project == Some(*project_id);
        html.push_str(&format!(
            "<li class=\"wp-folder\" data-project=\"{project_id}\"><span class=\"wp-folder-name\">{} {}</span>",
            if is_open { "📂" } else { "📁" },
            esc(name)
        ));
        if !members.is_empty() {
            html.push_str("<ul>");
            wp_nav_tree(&members, open, scope, sort, &mut html);
            html.push_str("</ul>");
        }
        html.push_str("</li>");
    }
    html.push_str("</ul>");
    html
}

/// The tree of one project's `members` (already ordered): roots first, each
/// followed by its children, one `<li>` per work package at `data-depth`.
fn wp_nav_tree(
    members: &[&op_db::work_packages::WorkPackageRow],
    open: Option<i64>,
    scope: &WpNavScope<'_>,
    sort: Option<bool>,
    html: &mut String,
) {
    let ids: std::collections::HashSet<i64> = members.iter().map(|w| w.id).collect();
    let visited: std::cell::RefCell<std::collections::HashSet<i64>> = std::cell::RefCell::default();
    // Built once: each listed parent's children in list order, and the selection's
    // ancestor chain (bounded by the list size, so a cycle cannot loop).
    let by_id: std::collections::HashMap<i64, &op_db::work_packages::WorkPackageRow> =
        members.iter().map(|w| (w.id, *w)).collect();
    let mut kids: std::collections::HashMap<i64, Vec<&op_db::work_packages::WorkPackageRow>> =
        std::collections::HashMap::new();
    for w in members {
        if let Some(p) = w.parent_id.filter(|p| ids.contains(p)) {
            kids.entry(p).or_default().push(w);
        }
    }
    let mut on_path: std::collections::HashSet<i64> = std::collections::HashSet::new();
    let mut cur = open.filter(|o| ids.contains(o));
    while let Some(id) = cur {
        if !on_path.insert(id) {
            break;
        }
        cur = by_id
            .get(&id)
            .and_then(|w| w.parent_id)
            .filter(|p| ids.contains(p));
    }
    // An item contains the selection when it is the selected one or an ancestor.
    let contains_selected = |start: i64| on_path.contains(&start);

    // Depth-first with an explicit stack, so a deep or cyclic chain cannot
    // overflow the call stack.
    let push_tree = |root: &op_db::work_packages::WorkPackageRow, html: &mut String| {
        let mut stack: Vec<(&op_db::work_packages::WorkPackageRow, usize)> = vec![(root, 0)];
        while let Some((w, depth)) = stack.pop() {
            if !visited.borrow_mut().insert(w.id) {
                continue;
            }
            let children: Vec<&op_db::work_packages::WorkPackageRow> = kids
                .get(&w.id)
                .map(|v| {
                    v.iter()
                        .copied()
                        .filter(|c| !visited.borrow().contains(&c.id))
                        .collect()
                })
                .unwrap_or_default();
            let selected = open == Some(w.id);
            let icon = if children.is_empty() {
                "📄"
            } else if contains_selected(w.id) {
                "📂"
            } else {
                "📁"
            };
            let current = if selected {
                " aria-current=\"true\""
            } else {
                ""
            };
            html.push_str(&format!(
                "<li class=\"wp-item\" data-depth=\"{depth}\" style=\"padding-left: {}rem\"><a href=\"{}\"{current}>{icon} #{} {}</a></li>",
                depth as f32 * 1.25,
                wp_nav_href(scope, w.id, sort),
                w.id,
                esc(&w.subject)
            ));
            // Reverse so the first child is popped (and printed) first.
            for c in children.into_iter().rev() {
                stack.push((c, depth + 1));
            }
        }
    };

    for w in members {
        let is_root = w.parent_id.is_none_or(|p| !ids.contains(&p));
        if is_root {
            push_tree(w, html);
        }
    }
    // Rows only reachable through a parent cycle: show them as roots rather
    // than dropping work packages.
    for w in members {
        if !visited.borrow().contains(&w.id) {
            push_tree(w, html);
        }
    }
}

/// Render the right pane (pure): the selected work package's details with a link
/// to its own page, or, when nothing in the list is selected (no `open`, or an id
/// outside the list), one row per open status with the number of work packages
/// the list holds in it.
fn render_wp_preview(
    wps: &[op_db::work_packages::WorkPackageRow],
    names: &WpListNames<'_>,
    scope: &WpNavScope<'_>,
    open: Option<i64>,
    sort: Option<bool>,
    view: &WpPaneView,
) -> String {
    let rows = open_sorted(wps, names, sort);
    if let Some(wp) = open.and_then(|id| rows.iter().find(|w| w.id == id)) {
        let status = names.statuses.iter().find(|s| s.id == wp.status_id);
        let project = names.projects.iter().find(|p| p.id == wp.project_id);
        let ty = names.types.iter().find(|t| t.id == wp.type_id);
        let priority = wp
            .priority_id
            .map(|pid| {
                names
                    .priorities
                    .iter()
                    .find(|p| p.id == pid)
                    .map_or_else(|| format!("#{pid}"), |p| p.name.clone())
            })
            .unwrap_or_else(|| "—".to_string());
        let user = |uid: i64| {
            names
                .users
                .iter()
                .find(|u| u.id == uid)
                .map_or_else(|| format!("#{uid}"), |u| u.full_name())
        };
        let assignee = wp.assigned_to_id.map_or_else(|| "—".to_string(), user);
        let detail = render_wp_detail(
            wp,
            &status.map_or_else(|| format!("#{}", wp.status_id), |s| s.name.clone()),
            &project.map_or_else(|| format!("#{}", wp.project_id), |p| p.name.clone()),
            &ty.map_or_else(|| format!("#{}", wp.type_id), |t| t.name.clone()),
            &priority,
            &user(wp.author_id),
            &assignee,
        );
        // A selection made from the board or the calendar leads back to it.
        let back = if view.pane == WpPane::Status {
            String::new()
        } else {
            format!(
                "<p class=\"wp-back\"><a href=\"{}\">← {}</a></p>",
                overview_href(scope, view.pane, view.month, sort),
                view.pane.label()
            )
        };
        return format!(
            "<div class=\"wp-preview\" data-wp-preview=\"detail\">{back}{detail}<p><a href=\"/work_packages/{}\">Open full page</a></p></div>",
            wp.id
        );
    }

    let tabs = render_wp_pane_tabs(scope, sort, view.pane);
    let body = match view.pane {
        WpPane::Status => render_wp_status_overview(&rows, names),
        WpPane::Board => render_wp_board(&rows, names, scope, sort, view),
        WpPane::Calendar => render_wp_calendar(&rows, scope, sort, view),
    };
    format!(
        "<div class=\"wp-preview\" data-wp-preview=\"overview\" data-pane=\"{}\">{tabs}{body}</div>",
        view.pane.key()
    )
}

/// The "Status · Board · Calendar" links above an overview; the current one is
/// marked. They keep the list's sort and drop `open` and `month`.
fn render_wp_pane_tabs(scope: &WpNavScope<'_>, sort: Option<bool>, current: WpPane) -> String {
    let links: Vec<String> = WpPane::ALL
        .iter()
        .map(|p| {
            let mark = if *p == current {
                " aria-current=\"true\""
            } else {
                ""
            };
            format!(
                "<a href=\"{}\"{mark}>{}</a>",
                overview_href(scope, *p, None, sort),
                p.label()
            )
        })
        .collect();
    format!("<nav class=\"wp-pane-tabs\">{}</nav>", links.join(" · "))
}

/// The open statuses in position order, then the ids of statuses the lookup
/// does not hold that the rows use (so the groups add up to the list).
fn wp_status_groups(
    rows: &[&op_db::work_packages::WorkPackageRow],
    names: &WpListNames<'_>,
) -> Vec<(i64, String)> {
    let mut open_statuses: Vec<&StatusRow> =
        names.statuses.iter().filter(|s| !s.is_closed).collect();
    open_statuses.sort_by_key(|s| (s.position, s.id));
    let mut groups: Vec<(i64, String)> = open_statuses
        .iter()
        .map(|s| (s.id, s.name.clone()))
        .collect();
    let mut unknown: Vec<i64> = rows
        .iter()
        .map(|w| w.status_id)
        .filter(|id| !names.statuses.iter().any(|s| s.id == *id))
        .collect();
    unknown.sort_unstable();
    unknown.dedup();
    groups.extend(unknown.into_iter().map(|id| (id, format!("#{id}"))));
    groups
}

/// The status overview: one row per open status with its work-package count.
fn render_wp_status_overview(
    rows: &[&op_db::work_packages::WorkPackageRow],
    names: &WpListNames<'_>,
) -> String {
    let mut lines = String::new();
    for (id, name) in wp_status_groups(rows, names) {
        let n = rows.iter().filter(|w| w.status_id == id).count();
        lines.push_str(&format!(
            "<tr data-status=\"{id}\"><th scope=\"row\">{}</th><td>{n}</td></tr>",
            esc(&name)
        ));
    }
    format!(
        "<h2>Open work packages by status</h2><table class=\"wp-status-overview\"><tbody>{lines}</tbody></table>"
    )
}

/// The kanban: one column per status (position order, empty ones included), each
/// holding its open work packages as cards that select them.
fn render_wp_board(
    rows: &[&op_db::work_packages::WorkPackageRow],
    names: &WpListNames<'_>,
    scope: &WpNavScope<'_>,
    sort: Option<bool>,
    view: &WpPaneView,
) -> String {
    let mut html = format!(
        "<h2>{}</h2><div class=\"wp-board\">",
        esc(i18n::t("boards.label_board"))
    );
    for (id, name) in wp_status_groups(rows, names) {
        let cards: Vec<&&op_db::work_packages::WorkPackageRow> =
            rows.iter().filter(|w| w.status_id == id).collect();
        html.push_str(&format!(
            "<section class=\"wp-board-col\" data-status=\"{id}\"><h3>{} <span class=\"wp-board-count\">{}</span></h3><ul>",
            esc(&name),
            cards.len()
        ));
        for w in cards {
            let mut meta = Vec::new();
            if let Some(uid) = w.assigned_to_id {
                meta.push(esc(&names
                    .users
                    .iter()
                    .find(|u| u.id == uid)
                    .map_or_else(|| format!("#{uid}"), |u| u.full_name())));
            }
            if let Some(d) = w.due_date {
                meta.push(format!("due {}", d.format("%Y-%m-%d")));
            }
            let meta = if meta.is_empty() {
                String::new()
            } else {
                format!("<br><small>{}</small>", meta.join(" · "))
            };
            html.push_str(&format!(
                "<li class=\"wp-card\"><a href=\"{}\">#{} {}</a>{meta}</li>",
                wp_pane_href(scope, w.id, sort, view),
                w.id,
                esc(&w.subject)
            ));
        }
        html.push_str("</ul></section>");
    }
    html.push_str("</div>");
    html
}

/// A month grid (Monday first) of the listed work packages by `due_date`. The
/// month is `month` (its first day) or, without one, the month of the earliest
/// due date; with no due date in the list there is only a note.
fn render_wp_calendar(
    rows: &[&op_db::work_packages::WorkPackageRow],
    scope: &WpNavScope<'_>,
    sort: Option<bool>,
    view: &WpPaneView,
) -> String {
    use chrono::{Datelike, Months, NaiveDate};
    let Some(earliest) = rows.iter().filter_map(|w| w.due_date).min() else {
        return format!(
            "<h2>{}</h2><p class=\"note\">No work package in this list has a due date.</p>",
            esc(i18n::t("label_calendar"))
        );
    };
    let first = view.month.unwrap_or_else(|| {
        NaiveDate::from_ymd_opt(earliest.year(), earliest.month(), 1).unwrap_or(earliest)
    });
    let next_first = first.checked_add_months(Months::new(1));
    let days = next_first.map_or(31, |n| (n - first).num_days() as u32);
    let month_href = |d: NaiveDate| overview_href(scope, WpPane::Calendar, Some(d), sort);
    let mut nav = String::from("<p class=\"wp-cal-nav\">");
    // Only months whose year is 1..=9999 are offered (the parser accepts no others).
    if let Some(prev) = first
        .checked_sub_months(Months::new(1))
        .filter(|d| d.year() >= 1)
    {
        nav.push_str(&format!(
            "<a href=\"{}\">← {}</a> ",
            month_href(prev),
            esc(i18n::t("label_previous"))
        ));
    }
    nav.push_str(&format!(
        "<strong>{} {}</strong>",
        i18n::month_name(first.month()),
        first.format("%Y")
    ));
    if let Some(next) = next_first.filter(|d| d.year() <= 9999) {
        nav.push_str(&format!(
            " <a href=\"{}\">{} →</a>",
            month_href(next),
            esc(i18n::t("label_next"))
        ));
    }
    nav.push_str("</p>");

    let mut html = format!(
        "<h2>{}</h2>{nav}<table class=\"wp-calendar\"><thead><tr>",
        esc(i18n::t("label_calendar"))
    );
    // Monday first; Rails' `date.abbr_day_names` starts on Sunday (index 0).
    for d in 1..=7 {
        html.push_str(&format!(
            "<th scope=\"col\">{}</th>",
            esc(i18n::abbr_day_name(d % 7))
        ));
    }
    html.push_str("</tr></thead><tbody>");
    let lead = first.weekday().num_days_from_monday();
    let cells = lead + days;
    let total = cells.div_ceil(7) * 7;
    for i in 0..total {
        if i % 7 == 0 {
            html.push_str("<tr>");
        }
        if i < lead || i >= cells {
            html.push_str("<td class=\"wp-cal-pad\"></td>");
        } else {
            let day = i - lead + 1;
            let date = first.with_day(day).unwrap_or(first);
            html.push_str(&format!(
                "<td data-date=\"{}\"><span class=\"wp-cal-day\">{day}</span>",
                date.format("%Y-%m-%d")
            ));
            let due: Vec<&&op_db::work_packages::WorkPackageRow> =
                rows.iter().filter(|w| w.due_date == Some(date)).collect();
            if !due.is_empty() {
                html.push_str("<ul>");
                for w in due {
                    html.push_str(&format!(
                        "<li><a href=\"{}\">#{} {}</a></li>",
                        wp_pane_href(scope, w.id, sort, view),
                        w.id,
                        esc(&w.subject)
                    ));
                }
                html.push_str("</ul>");
            }
            html.push_str("</td>");
        }
        if i % 7 == 6 {
            html.push_str("</tr>");
        }
    }
    html.push_str("</tbody></table>");
    html
}

/// How many work packages one list page shows: the newest open ones.
const LIST_LIMIT: i64 = 500;

/// A visible note when a list shows fewer work packages than are open.
fn truncation_note(shown: usize, total: i64) -> String {
    if (shown as i64) < total {
        format!("<p class=\"note\">Showing the newest {shown} of {total} open work packages.</p>")
    } else {
        String::new()
    }
}

/// Render a work-package list fragment (pure — no DB access): only the
/// packages whose status is not closed, newest id first, or by subject when
/// `subject_order` asks. Columns: ID, Subject, Type, Status, Assignee, then
/// Project (only when `with_project`; a per-project list already names it) and
/// Updated.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the list routes render the dual page; the column table stays for its own tests"
    )
)]
fn render_wp_list(
    wps: &[op_db::work_packages::WorkPackageRow],
    names: &WpListNames<'_>,
    with_project: bool,
    subject_order: Option<bool>,
) -> String {
    struct ListRow {
        id: u64,
        subject: String,
        wp_href: String,
        type_name: String,
        status_name: String,
        assignee: String,
        project: String,
        project_href: String,
        updated: String,
    }

    let status_names: HashMap<i64, &str> = names
        .statuses
        .iter()
        .map(|s| (s.id, s.name.as_str()))
        .collect();
    let type_names: HashMap<i64, &str> = names
        .types
        .iter()
        .map(|t| (t.id, t.name.as_str()))
        .collect();
    let user_names: HashMap<i64, String> =
        names.users.iter().map(|u| (u.id, u.full_name())).collect();
    let project_names: HashMap<i64, &str> = names
        .projects
        .iter()
        .map(|p| (p.id, p.name.as_str()))
        .collect();

    let open = open_sorted(wps, names, subject_order);

    let owned: Vec<ListRow> = open
        .iter()
        .map(|w| ListRow {
            id: w.id as u64,
            subject: w.subject.clone(),
            wp_href: format!("/work_packages/{}", w.id),
            type_name: type_names
                .get(&w.type_id)
                .map_or_else(|| format!("#{}", w.type_id), |n| (*n).to_string()),
            status_name: status_names
                .get(&w.status_id)
                .map_or_else(|| format!("#{}", w.status_id), |n| (*n).to_string()),
            // Unassigned is "—"; an assignee the lookup does not hold is "#id", like the
            // other columns, so it never reads as unassigned.
            assignee: w.assigned_to_id.map_or_else(
                || "—".to_string(),
                |u| {
                    user_names
                        .get(&u)
                        .cloned()
                        .unwrap_or_else(|| format!("#{u}"))
                },
            ),
            project: project_names
                .get(&w.project_id)
                .map_or_else(|| format!("#{}", w.project_id), |n| (*n).to_string()),
            project_href: format!("/projects/{}", w.project_id),
            updated: w.updated_at.format("%Y-%m-%d %H:%M").to_string(),
        })
        .collect();

    let class = project_work_item();
    let mut columns: Vec<RenderColumn> = vec![
        RenderColumn::new("id", "#", ColumnKind::IdLink),
        RenderColumn::new("subject", caption_for("subject"), ColumnKind::PrimaryLink).sortable(),
        RenderColumn::new("type", caption_for("type"), ColumnKind::Plain),
        RenderColumn::new("status", caption_for("status"), ColumnKind::Plain),
        RenderColumn::new("assignee", caption_for("assignee"), ColumnKind::Plain),
    ];
    if with_project {
        columns.push(RenderColumn::new(
            "project",
            caption_for("project"),
            ColumnKind::RecordRef,
        ));
    }
    columns.push(RenderColumn::new(
        "updated",
        i18n::tl("attributes.updated_at", "Updated"),
        ColumnKind::Plain,
    ));

    fn cell<'a>(columns: &'a [RenderColumn], i: usize, data: CellData<'a>) -> CellSource<'a> {
        CellSource {
            column: &columns[i],
            css_classes: "",
            data,
        }
    }

    let rows: Vec<RowSource> = owned
        .iter()
        .map(|o| {
            let mut inline = vec![
                cell(
                    &columns,
                    0,
                    CellData::IdLink {
                        id: o.id,
                        href: &o.wp_href,
                    },
                ),
                cell(
                    &columns,
                    1,
                    CellData::PrimaryLink {
                        label: &o.subject,
                        href: &o.wp_href,
                    },
                ),
                cell(
                    &columns,
                    2,
                    CellData::Plain {
                        value: &o.type_name,
                    },
                ),
                cell(
                    &columns,
                    3,
                    CellData::Plain {
                        value: &o.status_name,
                    },
                ),
                cell(&columns, 4, CellData::Plain { value: &o.assignee }),
            ];
            let mut next = 5;
            if with_project {
                inline.push(cell(
                    &columns,
                    next,
                    CellData::RecordRef {
                        label: &o.project,
                        href: &o.project_href,
                        target_concept: "project",
                    },
                ));
                next += 1;
            }
            inline.push(cell(&columns, next, CellData::Plain { value: &o.updated }));
            RowSource {
                record_id: o.id,
                css_classes: "",
                group: None,
                inline,
                block: vec![],
            }
        })
        .collect();

    let concept = class.canonical_concept.clone().unwrap_or_default();
    let class_id = canonical_concept_id(&concept).unwrap_or(0);

    render_list(
        i18n::t("label_work_package_plural"),
        class_id,
        &concept,
        &columns,
        &Vec::new(),
        &rows,
    )
    .unwrap_or_else(|e| format!("<pre>render error: {e}</pre>"))
}

// ── Project index ────────────────────────────────────────────────────

/// GET `/projects` — the project list page. Closes the `nav::menu()`
/// "Projects" link's connectivity gap: without this route, the
/// menu-derived link points at a 404.
pub async fn project_index(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Html<String> {
    let Some(pool) = state.db.clone() else {
        return not_connected_page(i18n::t("label_project_plural"), "the project list");
    };

    let mut projects = ProjectRepository::new(pool)
        .find_all(200, 0)
        .await
        .unwrap_or_default();
    if let Some(asc) = sort_order(&query, "name") {
        sort_by_text(&mut projects, asc, |p| p.name.clone());
    }

    let fragment = render_project_index(&projects);

    Html(page_shell_at(
        "/projects",
        i18n::t("label_project_plural"),
        &format!("{}<main>{fragment}</main>", breadcrumb()),
    ))
}

/// Render the project index fragment (pure — no DB access). `name`
/// (the headline column) is prepended by hand, same as `id` — neither
/// is mask-selected because both are structural (record identity +
/// primary label), not optional display fields; the mask drives the
/// `identifier`/`public`/`active` tail per [`PROJECT_INDEX_ORDER`].
fn render_project_index(projects: &[ProjectRow]) -> String {
    let class = project_class();
    let basis = project_basis();
    let index = skin(&basis, PROJECT_INDEX_ORDER);
    let mut inline_columns: Vec<RenderColumn> = vec![
        RenderColumn::new("id", "#", ColumnKind::IdLink),
        RenderColumn::new("name", caption_for("name"), ColumnKind::PrimaryLink).sortable(),
    ];
    inline_columns.extend(columns_for(&basis, &index.mask, index.order, &class));

    struct OwnedProjectRow {
        id: u64,
        name: String,
        href: String,
        identifier: String,
        public: &'static str,
        active: &'static str,
    }

    let owned: Vec<OwnedProjectRow> = projects
        .iter()
        .map(|p| OwnedProjectRow {
            id: p.id as u64,
            name: p.name.clone(),
            href: format!("/projects/{}", p.id),
            identifier: p.identifier.clone(),
            public: if p.public { "yes" } else { "no" },
            active: if p.active { "yes" } else { "no" },
        })
        .collect();

    let rows: Vec<RowSource> = owned
        .iter()
        .map(|o| RowSource {
            record_id: o.id,
            css_classes: "",
            group: None,
            inline: vec![
                CellSource {
                    column: &inline_columns[0],
                    css_classes: "",
                    data: CellData::IdLink {
                        id: o.id,
                        href: &o.href,
                    },
                },
                CellSource {
                    column: &inline_columns[1],
                    css_classes: "",
                    data: CellData::PrimaryLink {
                        label: &o.name,
                        href: &o.href,
                    },
                },
                CellSource {
                    column: &inline_columns[2],
                    css_classes: "",
                    data: CellData::Plain {
                        value: &o.identifier,
                    },
                },
                CellSource {
                    column: &inline_columns[3],
                    css_classes: "",
                    data: CellData::Plain { value: o.public },
                },
                CellSource {
                    column: &inline_columns[4],
                    css_classes: "",
                    data: CellData::Plain { value: o.active },
                },
            ],
            block: vec![],
        })
        .collect();

    let concept = class.canonical_concept.clone().unwrap_or_default();
    let class_id = canonical_concept_id(&concept).unwrap_or(0);

    render_list(
        i18n::t("label_project_plural"),
        class_id,
        &concept,
        &inline_columns,
        &Vec::new(),
        &rows,
    )
    .unwrap_or_else(|e| format!("<pre>render error: {e}</pre>"))
}

// ── Project detail ───────────────────────────────────────────────────

/// GET `/projects/:id` — rendered detail page for one project.
pub async fn project_detail(
    Path(id): Path<i64>,
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
) -> Html<String> {
    let Some(pool) = state.db.clone() else {
        return not_connected_page(i18n::t("label_project"), "this page");
    };

    let Some(row) = ProjectRepository::new(pool.clone())
        .find_by_id(id)
        .await
        .ok()
        .flatten()
    else {
        return Html(page_shell_at(
            "/projects",
            &not_found_title(i18n::t("label_project")),
            &format!("<main><p class=\"empty\">Project #{id} not found.</p></main>"),
        ));
    };

    let mut fragment = render_project_detail(&row);

    // Topology (B.2): `work_items` is a `has_many` edge on `project()`
    // whose target (`ProjectWorkItem`) resolves to a live route — stack
    // the child list view under the parent detail, Lego-style, instead
    // of leaving the reader to navigate away and filter by hand.
    if nav::route_for("ProjectWorkItem").is_some() {
        let mut items = op_db::WorkPackageRepository::new(pool.clone())
            .find_by_project(id, op_db::repository::Pagination::new(500, 0))
            .await
            .map(|p| p.items)
            .unwrap_or_default();
        if let Some(asc) = sort_order(&query, "subject") {
            sort_by_text(&mut items, asc, |w| w.subject.clone());
        }
        fragment.push_str(&render_project_work_items_stack(&items));
    }

    let who = who.map(|Extension(w)| w);
    let ctx = WriteCtx::from_request(who.as_ref(), &headers);
    let toolbar = project_detail_toolbar(&pool, &ctx, &row).await;
    Html(page_shell_at(
        "/projects",
        &format!("{} — {}", i18n::t("label_project"), esc(&row.name)),
        &format!("{toolbar}<main>{fragment}</main>"),
    ))
}

/// Render the "stacked" child list of a project's work packages —
/// embedded below the project's own detail fields (see
/// [`project_detail`]). Uses the [`wp_stacked_skin`] mask (the board
/// skin minus its `project` column, since the parent context already
/// names the project). Pure — no DB access — so it's testable with
/// fake rows, mirroring every other render fn in this module.
fn render_project_work_items_stack(wps: &[op_db::work_packages::WorkPackageRow]) -> String {
    struct StackedRow {
        id: u64,
        subject: String,
        wp_href: String,
        done: u8,
    }

    let class = project_work_item();
    let basis = wp_basis();
    let stacked = wp_stacked_skin(&basis);
    let mut inline_columns: Vec<RenderColumn> =
        vec![RenderColumn::new("id", "#", ColumnKind::IdLink)];
    inline_columns.extend(columns_for(&basis, &stacked.mask, stacked.order, &class));

    let owned: Vec<StackedRow> = wps
        .iter()
        .map(|wp| StackedRow {
            id: wp.id as u64,
            subject: wp.subject.clone(),
            wp_href: format!("/work_packages/{}", wp.id),
            done: wp.done_ratio.clamp(0, 100) as u8,
        })
        .collect();

    let rows: Vec<RowSource> = owned
        .iter()
        .map(|o| RowSource {
            record_id: o.id,
            css_classes: "",
            group: None,
            inline: vec![
                CellSource {
                    column: &inline_columns[0],
                    css_classes: "",
                    data: CellData::IdLink {
                        id: o.id,
                        href: &o.wp_href,
                    },
                },
                CellSource {
                    column: &inline_columns[1],
                    css_classes: "",
                    data: CellData::PrimaryLink {
                        label: &o.subject,
                        href: &o.wp_href,
                    },
                },
                CellSource {
                    column: &inline_columns[2],
                    css_classes: "",
                    data: CellData::ProgressBar { pct: o.done },
                },
            ],
            block: vec![],
        })
        .collect();

    let concept = class.canonical_concept.clone().unwrap_or_default();
    let class_id = canonical_concept_id(&concept).unwrap_or(0);

    let list_html = render_list(
        "Work items",
        class_id,
        &concept,
        &inline_columns,
        &Vec::new(),
        &rows,
    )
    .unwrap_or_else(|e| format!("<pre>render error: {e}</pre>"));

    format!("<section class=\"stacked-list\">{list_html}</section>")
}

/// Render the project detail fragment (pure — no DB access). Kept
/// separate from the async handler so it's testable without a live DB
/// pool (mirrors [`render_wp_detail`] / [`render_board`]).
fn render_project_detail(row: &ProjectRow) -> String {
    let class = project_class();
    let basis = project_basis();
    let detail = skin(&basis, PROJECT_DETAIL_ORDER);
    let mut columns: Vec<RenderColumn> = vec![RenderColumn::new("id", "#", ColumnKind::IdLink)];
    columns.extend(columns_for(&basis, &detail.mask, detail.order, &class));

    let project_href = format!("/projects/{}", row.id);
    let public_label = if row.public { "yes" } else { "no" };
    let active_label = if row.active { "yes" } else { "no" };
    let created_label = row.created_at.to_rfc3339();
    let description_html = format!("<p>{}</p>", esc(row.description.as_deref().unwrap_or("—")));

    let cells: Vec<CellSource<'_>> = vec![
        CellSource {
            column: &columns[0],
            css_classes: "",
            data: CellData::IdLink {
                id: row.id as u64,
                href: &project_href,
            },
        },
        CellSource {
            column: &columns[1],
            css_classes: "",
            data: CellData::Plain {
                value: &row.identifier,
            },
        },
        CellSource {
            column: &columns[2],
            css_classes: "",
            data: CellData::Plain {
                value: public_label,
            },
        },
        CellSource {
            column: &columns[3],
            css_classes: "",
            data: CellData::Plain {
                value: active_label,
            },
        },
        CellSource {
            column: &columns[4],
            css_classes: "",
            data: CellData::Plain {
                value: &created_label,
            },
        },
        CellSource {
            column: &columns[5],
            css_classes: "",
            data: CellData::RichText {
                body: &description_html,
            },
        },
    ];

    let concept = class.canonical_concept.clone().unwrap_or_default();
    let class_id = canonical_concept_id(&concept).unwrap_or(0);

    let headline = esc(&row.name);
    let subtitle = row.identifier.clone();

    let detail = render_detail(
        class_id,
        &concept,
        row.id as u64,
        &headline,
        &subtitle,
        &columns,
        &cells,
    )
    .unwrap_or_else(|e| format!("<pre>render error: {e}</pre>"));
    format!("{detail}{}", has_many_links(&class))
}

// ── Project edit ─────────────────────────────────────────────────────

/// GET `/projects/:id/edit` — the render-bake `HtmlForm` edit page,
/// pre-filled from the record. Requires `edit_project` in this project (403
/// otherwise); the form carries a CSRF token bound to this browser and actor.
pub async fn project_edit_form(
    Path(id): Path<i64>,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
) -> Response {
    let Some(pool) = state.db.clone() else {
        return not_connected_page(i18n::t("permission_edit_project"), "this page").into_response();
    };
    let who = who.map(|Extension(w)| w);
    let ctx = WriteCtx::from_request(who.as_ref(), &headers);

    let row = match lookup(
        ProjectRepository::new(pool.clone()).find_by_id(id).await,
        "Project",
        id,
    ) {
        Ok(row) => row,
        Err(resp) => return resp,
    };
    if let Err(resp) = authorize_project(&pool, &ctx, &row, EDIT_PROJECT).await {
        return resp;
    }

    let existing = write_guard::cookie_from_headers(ctx.headers);
    let (cookie, fresh) = match existing {
        Some(c) => (c, false),
        None => (write_guard::new_cookie_value(), true),
    };
    let token = write_guard::token_for(ctx.secret, &cookie, &actor_key(ctx.who));

    let fragment = render_project_edit(&row, &token);
    let mut resp = Html(page_shell_at(
        "/projects",
        &project_edit_title(id),
        &format!("{}<main>{fragment}</main>", breadcrumb()),
    ))
    .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if fresh {
        if let Ok(v) =
            HeaderValue::from_str(&write_guard::set_cookie_value(&cookie, ctx.secure_cookie))
        {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    resp
}

/// Require `permission` in the project (OpenProject's project-scoped `allowed_in_project?`).
#[expect(
    clippy::result_large_err,
    reason = "the Err is the ready-to-send error page, returned straight to the handler"
)]
async fn authorize_project(
    pool: &sqlx::PgPool,
    ctx: &WriteCtx<'_>,
    project: &ProjectRow,
    permission: &str,
) -> Result<(), Response> {
    let principal: Principal =
        write_guard::load_principal(pool, ctx.who, project.id, ctx.allow_anonymous)
            .await
            .map_err(|e: StoreError| internal_error(e))?;
    if write_guard::may(&principal, project.active, permission) {
        Ok(())
    } else if matches!(principal, Principal::Anonymous { allowed: false }) {
        Err(sign_in_required(SIGN_IN_TO_EDIT))
    } else {
        Err(not_authorized("You are not allowed to edit this project."))
    }
}

/// Render the project edit form fragment (pure — no DB access). Kept
/// separate from the async handler so it's testable without a live DB
/// pool (mirrors [`render_wp_edit`] / [`render_project_detail`]).
fn render_project_edit(row: &ProjectRow, csrf_token: &str) -> String {
    let class = project_class();
    let basis = project_basis();
    let form = skin(&basis, PROJECT_FORM_ORDER);
    let columns: Vec<RenderColumn> = columns_for(&basis, &form.mask, form.order, &class);

    let action = format!("/projects/{}/edit", row.id);
    let legend = project_edit_title(row.id);
    let cancel_href = format!("/projects/{}", row.id);
    let description = row.description.clone().unwrap_or_default();

    let fields: Vec<FormFieldSource<'_>> = vec![
        FormFieldSource {
            column: &columns[0],
            css_classes: "",
            hint: "",
            data: InputData::Text {
                value: row.name.clone(),
                required: true,
                placeholder: String::new(),
            },
        },
        FormFieldSource {
            column: &columns[1],
            css_classes: "",
            hint: "",
            data: InputData::Checkbox {
                checked: row.public,
            },
        },
        FormFieldSource {
            column: &columns[2],
            css_classes: "",
            hint: "",
            data: InputData::Checkbox {
                checked: row.active,
            },
        },
        FormFieldSource {
            column: &columns[3],
            css_classes: "",
            hint: "",
            data: InputData::TextArea {
                value: description,
                rows: 6,
                required: false,
                placeholder: String::new(),
            },
        },
    ];

    let src = FormSource {
        method: "post",
        action: &action,
        // Signed double-submit token — see `render_wp_edit` and `write_guard`.
        csrf_token,
        record_id: Some(row.id as u64),
        legend: &legend,
        submit_label: i18n::t("button_save"),
        cancel_label: i18n::t("button_cancel"),
        cancel_href: &cancel_href,
        fields,
    };

    let concept = class.canonical_concept.clone().unwrap_or_default();
    let class_id = canonical_concept_id(&concept).unwrap_or(0);

    render_form(class_id, &concept, &src)
        .unwrap_or_else(|e| format!("<pre>render error: {e}</pre>"))
}

/// POST `/projects/:id/edit` — apply the submitted edit form and
/// redirect back to the detail page. Guards, each before any write: missing
/// project 404 / lookup failure 500, no `edit_project` 403, bad CSRF token 403.
pub async fn project_update(
    Path(id): Path<i64>,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    who: Option<Extension<Who>>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let Some(pool) = state.db.clone() else {
        return not_connected_page("Update project", "this action").into_response();
    };
    let who = who.map(|Extension(w)| w);
    let ctx = WriteCtx::from_request(who.as_ref(), &headers);

    let repo = ProjectRepository::new(pool.clone());
    let existing = match lookup(repo.find_by_id(id).await, "Project", id) {
        Ok(row) => row,
        Err(resp) => return resp,
    };
    if let Err(resp) = authorize_project(&pool, &ctx, &existing, EDIT_PROJECT).await {
        return resp;
    }
    if !ctx.csrf_ok(&form) {
        return forbidden("Missing or invalid form token. Reload the edit page and try again.");
    }
    let dto = parse_project_update(&form);

    match repo.update(id, dto).await {
        Ok(_) => Redirect::to(&format!("/projects/{id}")).into_response(),
        Err(e) => internal_error(e),
    }
}

/// Parse a submitted project edit form into an [`UpdateProjectDto`]
/// (pure — no DB access).
///
/// Checkbox fields ride the "hidden zero" idiom
/// (`dispatch/input/checkbox.askama:1-4`): the render-bake checkbox
/// input always emits a paired `<input type="hidden" name="{name}"
/// value="0">` immediately before the real `<input type="checkbox">`,
/// so an unchecked box still POSTs `<name>=0` (last-value-wins with the
/// checkbox's `1` when checked) — the field is therefore always present
/// in `form`, and the value (not mere key presence) tells checked vs
/// unchecked.
///
/// `parent_id` is intentionally left `None`: `ProjectRepository::update`
/// (op-db `projects.rs::update`, lines 398-422) never reads
/// `UpdateProjectDto::parent_id` in its `SET` list, so there's nothing
/// to preserve or clear here.
fn parse_project_update(form: &HashMap<String, String>) -> UpdateProjectDto {
    let name = form
        .get("name")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let description = form
        .get("description")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let public = form.get("public").map(|v| v == "1");
    let active = form.get("active").map(|v| v == "1");

    UpdateProjectDto {
        name,
        description,
        public,
        parent_id: None,
        active,
    }
}

/// Wrap a rendered body fragment in a full, self-contained HTML page —
/// no external assets, readable in light and dark, kanban-ish styling on
/// top of the `html_list_view` spine markup (`.ogar-list`, `table.list`,
/// `tr.group`, `.progress`).
fn page_shell(title: &str, body_html: &str) -> String {
    page_shell_at("", title, body_html)
}

/// [`page_shell`] for the page at `current`, whose side-menu entry is marked
/// `aria-current="page"` ([`layout::left_menu_html_at`]).
fn page_shell_at(current: &str, title: &str, body_html: &str) -> String {
    page_shell_with_at(current, title, body_html, &layout::default_region_mask())
}

/// Theme rules on top of the shared `a2ui-layout` grid. Pages use
/// [`LayoutMode::MainWide`] (210px nav | center | 70px quick menu; at 1920px
/// the center is 2 x 820). The shared grid only covers widths that fit the
/// chrome; below that a wrap breakpoint is the theme's job (`Budget::for_viewport`
/// docs): at 640px and below the body is one block, as zammad-rs's
/// `.a2-body.mode-main-wide{display:block}`: the side menu stacks above the
/// center as a wrapping row of its links, so every page stays reachable on a
/// phone, and only the right rail is hidden. A page without the side menu would
/// otherwise put its center into the 210px slot, so its grid drops that column.
fn body_grid_css(regions: &WideFieldMask) -> String {
    let mut css = String::new();
    if !layout::region_on(regions, "left_menu") {
        css.push_str(&format!(
            "  .a2-body.{} {{ grid-template-columns: minmax(0, 1fr) {RIGHT_SLIM_PX}px; }}\n",
            LayoutMode::MainWide.class()
        ));
    }
    css
}

/// The phone rules (see [`body_grid_css`]). Emitted after every theme rule:
/// they override the theme's own side-menu padding and height, which have the
/// same specificity, so they must come later to win.
const PHONE_CSS: &str = "  @media (max-width: 640px) { .a2-body, .a2-body.mode-main-wide { display: block; } \
     aside.sidemenu-region { min-height: 0; padding: 0.25rem 0; } aside.sidemenu-region.rightmenu { display: none; } \
     .sidemenu-primary { display: flex; flex-wrap: wrap; } .sidemenu-primary a { padding: 0.4rem 0.75rem; } \
     nav.topnav { flex-wrap: wrap; } .a2-duo { display: block; } .plane + .plane { border-left: none; } }\n";

/// [`page_shell`] with an explicit region mask. Layer-0 region composition:
/// which chrome regions render is a masked ClassView (crate::layout). The
/// center zone is always `body_html`; the header, side menu, right menu, and
/// footer are gated by the mask. Zones use the shared `a2ui-layout`
/// vocabulary: op `header` = `TopBar`, `left_menu` = `LeftNav`, `main` =
/// `Center`, `right_menu` = `RightPanel`, `footer` = `BottomBar`.
#[cfg(test)]
fn page_shell_with(title: &str, body_html: &str, regions: &WideFieldMask) -> String {
    page_shell_with_at("", title, body_html, regions)
}

fn page_shell_with_at(
    current: &str,
    title: &str,
    body_html: &str,
    regions: &WideFieldMask,
) -> String {
    page_shell_core(current, title, body_html, regions, None)
}

/// The dual page: the center zone is [`a2ui_layout`]'s two-pane `.a2-duo`
/// (at 1920px: 210 | 820 | 820 | 70) holding `plane_one` and `plane_two`, and
/// the right zone is the 70px rail (`data-region="rail"`) holding `rail_html`.
fn page_shell_duo_at(
    current: &str,
    title: &str,
    plane_one: &str,
    plane_two: &str,
    rail_html: &str,
) -> String {
    let planes = format!(
        "<main class=\"plane\" data-plane=\"1\">{plane_one}</main>\
         <div class=\"plane\" data-plane=\"2\">{plane_two}</div>"
    );
    page_shell_core(
        current,
        title,
        &planes,
        &layout::default_region_mask(),
        Some(rail_html),
    )
}

fn page_shell_core(
    current: &str,
    title: &str,
    body_html: &str,
    regions: &WideFieldMask,
    rail: Option<&str>,
) -> String {
    let duo = rail.is_some();
    let rail_html = rail.unwrap_or("");
    let (center_class, rail_attr) = if duo {
        (
            format!("{} a2-duo", Region::Center.marker()),
            " data-region=\"rail\"",
        )
    } else {
        (Region::Center.marker().to_string(), "")
    };
    let header_region = if layout::region_on(regions, "header") {
        format!(
            "<nav class=\"{} topnav\">{}{}</nav>",
            Region::TopBar.marker(),
            crate::brand::current().topnav_brand_html(),
            topnav_menu_links(),
        )
    } else {
        String::new()
    };
    let left_menu_region = if layout::region_on(regions, "left_menu") {
        format!(
            "<aside class=\"{} sidemenu-region\">{}</aside>",
            Region::LeftNav.marker(),
            layout::left_menu_html_at(current)
        )
    } else {
        String::new()
    };
    // The dual page always carries its 70px rail: the grid has the column either way.
    let right_menu_region = if duo || layout::region_on(regions, "right_menu") {
        format!(
            "<aside class=\"{} sidemenu-region rightmenu\"{rail_attr}>{rail_html}</aside>",
            Region::RightPanel.marker()
        )
    } else {
        String::new()
    };
    let footer_region = if layout::region_on(regions, "footer") {
        format!(
            "<footer class=\"{} page-footer\">{}</footer>",
            Region::BottomBar.marker(),
            layout::footer_html()
        )
    } else {
        String::new()
    };
    format!(
        r#"<!doctype html>
<html lang="{html_lang}">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title}</title>
<style>
{zones_css}
{body_grid}
{brand_vars}  :root {{ color-scheme: light; }}
  * {{ box-sizing: border-box; }}
  body {{
    margin: 0;
    font-family: var(--brand-font-family);
    background: var(--brand-bg);
    color: var(--brand-fg);
  }}
  nav.topnav {{
    display: flex;
    align-items: center;
    gap: 1rem;
    padding: 0.5rem 1.25rem;
    background: var(--brand-side-bg);
    color: var(--brand-side-fg);
    font-size: 0.85rem;
  }}
  nav.topnav a {{ color: var(--brand-side-fg); opacity: 0.85; }}
  nav.topnav a.topnav-brand {{ display: inline-flex; align-items: center; gap: 0.5rem; opacity: 1; font-weight: 700; }}
  nav.topnav .topnav-logo {{ height: 24px; width: auto; max-width: 120px; object-fit: contain; }}
  header {{ padding: 1rem 1.5rem; background: var(--brand-card-bg); color: var(--brand-h1); border-bottom: 3px solid var(--brand-accent); }}
  header h1 {{ margin: 0 0 0.25rem; font-size: 1.35rem; }}
  header p {{ margin: 0; font-size: 0.85rem; opacity: 0.85; }}
  main {{ padding: 1.25rem; overflow-x: auto; }}
  .plane {{ padding: 1.25rem; overflow-x: auto; min-width: 0; }}
  .plane + .plane {{ border-left: 1px solid var(--brand-border); }}
  nav.wp-nav-sort {{ font-size: 0.85rem; margin-bottom: 0.6rem; }}
  nav.wp-nav-sort a[aria-current="true"] {{ font-weight: 700; text-decoration: none; }}
  ul.wp-nav, ul.wp-nav ul {{ list-style: none; margin: 0; padding: 0; }}
  ul.wp-nav li.wp-folder {{ margin-bottom: 0.5rem; }}
  ul.wp-nav .wp-folder-name {{ font-weight: 700; }}
  ul.wp-nav li.wp-item a {{ display: block; padding: 0.2rem 0.4rem; border-radius: var(--brand-radius-sm); }}
  ul.wp-nav li.wp-item a[aria-current="true"] {{ background: var(--brand-subtle-bg); box-shadow: inset 3px 0 0 var(--brand-accent); font-weight: 600; }}
  table.wp-status-overview {{ border-collapse: collapse; }}
  table.wp-status-overview th, table.wp-status-overview td {{ text-align: left; padding: 0.3rem 0.75rem; border-top: 1px solid var(--brand-border); }}
  nav.wp-pane-tabs {{ margin-bottom: 0.75rem; font-size: 0.9rem; }}
  nav.wp-pane-tabs a[aria-current="true"] {{ font-weight: 700; text-decoration: none; }}
  .wp-board {{ display: flex; gap: 0.6rem; overflow-x: auto; align-items: flex-start; }}
  .wp-board-col {{ flex: 0 0 11rem; background: var(--brand-subtle-bg); border-radius: var(--brand-radius-sm); padding: 0.5rem; }}
  .wp-board-col h3 {{ margin: 0 0 0.4rem; font-size: 0.9rem; }}
  .wp-board-col ul {{ list-style: none; margin: 0; padding: 0; }}
  .wp-board-count {{ opacity: 0.7; font-weight: 400; }}
  li.wp-card {{ background: var(--brand-bg); border: 1px solid var(--brand-border); border-radius: var(--brand-radius-sm); padding: 0.35rem 0.45rem; margin-bottom: 0.35rem; font-size: 0.85rem; }}
  table.wp-calendar {{ border-collapse: collapse; width: 100%; table-layout: fixed; }}
  table.wp-calendar th, table.wp-calendar td {{ border: 1px solid var(--brand-border); vertical-align: top; padding: 0.25rem; font-size: 0.8rem; }}
  table.wp-calendar td {{ height: 4.5rem; overflow: hidden; }}
  table.wp-calendar ul {{ list-style: none; margin: 0.2rem 0 0; padding: 0; }}
  .empty {{ padding: 3rem 1rem; text-align: center; color: var(--brand-muted); }}
  .breadcrumb {{ margin: 0; padding: 0.6rem 1.25rem 0; font-size: 0.85rem; }}
  .breadcrumb .edit-link {{ margin-left: 0.25rem; }}
  .breadcrumb .watch-form {{ display: inline; margin: 0; }}
  .breadcrumb .watch-btn {{ font: inherit; padding: 0; border: none; background: none; color: var(--brand-link, inherit); text-decoration: underline; cursor: pointer; }}
  .ogar-form fieldset.form-fields {{ border: none; padding: 0; margin: 0 0 1rem; }}
  .ogar-form legend {{ font-weight: 700; font-size: 1.1rem; padding: 0; margin-bottom: 0.5rem; }}
  .ogar-form .form-field {{ margin-bottom: 0.85rem; display: flex; flex-direction: column; max-width: 32rem; }}
  .ogar-form label {{ font-weight: 600; font-size: 0.8rem; margin-bottom: 0.25rem; }}
  .ogar-form input, .ogar-form select, .ogar-form textarea {{
    font: inherit;
    padding: 0.4rem 0.5rem;
    border: 1px solid var(--brand-border);
    border-radius: var(--brand-radius-sm);
    background: var(--brand-card-bg);
    color: inherit;
  }}
  .ogar-form .hint {{ color: var(--brand-muted); font-size: 0.75rem; margin-top: 0.2rem; }}
  .ogar-form .form-actions {{ display: flex; gap: 0.75rem; align-items: center; margin-top: 1rem; }}
  .ogar-form .btn-primary {{
    background: var(--brand-accent); color: var(--brand-on-accent); border: none; border-radius: var(--brand-radius-sm);
    padding: 0.45rem 1rem; font-weight: 600; cursor: pointer;
  }}
  .ogar-list h2 {{ font-size: 1.05rem; margin: 0 0 0.75rem; }}
  table.list {{
    width: 100%;
    border-collapse: collapse;
    background: var(--brand-card-bg);
    box-shadow: var(--brand-elevation);
    border-radius: var(--brand-radius);
    overflow: hidden;
    font-size: 0.88rem;
  }}
  table.list th {{
    text-align: left;
    padding: 0.5rem 0.75rem;
    background: var(--brand-subtle-bg);
    color: var(--brand-muted);
    font-size: 0.72rem;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.03em;
    white-space: nowrap;
  }}
  table.list td {{ padding: 0.5rem 0.75rem; border-top: 1px solid var(--brand-border); vertical-align: middle; }}
  table.list th.checkbox, table.list td.checkbox, table.list th.buttons, table.list td.buttons {{ width: 1%; }}
  tr.group td {{
    background: var(--brand-subtle-bg);
    font-weight: 600;
    padding-top: 0.6rem;
    padding-bottom: 0.6rem;
  }}
  tr.group .badge {{
    display: inline-block;
    margin-left: 0.4rem;
    padding: 0 0.4rem;
    border-radius: 10px;
    background: var(--brand-side-bg);
    color: var(--brand-side-fg);
    font-size: 0.72rem;
    font-weight: 700;
  }}
  a {{ color: var(--brand-accent); text-decoration: none; }}
  :focus-visible {{ outline: 2px solid var(--brand-accent); outline-offset: 2px; }}
  header h1 {{ color: var(--brand-h1); }}
  a:hover {{ text-decoration: underline; }}
  .record-id {{ font-variant-numeric: tabular-nums; color: var(--brand-muted); }}
  .primary-link {{ font-weight: 600; }}
  .progress {{ position: relative; width: 100px; height: 10px; border-radius: 5px; background: var(--brand-subtle-bg); overflow: hidden; }}
  .progress .progress-bar {{ height: 100%; background: #36b37e; }}
  .progress .progress-label {{ position: absolute; left: 108px; top: -3px; font-size: 0.75rem; color: var(--brand-muted); }}
  td.nodata {{ text-align: center; color: var(--brand-muted); padding: 2rem; }}
  aside.sidemenu-region {{ background: var(--brand-side-bg); color: var(--brand-side-fg); padding: 0.75rem 0; min-height: 100%; }}
  nav.rail-tools {{ display: flex; flex-direction: column; align-items: center; gap: 0.5rem; padding: 0.25rem 0; }}
  nav.rail-tools a {{ display: flex; align-items: center; justify-content: center; width: 44px; height: 44px; border-radius: var(--brand-radius-sm); color: var(--brand-side-fg); font-size: 1.25rem; }}
  nav.rail-tools a:hover {{ background: var(--brand-side-hover); text-decoration: none; }}
  .sidemenu ul {{ list-style: none; margin: 0; padding: 0; }}
  .sidemenu-primary a {{ display: block; padding: 0.5rem 1.25rem; color: var(--brand-side-fg); font-weight: 600; }}
  .sidemenu-primary a:hover {{ background: var(--brand-side-hover); text-decoration: none; }}
  .sidemenu-primary a[aria-current="page"] {{ background: var(--brand-side-hover); box-shadow: inset 3px 0 0 var(--brand-accent); }}
  .sidemenu-soon-label {{ padding: 0.75rem 1.25rem 0.25rem; font-size: 0.68rem; text-transform: uppercase; letter-spacing: 0.04em; color: var(--brand-side-fg); opacity: 0.6; }}
  .sidemenu-soon li span {{ display: block; padding: 0.35rem 1.25rem; color: var(--brand-side-fg); opacity: 0.45; font-size: 0.85rem; cursor: not-allowed; }}
  footer.page-footer {{ padding: 0.75rem 1.5rem; background: var(--brand-side-bg); color: var(--brand-side-fg); opacity: 0.9; font-size: 0.75rem; }}
{phone_css}</style>
</head>
<body>
<div class="a2-shell">{header}<div class="a2-body {mode}">{left_menu}<div class="{center}">{body_html}</div>{right_menu}</div>{footer}</div>
</body>
</html>"#,
        html_lang = crate::i18n::html_lang(),
        zones_css = ZONES_CSS,
        body_grid = body_grid_css(regions),
        phone_css = PHONE_CSS,
        brand_vars = crate::brand::current().css_vars(),
        mode = LayoutMode::MainWide.class(),
        center = center_class,
        header = header_region,
        left_menu = left_menu_region,
        right_menu = right_menu_region,
        footer = footer_region,
    )
}

/// The top-nav link list, built from [`nav::menu()`] — every link the
/// menu carries is guaranteed routable (see nav's own
/// `menu_targets_are_all_routable` test), so a page can never link to
/// a 404 through here.
fn topnav_menu_links() -> String {
    nav::menu()
        .iter()
        .map(|(label, href)| format!("<a href=\"{href}\">{}</a>", esc(nav::menu_label(label))))
        .collect::<String>()
}

#[cfg(test)]
mod executed_db;

#[cfg(test)]
mod tests {
    use super::*;

    /// Pages use the shared main-wide layout: 210px nav, the center, a 70px
    /// quick-menu rail (1920 = 210 + 2 x 820 + 70). No page-local column
    /// override while the side menu renders; without it the center does not
    /// fall into the 210px slot.
    #[test]
    fn pages_use_the_main_wide_layout_and_own_no_columns_while_the_menu_renders() {
        let html = page_shell("t", "<p>x</p>");
        assert!(
            html.contains("<div class=\"a2-body mode-main-wide\">"),
            "{html}"
        );
        assert!(html.contains(
            ".a2-body.mode-main-wide { grid-template-columns: 210px minmax(0, 1fr) 70px; }"
        ));
        let default = body_grid_css(&layout::default_region_mask());
        assert!(
            !default.contains("grid-template-columns: 210px"),
            "{default}"
        );
        assert!(!default.contains("270px"), "{default}");

        let no_left = body_grid_css(&layout::region_mask(&["global", "header", "main"]));
        assert!(
            no_left.contains(
                ".a2-body.mode-main-wide { grid-template-columns: minmax(0, 1fr) 70px; }"
            ),
            "{no_left}"
        );
    }

    /// Colour literals in a stylesheet fragment: hex (3, 4, 6 or 8 digits),
    /// colour functions, and common named colours used as a value.
    fn fixed_colours(css: &str) -> Vec<String> {
        let mut out = Vec::new();
        let b = css.as_bytes();
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'#' {
                let n = b[i + 1..]
                    .iter()
                    .take_while(|c| c.is_ascii_hexdigit())
                    .count();
                let end = i + 1 + n;
                let boundary = b.get(end).is_none_or(|c| !c.is_ascii_alphanumeric());
                if matches!(n, 3 | 4 | 6 | 8) && boundary {
                    out.push(css[i..end].to_string());
                }
                i = end.max(i + 1);
                continue;
            }
            i += 1;
        }
        for f in [
            "rgba(", "rgb(", "hsla(", "hsl(", "hwb(", "lab(", "lch(", "oklab(", "oklch(", "color(",
        ] {
            let mut rest = css;
            while let Some(p) = rest.find(f) {
                let before = rest[..p].chars().last();
                if !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '-') {
                    out.push(f.to_string());
                }
                rest = &rest[p + f.len()..];
            }
        }
        for name in [
            "white", "black", "red", "blue", "green", "gray", "grey", "silver", "navy",
        ] {
            for sep in [":", ": "] {
                for end in [";", " ", "}"] {
                    if css.contains(&format!("{sep}{name}{end}"))
                        && !out.contains(&name.to_string())
                    {
                        out.push(name.to_string());
                    }
                }
            }
        }
        out
    }

    /// The page renders with the brand: its tokens are declared, and the
    /// stylesheet uses them instead of fixed colours (the progress bar's status
    /// green is the one colour that is not part of the identity).
    #[test]
    fn the_page_uses_the_brand_tokens_and_no_fixed_colours() {
        let html = page_shell("t", "<p>x</p>");
        assert!(html.contains("--brand-accent: #c8102e;"), "{html}");
        assert!(html.contains("nav.topnav {") || html.contains("nav.topnav{"));
        assert!(html.contains("background: var(--brand-side-bg);"));
        assert!(html.contains("class=\"topnav-brand\">OpenProject RS</a>"));
        let style = &html[html.find("<style>").unwrap()..html.find("</style>").unwrap()];
        // Scan only op-server's own rules: after the shared zones and the brand
        // declarations, which are the only places colour values may appear.
        let vars = crate::brand::current().css_vars();
        let ours = &style[style.find(&vars).expect("brand vars emitted") + vars.len()..];
        let fixed: Vec<String> = fixed_colours(ours)
            .into_iter()
            .filter(|c| c != "#36b37e")
            .collect();
        assert!(
            fixed.is_empty(),
            "fixed colours outside the brand: {fixed:?}"
        );
        // The scanner itself sees every form it claims to.
        assert_eq!(
            fixed_colours(
                "a{color:#fff} b{color:#ffff} c{background:rgba(0,0,0,.1)} d{color:hsl(1,2%,3%)} e{color: white;} f{color:#36b37e}"
            ),
            ["#fff", "#ffff", "#36b37e", "rgba(", "hsl(", "white"]
        );
    }

    /// At phone width the body is one block: the side menu stacks above the
    /// center instead of being hidden (zammad-rs's rule), only the right rail
    /// is hidden, and the rule comes after `ZONES_CSS` so it overrides the
    /// shared grid.
    #[test]
    fn a_phone_width_page_stacks_the_side_menu_and_the_override_follows_the_shared_grid() {
        let html = page_shell("t", "<p>x</p>");
        let at = html
            .find("@media (max-width: 640px) { .a2-body")
            .expect("phone rule present");
        let phone = &html[at..at + html[at..].find("}\n").expect("rule ends") + 1];
        assert!(
            phone.contains(".a2-body, .a2-body.mode-main-wide { display: block; }"),
            "{phone}"
        );
        assert!(
            phone.contains("aside.sidemenu-region.rightmenu { display: none; }"),
            "{phone}"
        );
        // The side menu itself is never hidden at phone width.
        assert!(
            !phone.contains("aside.sidemenu-region { display: none"),
            "{phone}"
        );
        assert!(
            !phone.contains("aside.sidemenu-region{display:none"),
            "{phone}"
        );
        // The overrides must come after the theme's own side-menu rules (same
        // specificity), or the theme's padding and min-height win on phones.
        for theme_rule in [
            "aside.sidemenu-region { background",
            ".sidemenu-primary a { display: block",
        ] {
            let theme = html.find(theme_rule).expect("theme rule present");
            assert!(at > theme, "the phone rule must follow `{theme_rule}`");
        }
        let zones = html.find(ZONES_CSS).expect("shared grid present");
        let ours = at;
        assert!(
            ours > zones,
            "the override must come after the shared grid to win"
        );
    }
    use chrono::Utc;

    fn status(id: i64, name: &str, position: i32) -> StatusRow {
        StatusRow {
            id,
            name: name.to_string(),
            is_closed: false,
            is_default: false,
            is_readonly: false,
            position,
            default_done_ratio: 0,
            color_id: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn work_package(
        id: i64,
        subject: &str,
        project_id: i64,
        status_id: i64,
        done_ratio: i32,
    ) -> op_db::work_packages::WorkPackageRow {
        op_db::work_packages::WorkPackageRow {
            id,
            subject: subject.to_string(),
            description: None,
            project_id,
            type_id: 1,
            status_id,
            priority_id: None,
            author_id: 1,
            assigned_to_id: None,
            responsible_id: None,
            start_date: None,
            due_date: None,
            estimated_hours: None,
            done_ratio,
            parent_id: None,
            version_id: None,
            category_id: None,
            lock_version: 1,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn project(id: i64, name: &str) -> ProjectRow {
        ProjectRow {
            id,
            name: name.to_string(),
            description: None,
            identifier: name.to_lowercase(),
            public: true,
            parent_id: None,
            lft: 1,
            rgt: 2,
            active: true,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    /// Proves the render path works end-to-end without a DB: fake
    /// Status/WorkPackage/Project rows in, HTML containing a subject and
    /// a group (status) label out.
    #[test]
    fn render_board_groups_by_status_and_renders_subjects() {
        let statuses = vec![status(1, "New", 1), status(2, "In Progress", 2)];
        let wps = vec![
            work_package(101, "Fix the login bug", 10, 1, 0),
            work_package(102, "Write the board page", 10, 2, 40),
        ];
        let projects = vec![project(10, "Nexgen")];

        let html = render_board(&statuses, &wps, &projects, None);

        assert!(html.contains("Fix the login bug"), "{html}");
        assert!(html.contains("Write the board page"), "{html}");
        assert!(html.contains("In Progress"), "{html}");
        assert!(html.contains("New"), "{html}");
        assert!(html.contains("Nexgen"), "{html}");
    }

    /// `?sort=subject:asc|desc` orders each status column by subject,
    /// case-folded; without it the column stays in id order.
    #[test]
    fn the_board_sorts_each_status_column_by_subject_when_asked() {
        let statuses = vec![status(1, "New", 1)];
        let wps = vec![
            work_package(101, "beta", 10, 1, 0),
            work_package(102, "Alpha", 10, 1, 0),
            work_package(103, "gamma", 10, 1, 0),
        ];
        let projects = vec![project(10, "Nexgen")];
        let order = |html: &str| -> Vec<usize> {
            ["Alpha", "beta", "gamma"]
                .iter()
                .map(|t| html.find(t).expect("subject rendered"))
                .collect()
        };
        let asc = order(&render_board(&statuses, &wps, &projects, Some(true)));
        assert!(asc[0] < asc[1] && asc[1] < asc[2], "{asc:?}");
        let desc = order(&render_board(&statuses, &wps, &projects, Some(false)));
        assert!(desc[0] > desc[1] && desc[1] > desc[2], "{desc:?}");
        // No sort: id order (beta 101, Alpha 102, gamma 103).
        let none = order(&render_board(&statuses, &wps, &projects, None));
        assert!(none[1] < none[0] && none[0] < none[2], "{none:?}");
    }

    #[test]
    fn a_sort_query_names_its_column_and_direction() {
        let q = |v: &str| HashMap::from([("sort".to_string(), v.to_string())]);
        assert_eq!(sort_order(&q("subject:asc"), "subject"), Some(true));
        assert_eq!(sort_order(&q("subject:desc"), "subject"), Some(false));
        assert_eq!(
            sort_order(&q("name:asc"), "subject"),
            None,
            "another column"
        );
        assert_eq!(sort_order(&q("subject:sideways"), "subject"), None);
        assert_eq!(sort_order(&q("subject"), "subject"), None);
        assert_eq!(sort_order(&HashMap::new(), "subject"), None);
    }

    /// Equal keys keep their incoming order in both directions.
    #[test]
    fn a_text_sort_keeps_ties_in_order_both_ways() {
        let mut items = vec![(1, "b"), (2, "A"), (3, "a"), (4, "c")];
        sort_by_text(&mut items, true, |i| i.1.to_string());
        assert_eq!(items.iter().map(|i| i.0).collect::<Vec<_>>(), [2, 3, 1, 4]);
        let mut items = vec![(1, "b"), (2, "A"), (3, "a"), (4, "c")];
        sort_by_text(&mut items, false, |i| i.1.to_string());
        assert_eq!(items.iter().map(|i| i.0).collect::<Vec<_>>(), [4, 1, 2, 3]);
    }

    /// Fixture for the list tests: an open status (1), a closed one (2), one
    /// project, one type and one user.
    fn list_fixture() -> (Vec<StatusRow>, Vec<TypeRow>, Vec<UserRow>, Vec<ProjectRow>) {
        let mut closed = status(2, "Closed", 2);
        closed.is_closed = true;
        (
            vec![status(1, "New", 1), closed],
            vec![wp_type(1, "Task")],
            vec![user(5, "Ada", "Lovelace")],
            vec![project(10, "Nexgen")],
        )
    }

    fn render_list_for(
        wps: &[op_db::work_packages::WorkPackageRow],
        with_project: bool,
        sort: Option<bool>,
    ) -> String {
        let (statuses, types, users, projects) = list_fixture();
        let names = WpListNames {
            statuses: &statuses,
            types: &types,
            users: &users,
            projects: &projects,
            priorities: &[],
        };
        render_wp_list(wps, &names, with_project, sort)
    }

    /// The dual-page fixture: statuses New (1), In progress (3) and Closed (2),
    /// projects Alpha (11) and Nexgen (10).
    fn dual_tables() -> WpListTables {
        let (mut statuses, types, users, mut projects) = list_fixture();
        statuses.push(status(3, "In progress", 3));
        projects.push(project(11, "Alpha"));
        WpListTables {
            statuses,
            types,
            users,
            projects,
            priorities: vec![],
        }
    }

    /// The two planes of the global list for `wps`, as the handler builds them.
    /// The navigator's folder tree, without the sort control above it.
    fn tree_of(nav: &str) -> String {
        nav[nav.find("data-wp-nav=\"folders\"").expect("folder tree")..].to_string()
    }

    fn dual_planes(
        wps: &[op_db::work_packages::WorkPackageRow],
        scope: &WpNavScope<'_>,
        open: Option<i64>,
        sort: Option<bool>,
    ) -> (String, String) {
        let tables = dual_tables();
        let names = tables.names();
        (
            render_wp_navigator(
                wps,
                &names,
                scope,
                open,
                sort,
                &WpPaneView {
                    pane: WpPane::Status,
                    month: None,
                },
            ),
            render_wp_preview(
                wps,
                &names,
                scope,
                open,
                sort,
                &WpPaneView {
                    pane: WpPane::Status,
                    month: None,
                },
            ),
        )
    }

    /// The right plane of the global list with nothing selected, for a pane request.
    fn pane_preview(
        wps: &[op_db::work_packages::WorkPackageRow],
        query: &[(&str, &str)],
        sort: Option<bool>,
    ) -> String {
        let tables = dual_tables();
        let names = tables.names();
        let q: HashMap<String, String> = query
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        render_wp_preview(wps, &names, &GLOBAL, None, sort, &pane_view(&q))
    }

    fn due(
        mut w: op_db::work_packages::WorkPackageRow,
        y: i32,
        m: u32,
        d: u32,
    ) -> op_db::work_packages::WorkPackageRow {
        w.due_date = chrono::NaiveDate::from_ymd_opt(y, m, d);
        w
    }

    /// The pane param picks the overview; absent or unknown is the status table.
    #[test]
    fn the_pane_param_defaults_to_status_and_unknown_is_status() {
        let rows = dual_rows();
        for q in [vec![], vec![("pane", "bogus")], vec![("pane", "status")]] {
            let html = pane_preview(&rows, &q, None);
            assert!(html.contains("data-pane=\"status\""), "{html}");
            assert!(html.contains("wp-status-overview"), "{html}");
        }
        let board = pane_preview(&rows, &[("pane", "board")], None);
        assert!(board.contains("data-pane=\"board\""), "{board}");
        assert!(!board.contains("wp-status-overview"), "{board}");
        let cal = pane_preview(&rows, &[("pane", "calendar")], None);
        assert!(cal.contains("data-pane=\"calendar\""), "{cal}");
    }

    /// The tabs keep the sort, mark the current pane, and a selected work
    /// package shows no tabs (the detail replaces the overview).
    #[test]
    fn the_pane_tabs_preserve_sort_and_mark_the_current_one() {
        let html = pane_preview(&dual_rows(), &[("pane", "board")], Some(true));
        assert!(
            html.contains("<a href=\"/work_packages?pane=status&amp;sort=subject:asc\">Status</a>"),
            "{html}"
        );
        assert!(
            html.contains(
                "<a href=\"/work_packages?pane=board&amp;sort=subject:asc\" aria-current=\"true\">Board</a>"
            ),
            "{html}"
        );
        assert!(
            html.contains(
                "<a href=\"/work_packages?pane=calendar&amp;sort=subject:asc\">Calendar</a>"
            ),
            "{html}"
        );
        assert_eq!(html.matches("aria-current").count(), 1, "{html}");
        let plain = pane_preview(&dual_rows(), &[], None);
        assert!(
            plain.contains("<a href=\"/work_packages?pane=board\">Board</a>"),
            "{plain}"
        );
        let (_, detail) = dual_planes(&dual_rows(), &GLOBAL, Some(101), None);
        assert!(!detail.contains("wp-pane-tabs"), "{detail}");
    }

    /// One column per open status in position order (an empty one included);
    /// cards select with `open=`, keep the pane and the sort and show assignee and due date.
    #[test]
    fn the_board_has_a_column_per_status_in_position_order_with_linked_cards() {
        let mut a = work_package(101, "Parent task", 10, 3, 0);
        a.assigned_to_id = Some(1);
        let a = due(a, 2026, 12, 24);
        let rows = vec![a, work_package(102, "Alpha task", 11, 3, 0)];
        let html = pane_preview(&rows, &[("pane", "board")], Some(false));
        // New (position 1) is empty, In progress (3) holds both; Closed has no column.
        let new = html.find("data-status=\"1\"").expect("New column");
        let prog = html.find("data-status=\"3\"").expect("In progress column");
        assert!(new < prog, "{html}");
        assert_eq!(html.matches("wp-board-col").count(), 2, "{html}");
        assert!(
            html.contains("New <span class=\"wp-board-count\">0</span>"),
            "{html}"
        );
        assert!(
            html.contains("In progress <span class=\"wp-board-count\">2</span>"),
            "{html}"
        );
        assert!(
            html.contains(
                "<a href=\"/work_packages?open=101&amp;pane=board&amp;sort=subject:desc\">#101 Parent task</a>"
            ),
            "{html}"
        );
        assert!(html.contains("due 2026-12-24"), "{html}");
        assert!(!html.contains("Closed"), "{html}");
    }

    /// A card subject is escaped.
    #[test]
    fn a_board_card_subject_is_escaped() {
        let rows = vec![work_package(301, "<b>x</b>", 10, 1, 0)];
        let html = pane_preview(&rows, &[("pane", "board")], None);
        assert!(!html.contains("<b>x"), "{html}");
        assert!(html.contains("&lt;b&gt;x&lt;/b&gt;"), "{html}");
    }

    /// The calendar puts a work package on its due day, starts weeks on Monday and
    /// pages by `month=` with links that keep the pane and the sort.
    #[test]
    fn the_calendar_places_due_work_packages_monday_first_and_pages_by_month() {
        let rows = vec![
            due(work_package(101, "Ship it", 10, 1, 0), 2026, 12, 24),
            work_package(102, "No date", 10, 1, 0),
        ];
        let html = pane_preview(&rows, &[("pane", "calendar")], Some(true));
        // No month given: the earliest due date's month.
        assert!(html.contains("<strong>December 2026</strong>"), "{html}");
        let header = html.find(">Mon<").expect("Monday header");
        assert!(header < html.find(">Sun<").unwrap(), "{html}");
        // 2026-12-24 is a Thursday; the cell holds the select link, no other cell does.
        let cell = html.find("data-date=\"2026-12-24\"").expect("due cell");
        let end = cell + html[cell..].find("</td>").unwrap();
        assert!(
            html[cell..end]
                .contains("href=\"/work_packages?open=101&amp;pane=calendar&amp;sort=subject:asc\">#101 Ship it"),
            "{html}"
        );
        assert_eq!(html.matches("#101 Ship it").count(), 1, "{html}");
        assert!(!html.contains("No date"), "{html}");
        // December 2026 starts on a Tuesday: one leading pad cell, 31 day cells.
        assert_eq!(html.matches("data-date=").count(), 31, "{html}");
        assert!(
            html.contains("<tr><td class=\"wp-cal-pad\"></td><td data-date=\"2026-12-01\">"),
            "{html}"
        );
        assert!(
            html.contains(
                "href=\"/work_packages?pane=calendar&amp;month=2026-11&amp;sort=subject:asc\">← Previous"
            ),
            "{html}"
        );
        assert!(
            html.contains(
                "href=\"/work_packages?pane=calendar&amp;month=2027-01&amp;sort=subject:asc\">Next →"
            ),
            "{html}"
        );
        // An explicit month shows that month (and not the due one); junk falls back.
        let jan = pane_preview(&rows, &[("pane", "calendar"), ("month", "2027-01")], None);
        assert!(jan.contains("<strong>January 2027</strong>"), "{jan}");
        assert!(!jan.contains("#101 Ship it"), "{jan}");
        let junk = pane_preview(&rows, &[("pane", "calendar"), ("month", "2027-13")], None);
        assert!(junk.contains("<strong>December 2026</strong>"), "{junk}");
    }

    /// Without any due date there is a note and no grid.
    #[test]
    fn the_calendar_without_due_dates_shows_a_note_and_no_grid() {
        let html = pane_preview(&dual_rows(), &[("pane", "calendar")], None);
        assert!(
            html.contains("No work package in this list has a due date."),
            "{html}"
        );
        assert!(!html.contains("wp-calendar"), "{html}");
    }

    /// A card shows the assignee's full name, not the id.
    #[test]
    fn a_card_shows_the_assignees_full_name() {
        let mut w = work_package(101, "Task", 10, 1, 0);
        w.assigned_to_id = Some(5);
        let html = pane_preview(&[w], &[("pane", "board")], None);
        assert!(html.contains("<small>Ada Lovelace</small>"), "{html}");
        assert!(!html.contains("#5"), "{html}");
    }

    /// A status the lookup does not hold is a column named `#id`, so the columns
    /// still add up to the list.
    #[test]
    fn a_status_missing_from_the_lookup_is_a_column_named_by_its_id() {
        let rows = vec![work_package(101, "Lost", 10, 99, 0)];
        let html = pane_preview(&rows, &[("pane", "board")], None);
        assert!(
            html.contains("#99 <span class=\"wp-board-count\">1</span>"),
            "{html}"
        );
        assert!(html.contains("data-status=\"99\""), "{html}");
        assert!(html.contains("#101 Lost"), "{html}");
    }

    /// February 2028 (a leap year) has 29 date cells.
    #[test]
    fn february_of_a_leap_year_has_29_date_cells() {
        let rows = vec![due(work_package(101, "Leap", 10, 1, 0), 2028, 2, 10)];
        let html = pane_preview(&rows, &[("pane", "calendar")], None);
        assert!(html.contains("<strong>February 2028</strong>"), "{html}");
        assert_eq!(html.matches("data-date=").count(), 29, "{html}");
        assert!(html.contains("data-date=\"2028-02-29\""), "{html}");
        assert!(!html.contains("data-date=\"2028-03-01\""), "{html}");
    }

    /// A month that starts on a Monday (June 2026) has no leading pad cell.
    #[test]
    fn a_month_starting_on_monday_has_no_leading_pad_cell() {
        let rows = vec![due(work_package(101, "Mon", 10, 1, 0), 2026, 6, 15)];
        let html = pane_preview(&rows, &[("pane", "calendar")], None);
        assert!(
            html.contains("<tbody><tr><td data-date=\"2026-06-01\">"),
            "{html}"
        );
        assert_eq!(html.matches("data-date=").count(), 30, "{html}");
    }

    /// Only `YYYY-MM` of ASCII digits, year 1..=9999, month 1..=12 is a month.
    #[test]
    fn a_month_is_strictly_four_digits_dash_two_digits_in_range() {
        let ok = |s: &str| parse_month(s).map(|d| d.format("%Y-%m").to_string());
        assert_eq!(ok("2026-12").as_deref(), Some("2026-12"));
        assert_eq!(ok("0001-01").as_deref(), Some("0001-01"));
        assert_eq!(ok("9999-12").as_deref(), Some("9999-12"));
        for bad in [
            "+202-01",
            "2026-+1",
            "0000-01",
            "2026-13",
            "2026-00",
            "2026-1",
            "202-001",
            " 202-01",
            "2026-1 ",
            "20261-1",
            "",
            "2026",
            "2026-01-01",
        ] {
            assert_eq!(parse_month(bad), None, "{bad:?}");
        }
        // A rejected month falls back to the earliest due date's month.
        let rows = vec![due(work_package(101, "Ship", 10, 1, 0), 2026, 12, 24)];
        for bad in ["+202-01", "2026-+1", "0000-01", "2026-13"] {
            let html = pane_preview(&rows, &[("pane", "calendar"), ("month", bad)], None);
            assert!(
                html.contains("<strong>December 2026</strong>"),
                "{bad}: {html}"
            );
        }
    }

    /// Previous/Next are offered only when the target year is within 1..=9999.
    #[test]
    fn paging_stops_at_the_year_bounds() {
        let rows = vec![due(work_package(101, "Ship", 10, 1, 0), 2026, 12, 24)];
        let first = pane_preview(&rows, &[("pane", "calendar"), ("month", "0001-01")], None);
        assert!(first.contains("<strong>January 0001</strong>"), "{first}");
        assert!(!first.contains("← Previous"), "{first}");
        assert!(first.contains("month=0001-02\">Next →"), "{first}");
        let last = pane_preview(&rows, &[("pane", "calendar"), ("month", "9999-12")], None);
        assert!(last.contains("<strong>December 9999</strong>"), "{last}");
        assert!(!last.contains("Next →"), "{last}");
        assert!(last.contains("month=9999-11\">← Previous"), "{last}");
    }

    /// Board cards and calendar entries follow the requested sort.
    #[test]
    fn the_board_and_the_calendar_follow_the_requested_sort() {
        let rows = vec![
            due(work_package(101, "beta", 10, 1, 0), 2026, 12, 24),
            due(work_package(102, "Alpha", 10, 1, 0), 2026, 12, 24),
            due(work_package(103, "gamma", 10, 1, 0), 2026, 12, 24),
        ];
        let order = |html: &str| -> Vec<usize> {
            ["#102 Alpha", "#101 beta", "#103 gamma"]
                .iter()
                .map(|t| html.find(t).expect("subject rendered"))
                .collect()
        };
        for pane in ["board", "calendar"] {
            let asc = order(&pane_preview(&rows, &[("pane", pane)], Some(true)));
            assert!(asc[0] < asc[1] && asc[1] < asc[2], "{pane} asc {asc:?}");
            let desc = order(&pane_preview(&rows, &[("pane", pane)], Some(false)));
            assert!(
                desc[0] > desc[1] && desc[1] > desc[2],
                "{pane} desc {desc:?}"
            );
            // No sort: newest id first (gamma 103, Alpha 102, beta 101).
            let none = order(&pane_preview(&rows, &[("pane", pane)], None));
            assert!(
                none[2] < none[0] && none[0] < none[1],
                "{pane} none {none:?}"
            );
        }
    }

    fn nav_for(query: &[(&str, &str)], open: Option<i64>, sort: Option<bool>) -> String {
        let tables = dual_tables();
        let names = tables.names();
        let q: HashMap<String, String> = query
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        render_wp_navigator(&dual_rows(), &names, &GLOBAL, open, sort, &pane_view(&q))
    }

    /// On the board or the calendar the sort control stays there (and keeps the
    /// calendar's month and the selection); the tree links carry no `pane`.
    #[test]
    fn the_sort_control_keeps_the_overview() {
        let board = nav_for(&[("pane", "board")], None, Some(true));
        assert!(
            board.contains("<a href=\"/work_packages?pane=board\">Newest</a>"),
            "{board}"
        );
        assert!(
            board.contains(
                "<a href=\"/work_packages?pane=board&amp;sort=subject:asc\" aria-current=\"true\">Subject A–Z</a>"
            ),
            "{board}"
        );
        assert!(
            board.contains(
                "<a href=\"/work_packages?pane=board&amp;sort=subject:desc\">Subject Z–A</a>"
            ),
            "{board}"
        );
        let cal = nav_for(
            &[("pane", "calendar"), ("month", "2026-11")],
            Some(101),
            None,
        );
        assert!(
            cal.contains(
                "<a href=\"/work_packages?open=101&amp;pane=calendar&amp;month=2026-11&amp;sort=subject:desc\">Subject Z–A</a>"
            ),
            "{cal}"
        );
        // The status pane adds nothing.
        let status = nav_for(&[], None, None);
        assert!(!status.contains("pane="), "{status}");
        // Navigator tree links never carry the pane.
        let tree = tree_of(&board);
        assert!(!tree.contains("pane="), "{tree}");
        assert!(
            tree.contains("<a href=\"/work_packages?open=101&amp;sort=subject:asc\">"),
            "{tree}"
        );
    }

    /// Board cards and calendar entries carry the pane (and the calendar's month)
    /// with `open`.
    #[test]
    fn select_links_on_the_overviews_carry_the_pane_and_month() {
        let rows = vec![due(work_package(101, "Ship", 10, 1, 0), 2026, 12, 24)];
        let board = pane_preview(&rows, &[("pane", "board")], None);
        assert!(
            board.contains("href=\"/work_packages?open=101&amp;pane=board\">#101 Ship"),
            "{board}"
        );
        let cal = pane_preview(
            &rows,
            &[("pane", "calendar"), ("month", "2026-12")],
            Some(true),
        );
        assert!(
            cal.contains(
                "href=\"/work_packages?open=101&amp;pane=calendar&amp;month=2026-12&amp;sort=subject:asc\">#101 Ship"
            ),
            "{cal}"
        );
    }

    fn preview_open(query: &[(&str, &str)], open: i64, sort: Option<bool>) -> String {
        let tables = dual_tables();
        let names = tables.names();
        let q: HashMap<String, String> = query
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        render_wp_preview(
            &dual_rows(),
            &names,
            &GLOBAL,
            Some(open),
            sort,
            &pane_view(&q),
        )
    }

    /// A selection made from the board or the calendar has a link back to it that
    /// keeps the scope, the sort and the month; from the status overview it has none.
    #[test]
    fn the_detail_leads_back_to_the_overview_it_came_from() {
        let board = preview_open(&[("pane", "board")], 101, Some(true));
        assert!(
            board
                .contains("<a href=\"/work_packages?pane=board&amp;sort=subject:asc\">← Board</a>"),
            "{board}"
        );
        assert!(board.contains("data-wp-preview=\"detail\""), "{board}");
        let cal = preview_open(
            &[("pane", "calendar"), ("month", "2026-11")],
            101,
            Some(false),
        );
        assert!(
            cal.contains(
                "<a href=\"/work_packages?pane=calendar&amp;month=2026-11&amp;sort=subject:desc\">← Calendar</a>"
            ),
            "{cal}"
        );
        let status = preview_open(&[], 101, Some(true));
        assert!(!status.contains("wp-back"), "{status}");
        // The back link is relative to the scope's own list route.
        let tables = dual_tables();
        let names = tables.names();
        let scoped = WpNavScope {
            base_href: "/projects/10/work_packages",
            only_project: Some(10),
        };
        let q = HashMap::from([("pane".to_string(), "board".to_string())]);
        let own = render_wp_preview(
            &dual_rows(),
            &names,
            &scoped,
            Some(101),
            None,
            &pane_view(&q),
        );
        assert!(
            own.contains("<a href=\"/projects/10/work_packages?pane=board\">← Board</a>"),
            "{own}"
        );
    }

    const GLOBAL: WpNavScope<'static> = WpNavScope {
        base_href: "/work_packages",
        only_project: None,
    };

    fn dual_rows() -> Vec<op_db::work_packages::WorkPackageRow> {
        let mut child = work_package(103, "Child task", 10, 3, 0);
        child.parent_id = Some(101);
        vec![
            work_package(101, "Parent task", 10, 1, 0),
            work_package(102, "Alpha task", 11, 1, 0),
            child,
            work_package(104, "Finished task", 10, 2, 100),
        ]
    }

    /// The page body is the shared two-pane centre: `.a2-duo` holding exactly two
    /// planes, and the 70px rail aside beside it.
    #[test]
    fn the_dual_page_has_an_a2_duo_centre_with_two_planes_and_the_rail() {
        let html = page_shell_duo_at("/work_packages", "t", "<p>one</p>", "<p>two</p>", "");
        assert!(
            html.contains("<div class=\"region-center a2-duo\">"),
            "{html}"
        );
        assert_eq!(html.matches("class=\"plane\"").count(), 2, "{html}");
        assert!(html.contains("data-plane=\"1\"><p>one</p>"), "{html}");
        assert!(html.contains("data-plane=\"2\"><p>two</p>"), "{html}");
        assert!(
            html.contains("region-right_panel sidemenu-region rightmenu\" data-region=\"rail\""),
            "{html}"
        );
        assert!(html.contains("<div class=\"a2-body mode-main-wide\">"));
        // A plain page stays a single-centre page.
        let plain = page_shell("t", "<p>x</p>");
        assert!(!plain.contains("a2-duo\""), "{plain}");
        assert!(!plain.contains("data-region=\"rail\""), "{plain}");
    }

    /// Projects are folders: the one holding the selected work package is open
    /// (📂), the others closed (📁). Without a selection none is open.
    #[test]
    fn projects_render_as_folders_and_the_selected_one_is_open() {
        let rows = dual_rows();
        let (nav, _) = dual_planes(&rows, &GLOBAL, Some(102), None);
        assert!(nav.contains("📂 Alpha"), "{nav}");
        assert!(nav.contains("📁 Nexgen"), "{nav}");
        let (none, _) = dual_planes(&rows, &GLOBAL, None, None);
        assert!(
            none.contains("📁 Alpha") && none.contains("📁 Nexgen"),
            "{none}"
        );
        assert!(
            !none.contains("📂 Alpha") && !none.contains("📂 Nexgen"),
            "{none}"
        );
        // The per-project list has its one folder open.
        let scoped = WpNavScope {
            base_href: "/projects/10/work_packages",
            only_project: Some(10),
        };
        let (own, _) = dual_planes(&rows, &scoped, None, None);
        assert!(own.contains("📂 Nexgen") && !own.contains("Alpha"), "{own}");
    }

    /// A child work package is nested under its parent (deeper `data-depth`,
    /// listed right after it); a closed work package is not listed at all.
    #[test]
    fn a_child_work_package_is_nested_under_its_parent() {
        let (nav, _) = dual_planes(&dual_rows(), &GLOBAL, None, None);
        let parent = nav.find("#101 Parent task").expect("parent listed");
        let child = nav.find("#103 Child task").expect("child listed");
        assert!(parent < child, "{nav}");
        assert!(nav.contains("data-depth=\"0\" style=\"padding-left: 0rem\"><a href=\"/work_packages?open=101\">📁 #101"), "{nav}");
        assert!(nav.contains("data-depth=\"1\" style=\"padding-left: 1.25rem\"><a href=\"/work_packages?open=103\">📄 #103"), "{nav}");
        // The child sits between its parent and the parent folder's next root.
        let mut rows = dual_rows();
        rows.push(work_package(106, "Second root", 10, 1, 0));
        let (nav2, _) = dual_planes(&rows, &GLOBAL, None, None);
        let (p2, c2, r2) = (
            nav2.find("#101 Parent task").unwrap(),
            nav2.find("#103 Child task").unwrap(),
            nav2.find("#106 Second root").unwrap(),
        );
        assert!(
            (p2 < c2 && c2 < r2) || (r2 < p2 && p2 < c2),
            "the child follows its parent directly: {nav2}"
        );
        assert!(
            !(p2 < r2 && r2 < c2),
            "another root sits between parent and child: {nav2}"
        );
        assert!(!nav.contains("Finished task"), "{nav}");
        // A parent outside the list (closed, other project) makes the child a root.
        let mut orphan = work_package(105, "Orphan", 10, 1, 0);
        orphan.parent_id = Some(104);
        let (nav, _) = dual_planes(&[orphan], &GLOBAL, None, None);
        assert!(nav.contains("data-depth=\"0\""), "{nav}");
    }

    /// The navigator offers the sort as links that keep the selection and mark
    /// the current one.
    #[test]
    fn the_navigator_offers_the_sort_and_keeps_the_selection() {
        let (nav, _) = dual_planes(&dual_rows(), &GLOBAL, Some(101), Some(true));
        assert!(
            nav.contains("<a href=\"/work_packages?open=101\">Newest</a>"),
            "{nav}"
        );
        assert!(
            nav.contains("<a href=\"/work_packages?open=101&amp;sort=subject:asc\" aria-current=\"true\">Subject A–Z</a>"),
            "{nav}"
        );
        assert!(
            nav.contains(
                "<a href=\"/work_packages?open=101&amp;sort=subject:desc\">Subject Z–A</a>"
            ),
            "{nav}"
        );
        let (plain, _) = dual_planes(&dual_rows(), &GLOBAL, None, None);
        assert!(
            plain.contains("<a href=\"/work_packages\" aria-current=\"true\">Newest</a>"),
            "{plain}"
        );
    }

    /// A parent cycle (a -> b -> a) and a self-parent neither hang nor drop or
    /// repeat a work package: each is listed exactly once.
    #[test]
    fn a_parent_cycle_lists_every_work_package_exactly_once() {
        let mut a = work_package(201, "Cycle A", 10, 1, 0);
        let mut b = work_package(202, "Cycle B", 10, 1, 0);
        let mut c = work_package(203, "Self parent", 10, 1, 0);
        a.parent_id = Some(202);
        b.parent_id = Some(201);
        c.parent_id = Some(203);
        let rows = vec![a, b, c, work_package(204, "Plain", 10, 1, 0)];
        for open in [None, Some(201), Some(203)] {
            let (nav, _) = dual_planes(&rows, &GLOBAL, open, None);
            for id in [201, 202, 203, 204] {
                assert_eq!(nav.matches(&format!("#{id} ")).count(), 1, "#{id}: {nav}");
            }
        }
    }

    /// Subjects and status names are escaped in both planes.
    #[test]
    fn the_navigator_and_overview_escape_names() {
        let rows = vec![work_package(301, "<script>x</script>", 10, 1, 0)];
        let (nav, overview) = dual_planes(&rows, &GLOBAL, None, None);
        assert!(!nav.contains("<script>"), "{nav}");
        assert!(nav.contains("&lt;script&gt;"), "{nav}");
        let (_, detail) = dual_planes(&rows, &GLOBAL, Some(301), None);
        assert!(
            !detail.contains("<script>") && !overview.contains("<script>"),
            "{detail}"
        );
    }

    /// `?open=<id>` puts that work package's detail in the right pane and marks
    /// its row; the right pane links to the full page.
    #[test]
    fn open_selects_the_row_and_shows_its_detail() {
        let (nav, preview) = dual_planes(&dual_rows(), &GLOBAL, Some(101), None);
        let nav = tree_of(&nav);
        assert_eq!(nav.matches("aria-current=\"true\"").count(), 1, "{nav}");
        let marked = nav.find("aria-current=\"true\"").unwrap();
        assert!(
            nav[marked..].starts_with("aria-current=\"true\">📂 #101"),
            "{nav}"
        );
        assert!(preview.contains("data-wp-preview=\"detail\""), "{preview}");
        assert!(preview.contains("Parent task"), "{preview}");
        assert!(
            preview.contains("<a href=\"/work_packages/101\">Open full page</a>"),
            "{preview}"
        );
    }

    /// With nothing selected the right pane counts the open work packages per
    /// open status (the closed status has no row).
    #[test]
    fn without_open_the_right_pane_counts_work_packages_per_status() {
        let (nav, preview) = dual_planes(&dual_rows(), &GLOBAL, None, None);
        let nav = tree_of(&nav);
        assert!(!nav.contains("aria-current"), "{nav}");
        assert!(
            preview.contains("data-wp-preview=\"overview\""),
            "{preview}"
        );
        assert!(
            preview.contains("<tr data-status=\"1\"><th scope=\"row\">New</th><td>2</td></tr>"),
            "{preview}"
        );
        assert!(
            preview.contains(
                "<tr data-status=\"3\"><th scope=\"row\">In progress</th><td>1</td></tr>"
            ),
            "{preview}"
        );
        assert!(!preview.contains("Closed"), "{preview}");
    }

    /// An `open` id that is not in the list (unknown, closed, other project) is
    /// not selected: the overview shows and nothing is marked.
    #[test]
    fn an_open_id_outside_the_list_shows_the_overview() {
        for outside in [999, 104] {
            let (nav, preview) = dual_planes(&dual_rows(), &GLOBAL, Some(outside), None);
            let nav = tree_of(&nav);
            assert!(!nav.contains("aria-current"), "{nav}");
            assert!(
                preview.contains("data-wp-preview=\"overview\""),
                "{preview}"
            );
        }
        assert_eq!(
            open_param(&HashMap::from([("open".into(), "x".into())])),
            None
        );
        assert_eq!(
            open_param(&HashMap::from([("open".into(), "7".into())])),
            Some(7)
        );
    }

    /// Every item link selects with `open=` and keeps the list's `sort`.
    #[test]
    fn navigator_links_carry_open_and_preserve_the_sort() {
        let rows = dual_rows();
        let (asc, _) = dual_planes(&rows, &GLOBAL, None, Some(true));
        assert!(
            asc.contains("href=\"/work_packages?open=102&amp;sort=subject:asc\""),
            "{asc}"
        );
        assert!(
            asc.contains("href=\"/work_packages?open=103&amp;sort=subject:asc\""),
            "{asc}"
        );
        let (desc, _) = dual_planes(&rows, &GLOBAL, None, Some(false));
        assert!(
            desc.contains("href=\"/work_packages?open=102&amp;sort=subject:desc\""),
            "{desc}"
        );
        let (plain, _) = dual_planes(&rows, &GLOBAL, None, None);
        let plain = tree_of(&plain);
        assert!(!plain.contains("sort="), "{plain}");
        let scoped = WpNavScope {
            base_href: "/projects/10/work_packages",
            only_project: Some(10),
        };
        let (own, _) = dual_planes(&rows, &scoped, None, Some(true));
        assert!(
            own.contains("href=\"/projects/10/work_packages?open=101&amp;sort=subject:asc\""),
            "{own}"
        );
    }

    /// At phone width the two panes stack, and the rule follows the theme rules.
    #[test]
    fn the_phone_rules_stack_the_duo_panes_after_the_theme() {
        let html = page_shell_duo_at("/work_packages", "t", "a", "b", "");
        let at = html.find("@media (max-width: 640px)").expect("phone rule");
        let phone = &html[at..at + html[at..].find("}\n").expect("rule ends") + 1];
        assert!(phone.contains(".a2-duo { display: block; }"), "{phone}");
        let theme = html
            .find(".plane + .plane { border-left: 1px solid")
            .expect("theme rule");
        assert!(at > theme, "the phone rule must follow the theme rules");
    }

    /// The default query is "all open": a package in a closed status is absent.
    /// The fixture holds a closed row, so removing the filter fails this test.
    #[test]
    fn the_work_package_list_keeps_only_open_packages() {
        let wps = vec![
            work_package(101, "Still open", 10, 1, 0),
            work_package(102, "Already finished", 10, 2, 100),
        ];
        let html = render_list_for(&wps, true, None);
        assert!(html.contains("Still open"), "{html}");
        assert!(!html.contains("Already finished"), "{html}");
    }

    /// Unassigned shows "—"; an assignee missing from the lookup shows "#id"
    /// and a known one their name, so a lookup gap never reads as unassigned.
    #[test]
    fn an_unknown_assignee_is_not_shown_as_unassigned() {
        let mut known = work_package(101, "Known assignee", 10, 1, 0);
        known.assigned_to_id = Some(5);
        let mut unknown = work_package(102, "Unknown assignee", 10, 1, 0);
        unknown.assigned_to_id = Some(999);
        let mut nobody = work_package(103, "Nobody", 10, 1, 0);
        nobody.assigned_to_id = None;
        let html = render_list_for(&[known, unknown, nobody], true, None);
        assert!(html.contains("Ada Lovelace"), "{html}");
        assert!(html.contains("#999"), "{html}");
        assert!(html.contains("—"), "{html}");
    }

    /// Without a `?sort=` the newest id comes first.
    #[test]
    fn the_work_package_list_defaults_to_id_descending() {
        let wps = vec![
            work_package(101, "Oldest item", 10, 1, 0),
            work_package(103, "Newest item", 10, 1, 0),
            work_package(102, "Middle item", 10, 1, 0),
        ];
        let html = render_list_for(&wps, true, None);
        let at = |t: &str| html.find(t).expect("subject rendered");
        assert!(
            at("Newest item") < at("Middle item") && at("Middle item") < at("Oldest item"),
            "{html}"
        );
    }

    /// `?sort=subject:asc` and `:desc` reorder, and differ from each other.
    #[test]
    fn the_work_package_list_sorts_by_subject_both_ways() {
        let wps = vec![
            work_package(101, "beta", 10, 1, 0),
            work_package(102, "Alpha", 10, 1, 0),
            work_package(103, "gamma", 10, 1, 0),
        ];
        let order = |sort: Option<bool>| -> Vec<usize> {
            let html = render_list_for(&wps, true, sort);
            ["Alpha", "beta", "gamma"]
                .iter()
                .map(|t| html.find(t).expect("subject rendered"))
                .collect()
        };
        let asc = order(Some(true));
        assert!(asc[0] < asc[1] && asc[1] < asc[2], "{asc:?}");
        let desc = order(Some(false));
        assert!(desc[0] > desc[1] && desc[1] > desc[2], "{desc:?}");
    }

    /// The global list has a Project column linking to the project; the
    /// per-project list omits it. The other columns are present in both.
    #[test]
    fn only_the_global_list_has_a_project_column() {
        let wps = vec![work_package(101, "Fix it", 10, 1, 0)];
        let global = render_list_for(&wps, true, None);
        assert!(global.contains(">Project<"), "{global}");
        assert!(global.contains("href=\"/projects/10\""), "{global}");
        let scoped = render_list_for(&wps, false, None);
        assert!(!scoped.contains(">Project<"), "{scoped}");
        assert!(!scoped.contains("href=\"/projects/10\""), "{scoped}");
        for html in [&global, &scoped] {
            for caption in ["Subject", "Type", "Status", "Assignee", "Updated"] {
                assert!(html.contains(caption), "{caption} missing: {html}");
            }
            assert!(html.contains("href=\"/work_packages/101\""), "{html}");
        }
    }

    /// A list cut at its limit says so; a complete list says nothing.
    #[test]
    fn a_cut_list_says_how_many_are_open() {
        assert_eq!(truncation_note(27, 27), "");
        let note = truncation_note(500, 612);
        assert!(note.contains("newest 500 of 612"), "{note}");
    }

    /// The project list marks `/projects` and the global list marks
    /// `/work_packages` in the side menu, exactly one entry each.
    #[test]
    fn the_list_pages_mark_their_side_menu_entry() {
        let scoped = page_shell_at("/projects", "Work packages", "<main></main>");
        assert!(
            scoped.contains("<a href=\"/projects\" aria-current=\"page\">"),
            "{scoped}"
        );
        assert_eq!(
            scoped.matches("\" aria-current=\"page\">").count(),
            1,
            "{scoped}"
        );
        let global = page_shell_at("/work_packages", "Work packages", "<main></main>");
        assert!(
            global.contains("<a href=\"/work_packages\" aria-current=\"page\">"),
            "{global}"
        );
        assert_eq!(
            global.matches("\" aria-current=\"page\">").count(),
            1,
            "{global}"
        );
    }

    /// The Edit link is shown only when the caller may edit; otherwise the
    /// toolbar is the plain breadcrumb, so no visible link leads to a 403.
    #[test]
    fn the_detail_toolbar_links_edit_only_when_allowed() {
        let shown = detail_toolbar(Some("/work_packages/7/edit"));
        assert!(
            shown.contains("href=\"/work_packages/7/edit\" class=\"edit-link\""),
            "{shown}"
        );
        let hidden = detail_toolbar(None);
        assert!(!hidden.contains("edit-link"), "{hidden}");
        assert_eq!(hidden, breadcrumb());
        // The href is escaped.
        assert!(detail_toolbar(Some("/x\"y")).contains("/x&quot;y"));
    }

    /// Proves the detail-view render path (`render_detail` /
    /// `HtmlDetailView`) works end-to-end without a DB for a work
    /// package: fake row + resolved family-edge names in, HTML
    /// containing the subject, resolved labels, and (crucially) the
    /// rewritten `/work_packages/…` + `/projects/…` hrefs out — proving
    /// the board's link rewrite lands on a page that actually resolves.
    /// The family edges to the desk pages are real clicks: the detail's
    /// context line links status, type and priority (the NAV_EDGES
    /// WorkItem -> ProjectStatus/ProjectType/Priority edges), with the hrefs
    /// from `nav::route_for`. A work package without a priority has no
    /// priority link.
    #[test]
    fn render_wp_detail_links_status_type_and_priority() {
        let mut wp = work_package(101, "Fix the login bug", 10, 2, 40);
        wp.type_id = 3;
        wp.priority_id = Some(5);
        let html = render_wp_detail(
            &wp,
            "In <b>Progress</b>",
            "Nexgen",
            "Bug",
            "High",
            "Jane",
            "John",
        );
        let status_id = wp.status_id;
        assert!(
            html.contains(&format!("href=\"/statuses/{status_id}\"")),
            "{html}"
        );
        assert!(html.contains("href=\"/types/3\""), "{html}");
        assert!(html.contains("href=\"/priorities/5\""), "{html}");
        assert!(
            html.contains("In &lt;b&gt;Progress&lt;/b&gt;"),
            "names are escaped: {html}"
        );
        // The author links to its user page; no assignee is set, so no assignee link.
        assert!(
            html.contains(&format!(
                "href=\"/users/{}\" data-role=\"author\"",
                wp.author_id
            )),
            "{html}"
        );
        assert!(!html.contains("data-role=\"assignee\""), "{html}");
        // The has-many lanes link to their list pages.
        for href in ["/journals", "/relations", "/time_entries"] {
            assert!(html.contains(&format!("href=\"{href}\"")), "{href}: {html}");
        }

        wp.priority_id = None;
        let html = render_wp_detail(&wp, "In Progress", "Nexgen", "Bug", "—", "Jane", "John");
        assert!(!html.contains("/priorities/"), "{html}");
    }

    #[test]
    fn render_wp_detail_contains_fields() {
        let mut wp = work_package(101, "Fix the login bug", 10, 2, 40);
        wp.description = Some("Some rich description".to_string());
        wp.priority_id = Some(5);
        wp.assigned_to_id = Some(7);
        wp.estimated_hours = Some(3.5);

        let html = render_wp_detail(
            &wp,
            "In Progress",
            "Nexgen",
            "Bug",
            "High",
            "Jane Doe",
            "John Smith",
        );

        // Headline + subtitle
        assert!(html.contains("Fix the login bug"), "{html}");
        assert!(html.contains("In Progress"), "{html}");
        // Resolved family-edge labels
        assert!(html.contains("Nexgen"), "{html}");
        assert!(html.contains("Bug"), "{html}");
        assert!(html.contains("High"), "{html}");
        assert!(html.contains("Jane Doe"), "{html}");
        assert!(html.contains("John Smith"), "{html}");
        // Rich-text block (escaped, wrapped)
        assert!(html.contains("Some rich description"), "{html}");
        // Numeric fields
        assert!(html.contains("3.50"), "{html}");
        assert!(html.contains(">40%<"), "{html}");
        // The link rewrite: project cell links to /projects/{id}, NOT
        // /api/v3/projects/{id}.
        assert!(html.contains("href=\"/projects/10\""), "{html}");
        assert!(!html.contains("/api/v3/projects/10"), "{html}");
        // The record's own id link points at /work_packages/{id}.
        assert!(html.contains("/work_packages/101"), "{html}");
    }

    fn detail_html() -> String {
        let mut wp = work_package(101, "Fix the login bug", 10, 2, 40);
        wp.estimated_hours = Some(3.5);
        render_wp_detail(
            &wp,
            "In Progress",
            "Nexgen",
            "Bug",
            "High",
            "Jane Doe",
            "John Smith",
        )
    }

    fn basis_pos(name: &str) -> usize {
        wp_basis()
            .iter()
            .position(|b| b == name)
            .unwrap_or_else(|| panic!("{name} not in wp basis"))
    }

    /// The detail page is OGAR's addressed field view: one section, one
    /// `data-field-pos` per emitted field, equal to its basis index.
    #[test]
    fn detail_is_an_addressed_fieldview_at_basis_positions() {
        let html = detail_html();
        assert_eq!(
            html.matches("class=\"ogar-fieldview\"").count(),
            1,
            "{html}"
        );
        for name in ["status", "estimated_hours", "start_date", "description"] {
            let pos = basis_pos(name);
            assert!(
                html.contains(&format!("data-field-pos=\"{pos}\"")),
                "{name} at {pos} missing: {html}"
            );
        }
        // Exactly the fields of the split table, no more.
        assert_eq!(
            html.matches("class=\"fieldview-field\" data-field-pos=")
                .count(),
            WP_FIELD_SPLIT.len(),
            "{html}"
        );
    }

    /// Left fields land in grid column 1, right fields in column 2.
    #[test]
    fn detail_split_css_places_left_and_right_columns() {
        let html = detail_html();
        let status = basis_pos("status");
        let hours = basis_pos("estimated_hours");
        assert!(
            html.contains(&format!(
                "[data-field-pos=\"{status}\"]{{grid-column:1;grid-row:4}}"
            )),
            "{html}"
        );
        assert!(
            html.contains(&format!(
                "[data-field-pos=\"{hours}\"]{{grid-column:2;grid-row:7}}"
            )),
            "{html}"
        );
        // Three full-width rows (type/project/author) precede the split, so
        // status is row 4 and estimated_hours (4th right field) row 7.
        // Full-width group (type) spans both columns in row 1.
        let ty = basis_pos("type");
        assert!(
            html.contains(&format!(
                "[data-field-pos=\"{ty}\"]{{grid-column:1 / -1;grid-row:1}}"
            )),
            "{html}"
        );
    }

    /// The mask is the gate (Redmine's `disabled_core_fields`): a field
    /// whose bit is off is not placed.
    #[test]
    fn detail_mask_gates_fields() {
        let basis = wp_basis();
        let pos = basis_pos("priority");
        assert!(WP_FIELD_SPLIT.iter().any(|(n, _, _)| *n == "priority"));
        let universe: Vec<&str> = basis.iter().map(String::as_str).collect();
        let without: Vec<&str> = WP_DETAIL_ORDER
            .iter()
            .copied()
            .filter(|n| *n != "priority")
            .collect();
        let mask = WideFieldMask::from_universe_present(&universe, &without).unwrap();
        let placed = wp_split_layout(&basis, &mask);
        assert!(placed.iter().all(|p| p.pos as usize != pos), "{placed:?}");
        let css = wp_split_css(&placed);
        assert!(!css.contains(&format!("data-field-pos=\"{pos}\"")), "{css}");
        // And with the full mask it IS placed (anti-vacuity).
        let full = skin(&basis, WP_DETAIL_ORDER);
        assert!(wp_split_layout(&basis, &full.mask)
            .iter()
            .any(|p| p.pos as usize == pos));
    }

    /// Untrusted subject / description text is escaped, never raw.
    #[test]
    fn detail_escapes_script_in_subject_and_description() {
        let mut wp = work_package(7, "<script>alert(1)</script>", 10, 2, 0);
        wp.description = Some("<script>x()</script>".to_string());
        let html = render_wp_detail(&wp, "New", "P", "Bug", "High", "A", "B");
        assert!(!html.contains("<script>"), "{html}");
        assert!(html.contains("&lt;script&gt;alert(1)"), "{html}");
        assert!(html.contains("&lt;script&gt;x()"), "{html}");
    }

    /// Same proof for the project detail page: fake `ProjectRow` in, HTML
    /// containing name/identifier/public/active/description out.
    #[test]
    fn render_project_detail_contains_fields() {
        let mut row = project(10, "Nexgen");
        row.description = Some("A cool project".to_string());
        row.public = false;

        let html = render_project_detail(&row);

        assert!(html.contains("Nexgen"), "{html}");
        assert!(html.contains("nexgen"), "{html}"); // identifier
        assert!(html.contains("A cool project"), "{html}");
        assert!(html.contains("no"), "{html}"); // public = false
        assert!(html.contains("yes"), "{html}"); // active = true (default)
        assert!(html.contains("/projects/10"), "{html}");
    }

    fn wp_type(id: i64, name: &str) -> TypeRow {
        TypeRow {
            id,
            name: name.to_string(),
            position: 1,
            is_default: false,
            is_in_roadmap: true,
            is_milestone: false,
            is_standard: true,
            color_id: None,
            description: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn priority(id: i64, name: &str) -> PriorityRow {
        PriorityRow {
            id,
            name: name.to_string(),
            position: 1,
            is_default: false,
            active: true,
            color_id: None,
            project_id: None,
            parent_id: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn user(id: i64, firstname: &str, lastname: &str) -> UserRow {
        UserRow {
            id,
            login: format!("{firstname}.{lastname}").to_lowercase(),
            firstname: firstname.to_string(),
            lastname: lastname.to_string(),
            mail: format!("{firstname}@example.com").to_lowercase(),
            admin: false,
            status: 1,
            language: None,
            hashed_password: None,
            salt: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            last_login_on: None,
        }
    }

    /// The duplicate form starts from the original: each editable field carries the original's
    /// value (selects with it selected), and the form names the original in a hidden
    /// `copied_from` and the original's project in a hidden `project_id`. A plain new form has
    /// neither the values nor the field.
    #[test]
    fn render_wp_new_for_a_duplicate_starts_from_the_original() {
        let mut orig = work_package(101, "Source subject", 10, 2, 0);
        orig.description = Some("Source body".to_string());
        orig.priority_id = Some(5);
        orig.assigned_to_id = Some(8);
        orig.start_date = chrono::NaiveDate::from_ymd_opt(2026, 12, 1);
        orig.due_date = chrono::NaiveDate::from_ymd_opt(2026, 12, 24);
        orig.estimated_hours = Some(7.5);
        let options = EditOptions {
            statuses: vec![status(1, "New", 1), status(2, "In Progress", 2)],
            types: vec![wp_type(1, "Bug")],
            priorities: vec![priority(4, "Low"), priority(5, "High")],
            users: vec![user(7, "Jane", "Doe"), user(8, "John", "Smith")],
        };
        let html = render_wp_new(Some(10), None, &[], &options, "tok", Some(&orig));
        assert!(html.contains("value=\"Source subject\""), "{html}");
        assert!(html.contains("Source body"), "{html}");
        assert!(
            html.contains("<option value=\"5\" selected>High</option>"),
            "{html}"
        );
        assert!(
            html.contains("<option value=\"8\" selected>John Smith</option>"),
            "{html}"
        );
        assert!(
            html.contains("<option value=\"2\" selected>In Progress</option>"),
            "{html}"
        );
        assert!(html.contains("value=\"2026-12-01\""), "{html}");
        assert!(html.contains("value=\"2026-12-24\""), "{html}");
        assert!(html.contains("value=\"7.5\""), "{html}");
        assert!(
            html.contains("<input type=\"hidden\" name=\"copied_from\" value=\"101\">"),
            "{html}"
        );
        assert!(
            html.contains("<input type=\"hidden\" name=\"project_id\" value=\"10\">"),
            "{html}"
        );
        assert!(html.contains("action=\"/work_packages\""), "{html}");
        assert!(html.contains("Duplicate work package #101"), "{html}");
        // The plain form is unchanged: blank, and no copied_from.
        let plain = render_wp_new(Some(10), None, &[], &options, "tok", None);
        assert!(!plain.contains("copied_from"), "{plain}");
        assert!(!plain.contains("Source subject"), "{plain}");
    }

    /// The original's type, status, priority and assignee stay selected when the option lists
    /// lack them (a store fault empties a list; the user list is capped), shown by their id.
    /// An option the list does have is not repeated, and a plain form adds none.
    #[test]
    fn a_duplicate_keeps_values_missing_from_the_option_lists() {
        let mut orig = work_package(101, "Source subject", 10, 2, 0);
        orig.priority_id = Some(5);
        orig.assigned_to_id = Some(8);
        let faulted = EditOptions::default();
        let html = render_wp_new(Some(10), None, &[], &faulted, "tok", Some(&orig));
        for (id, field) in [
            (1, "type_id"),
            (2, "status_id"),
            (5, "priority_id"),
            (8, "assigned_to_id"),
        ] {
            assert!(
                html.contains(&format!("<option value=\"{id}\" selected>#{id}</option>")),
                "{field}: {html}"
            );
        }
        // A listed value keeps its name and appears once.
        let listed = EditOptions {
            priorities: vec![priority(5, "High")],
            ..EditOptions::default()
        };
        let html = render_wp_new(Some(10), None, &[], &listed, "tok", Some(&orig));
        assert_eq!(html.matches("<option value=\"5\"").count(), 1, "{html}");
        assert!(
            html.contains("<option value=\"5\" selected>High</option>"),
            "{html}"
        );
        // A form that copies nothing invents no option.
        let plain = render_wp_new(Some(10), None, &[], &faulted, "tok", None);
        assert!(
            !plain.contains("#5</option>") && !plain.contains("#8</option>"),
            "{plain}"
        );
    }

    /// Proves the edit-form render path (`render_form` / `HtmlForm`)
    /// works end-to-end without a DB: fake row + family-edge lookup
    /// tables in, HTML containing a `<form>`, a `<select>` with the
    /// current status pre-selected, the subject's current value, a
    /// `<textarea>` for description, and the `lock_version` round-trip
    /// hidden field out.
    #[test]
    fn render_wp_edit_form_has_selects_and_values() {
        let mut wp = work_package(101, "Fix the login bug", 10, 2, 40);
        wp.description = Some("Some rich description".to_string());
        wp.lock_version = 3;

        let statuses = vec![status(1, "New", 1), status(2, "In Progress", 2)];
        let types = vec![wp_type(1, "Bug"), wp_type(2, "Feature")];
        let priorities = vec![priority(4, "Low"), priority(5, "High")];
        let users = vec![user(7, "Jane", "Doe"), user(8, "John", "Smith")];

        let html = render_wp_edit(&wp, &statuses, &types, &priorities, &users, "tok");

        assert!(html.contains("<form"), "{html}");
        assert!(html.contains("method=\"post\""), "{html}");
        assert!(
            html.contains("action=\"/work_packages/101/edit\""),
            "{html}"
        );
        assert!(html.contains("<select"), "{html}");
        // Current status (id 2, "In Progress") is pre-selected.
        assert!(
            html.contains("<option value=\"2\" selected>In Progress</option>"),
            "{html}"
        );
        // The other status is present but not selected.
        assert!(html.contains("<option value=\"1\">New</option>"), "{html}");
        // Subject carries its current value.
        assert!(html.contains("value=\"Fix the login bug\""), "{html}");
        // Description renders as a <textarea>, not a plain input.
        assert!(html.contains("<textarea"), "{html}");
        assert!(html.contains("Some rich description"), "{html}");
        // lock_version round-trips as a hidden field for the optimistic-
        // locking WHERE clause in `WorkPackageRepository::update`.
        assert!(
            html.contains("<input type=\"hidden\" name=\"lock_version\" value=\"3\">"),
            "{html}"
        );
        // No priority/assignee selected (both None) — the select
        // template's own blank option is selected instead.
        assert!(
            html.contains("<option value=\"\" selected>—</option>"),
            "{html}"
        );
    }

    /// Given a submitted form + the existing row, `parse_wp_update`
    /// builds the exact `UpdateWorkPackageDto` the repository expects:
    /// parsed edit-form fields on the fields the form exposes, and the
    /// existing row's values carried through untouched on the family-edge
    /// fields (`responsible_id`/`parent_id`/`version_id`/`category_id`)
    /// the form does NOT expose — see the doc comment on
    /// `parse_wp_update` for why (op-db `work_packages.rs::update` does
    /// not `COALESCE` those columns).
    #[test]
    fn parse_wp_update_round_trips_form_fields() {
        let mut existing = work_package(101, "Old subject", 10, 1, 0);
        existing.lock_version = 5;
        existing.responsible_id = Some(9);
        existing.parent_id = Some(50);
        existing.version_id = Some(3);
        existing.category_id = Some(2);

        let mut form: HashMap<String, String> = HashMap::new();
        form.insert("subject".to_string(), "New subject".to_string());
        form.insert("status_id".to_string(), "2".to_string());
        form.insert("type_id".to_string(), "1".to_string());
        form.insert("priority_id".to_string(), "".to_string());
        form.insert("assigned_to_id".to_string(), "7".to_string());
        form.insert("start_date".to_string(), "2026-08-01".to_string());
        form.insert("due_date".to_string(), "".to_string());
        form.insert("estimated_hours".to_string(), "3.5".to_string());
        form.insert("done_ratio".to_string(), "60".to_string());
        form.insert("description".to_string(), "New body".to_string());
        form.insert("lock_version".to_string(), "5".to_string());

        let dto = parse_wp_update(&form, &existing).expect("valid form parses");

        assert_eq!(dto.subject.as_deref(), Some("New subject"));
        assert_eq!(dto.description.as_deref(), Some("New body"));
        assert_eq!(dto.type_id, Some(1));
        assert_eq!(dto.status_id, Some(2));
        assert_eq!(dto.priority_id, None); // blank select -> None
        assert_eq!(dto.assigned_to_id, Some(7));
        assert_eq!(
            dto.start_date,
            Some(chrono::NaiveDate::from_ymd_opt(2026, 8, 1).unwrap())
        );
        assert_eq!(dto.due_date, None); // blank date -> cleared
        assert_eq!(dto.estimated_hours, Some(3.5));
        assert_eq!(dto.done_ratio, Some(60));
        assert_eq!(dto.lock_version, 5);
        // Fields the form doesn't expose are carried through from
        // `existing`, not silently nulled.
        assert_eq!(dto.responsible_id, Some(9));
        assert_eq!(dto.parent_id, Some(50));
        assert_eq!(dto.version_id, Some(3));
        assert_eq!(dto.category_id, Some(2));
    }

    /// Proves the project edit-form render path works end-to-end without
    /// a DB: current name/public/active/description all present in the
    /// rendered HTML, checkboxes carrying their `checked` state.
    #[test]
    fn render_project_edit_form_has_checkboxes_and_values() {
        let mut row = project(10, "Nexgen");
        row.description = Some("A cool project".to_string());
        row.public = false;
        row.active = true;

        let html = render_project_edit(&row, "tok");

        assert!(html.contains("<form"), "{html}");
        assert!(html.contains("action=\"/projects/10/edit\""), "{html}");
        assert!(html.contains("value=\"Nexgen\""), "{html}");
        assert!(html.contains("A cool project"), "{html}");
        // public = false -> checkbox not checked.
        assert!(
            html.contains("name=\"public\" id=\"field-public\" value=\"1\">"),
            "{html}"
        );
        // active = true -> checkbox carries `checked`.
        assert!(
            html.contains("name=\"active\" id=\"field-active\" value=\"1\" checked>"),
            "{html}"
        );
    }

    /// `parse_project_update` reads the checkbox's real value (not mere
    /// key presence) — see the doc comment on `parse_project_update` for
    /// why the "hidden zero" idiom makes that necessary.
    #[test]
    fn parse_project_update_round_trips_form_fields() {
        let mut form: HashMap<String, String> = HashMap::new();
        form.insert("name".to_string(), "Renamed".to_string());
        form.insert("description".to_string(), "New description".to_string());
        form.insert("public".to_string(), "1".to_string());
        form.insert("active".to_string(), "0".to_string());

        let dto = parse_project_update(&form);

        assert_eq!(dto.name.as_deref(), Some("Renamed"));
        assert_eq!(dto.description.as_deref(), Some("New description"));
        assert_eq!(dto.public, Some(true));
        assert_eq!(dto.active, Some(false));
        assert_eq!(dto.parent_id, None);
    }

    // ── FieldMask-driven columns + topology links (this refactor) ────

    /// The board's columns are exactly the mask-selected subset of the
    /// work-package basis, in the skin's declared order — proving the
    /// mask (not a hand-written `vec![...]`) drives which columns
    /// appear.
    #[test]
    fn board_columns_come_from_mask() {
        let basis = wp_basis();
        let board = skin(&basis, WP_BOARD_ORDER);
        let class = project_work_item();
        let columns = columns_for(&basis, &board.mask, board.order, &class);

        let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["subject", "project", "done_ratio"]);
    }

    /// The composed page shell carries the Layer-0 regions: the top-nav
    /// header, the left side menu (primary links + the "Coming soon"
    /// deferred lanes), the content, and the footer — the chrome that was
    /// "completely missing" from the read-only preview. `right_menu` is off
    /// by default, so it must NOT appear.
    #[test]
    fn page_shell_composes_layout_regions() {
        let html = page_shell("T", "<main><p>content here</p></main>");
        // The zones CSS names every marker, so check the emitted class
        // attribute (`class="<marker> ..."`), not bare substrings.
        let zone = |html: &str, r: Region| html.contains(&format!("class=\"{} ", r.marker()));
        assert!(html.contains("class=\"a2-shell\""), "shell");
        assert!(html.contains("class=\"a2-body "), "body grid");
        assert!(zone(&html, Region::TopBar), "top bar zone");
        assert!(zone(&html, Region::LeftNav), "left nav zone");
        assert!(
            html.contains(&format!("class=\"{}\"", Region::Center.marker())),
            "center zone"
        );
        assert!(zone(&html, Region::BottomBar), "bottom bar zone");
        assert!(
            html.contains("href=\"/time_entries\""),
            "every lane linked from the side menu"
        );
        assert!(html.contains("content here"), "main content region");
        assert!(
            !zone(&html, Region::RightPanel),
            "right_menu is off by default"
        );
    }

    /// The region mask gates the right panel in both directions: turning
    /// `right_menu` on emits the RightPanel zone; turning `left_menu` off
    /// drops the LeftNav zone.
    #[test]
    fn page_shell_region_mask_gates_right_panel() {
        let zone = |html: &str, r: Region| html.contains(&format!("class=\"{} ", r.marker()));
        let on = layout::region_mask(&["global", "header", "right_menu", "main"]);
        let html = page_shell_with("T", "<p>x</p>", &on);
        assert!(zone(&html, Region::RightPanel), "right panel on");
        assert!(!zone(&html, Region::LeftNav), "left nav off");
        assert!(!zone(&html, Region::BottomBar), "footer off");
        assert!(zone(&html, Region::TopBar), "header on");
    }

    /// `stacked_mask` (via `wp_stacked_skin`) drops `project` from the
    /// board mask — proving the `WideFieldMask::intersect` composition
    /// actually removes the bit rather than just being unused.
    #[test]
    fn stacked_mask_drops_project_via_intersect() {
        let basis = wp_basis();
        let stacked = wp_stacked_skin(&basis);
        let class = project_work_item();
        let columns = columns_for(&basis, &stacked.mask, stacked.order, &class);

        let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["subject", "done_ratio"]);

        let board = skin(&basis, WP_BOARD_ORDER);
        assert_eq!(board.mask.count(), 3);
        assert_eq!(stacked.mask.count(), 2);
    }

    /// The app's REAL route skins intern into a ViewRegistry whose
    /// nesting construction order and forward/backward bijective round
    /// trip both hold — the compile/test-time form of the boot self-check
    /// in `main`. Twenty distinct nodes today: the six PostgreSQL-page
    /// leaves, the project detail stacking the WP list, and thirteen desk-page
    /// leaves. The seven desk views give fourteen skins, but a mask is a column *set*:
    /// priorities' list and detail select the same three columns (in
    /// different orders) and so intern as one node, as interning must.
    #[test]
    fn real_skin_registry_is_ordered_and_bijective() {
        let mut reg = view_registry();
        assert_eq!(
            reg.len(),
            20,
            "6 + 1 PostgreSQL-page nodes, 13 distinct desk-page masks"
        );
        assert!(reg.verify_stack_order(), "children strictly before parents");
        assert!(reg.verify_bijective(), "resolve∘intern round trip");
        assert!(
            bases_bucket_roundtrip(),
            "rolling-bucket path must equal the direct mint on today's bases"
        );
    }

    /// The work-package detail page's `project` cell is a live
    /// `RecordRef` link (derived from `nav::route_for("Project")`
    /// being `Some`), and an assignee link appears only when the work
    /// package has an assignee. Both are DERIVED from `nav::nav_edges`,
    /// not hand-wired.
    #[test]
    fn detail_project_link_is_derived_not_hardwired() {
        let wp = work_package(101, "Fix the login bug", 10, 2, 40);

        let html = render_wp_detail(
            &wp,
            "In Progress",
            "Nexgen",
            "Bug",
            "High",
            "Jane Doe",
            "John Smith",
        );

        assert!(html.contains("href=\"/projects/10\""), "{html}");
        assert!(!html.contains("data-role=\"assignee\""), "{html}");

        let mut wp = wp;
        wp.assigned_to_id = Some(7);
        let html = render_wp_detail(
            &wp,
            "In Progress",
            "Nexgen",
            "Bug",
            "High",
            "Jane Doe",
            "John Smith",
        );
        assert!(
            html.contains("href=\"/users/7\" data-role=\"assignee\">John Smith</a>"),
            "{html}"
        );
    }

    /// A project detail page stacks its work packages' list view
    /// (the `has_many` `work_items` topology edge) below the project's
    /// own fields.
    #[test]
    fn project_detail_stacks_its_work_packages() {
        let wps = vec![
            work_package(201, "Stacked item one", 10, 1, 0),
            work_package(202, "Stacked item two", 10, 2, 50),
        ];

        let html = render_project_work_items_stack(&wps);

        assert!(html.contains("Work items"), "{html}");
        assert!(html.contains("Stacked item one"), "{html}");
        assert!(html.contains("Stacked item two"), "{html}");
        // Stacked rows use the narrower (project-less) column set.
        assert!(!html.contains("href=\"/projects/10\""), "{html}");
    }

    /// The related-links line lists exactly the `has_many` lanes that have a
    /// desk page: a project's members and time entries, but not its work
    /// items (stacked on the page itself, not a desk view).
    #[test]
    fn has_many_links_lists_the_desk_backed_lanes() {
        let html = has_many_links(&ogar_vocab::project());
        assert!(
            html.contains("href=\"/users\" data-role=\"members\""),
            "{html}"
        );
        assert!(
            html.contains("href=\"/time_entries\" data-role=\"time_entries\""),
            "{html}"
        );
        assert!(!html.contains("work_items"), "{html}");
        let html = has_many_links(&ogar_vocab::project_work_item());
        for role in ["journals", "relations", "time_entries"] {
            assert!(
                html.contains(&format!("data-role=\"{role}\"")),
                "{role}: {html}"
            );
        }
        // belongs_to edges are links on the context line, not here.
        assert!(!html.contains("data-role=\"status\""), "{html}");
    }

    // ── UI language ──────────────────────────────────────────────────

    /// A page rendered with the language a server uses when `OP_LOCALE` is unset.
    /// Every German word below was checked against `config/locales/crowdin/de.yml`.
    #[test]
    fn the_default_language_renders_the_page_shell_in_german() {
        let _g = i18n::use_locale(i18n::Locale::from_env_value(None));
        let html = page_shell_at("/work_packages", "T", "<main><p>x</p></main>");
        assert!(html.contains("<html lang=\"de\">"), "{html}");
        for word in [
            "Arbeitspakete",
            "Projekte",
            "Benutzer",
            "Beziehungen",
            "Zeitbuchungen",
        ] {
            assert!(html.contains(&format!(">{word}</a>")), "{word}: {html}");
        }
        assert!(
            html.contains(">Typen</a>") && html.contains(">Prioritäten</a>"),
            "{html}"
        );
        assert!(!html.contains(">Work packages</a>"), "{html}");
        // No OpenProject page named "Journals": it keeps its English label.
        assert!(html.contains(">Journals</a>"), "{html}");
    }

    #[test]
    fn english_keeps_the_old_shell() {
        let _g = i18n::use_locale(i18n::Locale::En);
        let html = page_shell_at("/", "T", "<main><p>x</p></main>");
        assert!(html.contains("<html lang=\"en\">"), "{html}");
        assert!(
            html.contains(">Work packages</a>") && html.contains(">Time entries</a>"),
            "{html}"
        );
    }

    #[test]
    fn the_toolbar_labels_are_german_by_default() {
        let _g = i18n::use_locale(i18n::Locale::from_env_value(None));
        let bar = toolbar_with(
            &[
                Some((i18n::t("button_duplicate"), "/c", "duplicate-link")),
                Some((i18n::t("button_delete"), "/d", "delete-link")),
            ],
            "",
        );
        assert!(
            bar.contains(">Duplizieren</a>") && bar.contains(">Löschen</a>"),
            "{bar}"
        );
        assert!(bar.contains("← Board"), "{bar}");
        assert!(detail_toolbar(Some("/e")).contains("✎ Bearbeiten"));
        assert_eq!(
            [i18n::t("button_watch"), i18n::t("button_unwatch")],
            ["Beobachten", "Nicht beobachten"]
        );
    }

    #[test]
    fn the_overview_panes_are_german_by_default() {
        let _g = i18n::use_locale(i18n::Locale::from_env_value(None));
        let html = pane_preview(&dual_rows(), &[("pane", "board")], Some(true));
        assert!(
            html.contains(">Status</a>") && html.contains(">Kalender</a>"),
            "{html}"
        );
        assert!(html.contains("<h2>Board</h2>"), "{html}");
        let sort = nav_for(&[], None, None);
        assert!(sort.contains("Sortierung: "), "{sort}");
        assert!(
            sort.contains(">Neueste</a>") && !sort.contains("Newest"),
            "{sort}"
        );
        let rows = vec![due(work_package(101, "Ship it", 10, 1, 0), 2026, 12, 24)];
        let cal = pane_preview(&rows, &[("pane", "calendar")], Some(true));
        assert!(cal.contains("<strong>Dezember 2026</strong>"), "{cal}");
        let days: Vec<usize> = ["Mo", "Di", "Mi", "Do", "Fr", "Sa", "So"]
            .iter()
            .map(|d| cal.find(&format!(">{d}</th>")).expect(d))
            .collect();
        assert!(days.windows(2).all(|w| w[0] < w[1]), "Monday first: {cal}");
        assert!(cal.contains("<h2>Kalender</h2>"), "{cal}");
        assert!(
            cal.contains("← Zurück") && cal.contains("Weiter →"),
            "{cal}"
        );
    }

    #[test]
    fn the_forms_are_german_by_default() {
        let _g = i18n::use_locale(i18n::Locale::from_env_value(None));
        let wp = work_package(101, "Fix the login bug", 10, 2, 40);
        let html = render_wp_edit(
            &wp,
            &[status(2, "In Progress", 2)],
            &[wp_type(1, "Bug")],
            &[],
            &[],
            "tok",
        );
        assert!(
            html.contains("Speichern") && html.contains("Abbrechen"),
            "{html}"
        );
        assert!(html.contains("Arbeitspaket #101 editieren"), "{html}");
        // Captions: OpenProject's attribute names.
        assert!(
            html.contains("Thema") && html.contains("Beschreibung"),
            "{html}"
        );
        assert!(
            !html.contains(">Save<") && !html.contains(">Cancel<"),
            "{html}"
        );
    }

    #[test]
    fn the_not_found_page_speaks_openproject_german() {
        let _g = i18n::use_locale(i18n::Locale::from_env_value(None));
        assert_eq!(
            notice_file_not_found(),
            "Die von Ihnen aufgerufene Seite existiert nicht oder ist verschoben worden."
        );
        assert_eq!(
            not_found_title(i18n::t("label_work_package")),
            "Arbeitspaket nicht gefunden"
        );
    }

    /// With `en` the converted words are the old literals, key by key.
    #[test]
    fn english_renders_the_old_literals_for_the_converted_captions() {
        let _g = i18n::use_locale(i18n::Locale::En);
        let old = [
            ("subject", "Subject"),
            ("project", "Project"),
            ("status", "Status"),
            ("status_id", "Status"),
            ("type", "Type"),
            ("priority", "Priority"),
            ("author", "Author"),
            ("assignee", "Assignee"),
            ("assigned_to_id", "Assignee"),
            ("start_date", "Start date"),
            ("due_date", "Due date"),
            ("estimated_hours", "Estimated hours"),
            ("done_ratio", "% Done"),
            ("description", "Description"),
            ("lock_version", "Lock version"),
            ("name", "Name"),
            ("identifier", "Identifier"),
            ("public", "Public"),
            ("active", "Active"),
            ("created_at", "Created"),
            ("work_items", "Work items"),
            ("other", "Field"),
        ];
        for (name, caption) in old {
            assert_eq!(caption_for(name), caption, "{name}");
        }
    }

    #[test]
    fn german_captions_use_openproject_attribute_names() {
        let _g = i18n::use_locale(i18n::Locale::from_env_value(None));
        assert_eq!(caption_for("subject"), "Thema");
        assert_eq!(caption_for("assigned_to_id"), "Zugewiesen an");
        assert_eq!(
            caption_for("due_date"),
            "Endtermin",
            "tl: German from attributes.due_date"
        );
        assert_eq!(caption_for("start_date"), "Anfangstermin");
        assert_eq!(caption_for("identifier"), "Kennung");
    }
}

/// The write-path guards, exercised through the same `edit_form_core` / `update_core` the
/// handlers call, over a fake [`WpStore`] that records every write it is asked to make.
#[cfg(test)]
mod write_path_tests {
    use super::*;
    use crate::write_guard::EDIT_WORK_PACKAGES;
    use chrono::{NaiveDate, Utc};
    use http_body_util::BodyExt;
    use op_services::work_packages::mutation::Caller;
    use std::collections::HashSet;
    use std::sync::Mutex;

    const SECRET: &[u8] = b"write-path-test-secret-0123456789";
    /// The project the work package lives in.
    const PROJECT: i64 = 10;
    /// Another project the signed-in member belongs to.
    const OTHER_PROJECT: i64 = 20;

    fn wp() -> op_db::work_packages::WorkPackageRow {
        op_db::work_packages::WorkPackageRow {
            id: 101,
            subject: "Old subject".into(),
            description: None,
            project_id: PROJECT,
            type_id: 1,
            status_id: 1,
            priority_id: Some(1),
            author_id: 1,
            assigned_to_id: None,
            responsible_id: None,
            start_date: None,
            due_date: None,
            estimated_hours: None,
            done_ratio: 0,
            parent_id: None,
            version_id: None,
            category_id: None,
            lock_version: 1,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    struct Fake {
        wp: Result<Option<op_db::work_packages::WorkPackageRow>, StoreError>,
        active: Result<bool, StoreError>,
        principal_fails: bool,
        /// Permissions of the signed-in user, per project (membership is project-scoped).
        memberships: HashMap<i64, HashSet<String>>,
        admin: bool,
        updates: Mutex<Vec<(i64, UpdateWorkPackageDto)>>,
        update_fails: bool,
        deletes: Mutex<Vec<i64>>,
        inserts: Mutex<Vec<op_db::work_packages::CreateWorkPackageDto>>,
        /// The relations a duplicate asked to insert.
        relations: Mutex<Vec<CreateRelationDto>>,
        /// Whether inserting a relation fails.
        relation_fails: bool,
        /// Other work packages by id (a parent in another project); an id that is neither one of
        /// these nor `wp`'s own finds nothing.
        others: HashMap<i64, op_db::work_packages::WorkPackageRow>,
        /// Versions, people and categories a work package of the project may be given.
        assignable_versions: Vec<i64>,
        assignable_users: Vec<i64>,
        categories: Vec<i64>,
        /// Which of those lists fail to read: "versions", "people" or "categories".
        lists_fail: Vec<&'static str>,
        /// (login, work package id) pairs that watch.
        watchers: Mutex<HashSet<(String, i64)>>,
        /// Whether every type is a milestone type.
        milestone: bool,
        /// The active activities of the project.
        activities: Result<Vec<time_log::Activity>, StoreError>,
        /// Every time entry the pages asked the store to write.
        entries: Mutex<Vec<time_log::NewEntry>>,
        entry_insert_fails: bool,
    }

    impl Fake {
        fn new() -> Self {
            Fake {
                wp: Ok(Some(wp())),
                active: Ok(true),
                principal_fails: false,
                memberships: HashMap::new(),
                admin: false,
                updates: Mutex::new(Vec::new()),
                update_fails: false,
                deletes: Mutex::new(Vec::new()),
                inserts: Mutex::new(Vec::new()),
                relations: Mutex::new(Vec::new()),
                relation_fails: false,
                others: HashMap::new(),
                assignable_versions: Vec::new(),
                assignable_users: Vec::new(),
                categories: Vec::new(),
                lists_fail: Vec::new(),
                watchers: Mutex::new(HashSet::new()),
                milestone: false,
                activities: Ok(vec![
                    time_log::Activity {
                        id: 7,
                        name: "Development".into(),
                    },
                    time_log::Activity {
                        id: 8,
                        name: "Support".into(),
                    },
                ]),
                entries: Mutex::new(Vec::new()),
                entry_insert_fails: false,
            }
        }
        fn member_of(mut self, project: i64, perms: &[&str]) -> Self {
            self.memberships
                .insert(project, perms.iter().map(|p| (*p).to_string()).collect());
            self
        }
        fn writes(&self) -> usize {
            self.updates.lock().unwrap().len()
        }
    }

    impl WpStore for Fake {
        async fn find_wp(
            &self,
            id: i64,
        ) -> Result<Option<op_db::work_packages::WorkPackageRow>, StoreError> {
            if let Some(row) = self.others.get(&id) {
                return Ok(Some(row.clone()));
            }
            match &self.wp {
                Ok(Some(row)) if row.id == id => Ok(Some(row.clone())),
                Ok(_) => Ok(None),
                Err(e) => Err(e.clone()),
            }
        }
        async fn project_active(&self, _project_id: i64) -> Result<bool, StoreError> {
            self.active.clone()
        }
        async fn principal(
            &self,
            who: Option<&Who>,
            project_id: i64,
            allow_anonymous: bool,
        ) -> Result<Principal, StoreError> {
            if self.principal_fails {
                return Err(StoreError("boom".into()));
            }
            Ok(match who {
                None => Principal::Anonymous {
                    allowed: allow_anonymous,
                },
                Some(Who::Caller { .. }) => Principal::User {
                    admin: self.admin,
                    active: true,
                    // Scoped to the project the handler asked about.
                    permissions: self
                        .memberships
                        .get(&project_id)
                        .cloned()
                        .unwrap_or_default(),
                },
                Some(_) => Principal::Anonymous { allowed: false },
            })
        }
        async fn permission_grants(
            &self,
            caller: &Caller,
            permission: &str,
        ) -> Result<write_guard::AddGrants, StoreError> {
            use write_guard::AddGrants;
            if self.principal_fails {
                return Err(StoreError("boom".into()));
            }
            if !matches!(caller, Caller::Actor { .. }) {
                return Ok(AddGrants::Nobody);
            }
            if self.admin {
                return Ok(AddGrants::Admin);
            }
            if !self.active.clone()? {
                return Ok(AddGrants::Projects(vec![]));
            }
            let mut ids: Vec<i64> = self
                .memberships
                .iter()
                .filter(|(_, perms)| perms.contains(permission))
                .map(|(id, _)| *id)
                .collect();
            ids.sort_unstable();
            Ok(AddGrants::Projects(ids))
        }
        async fn type_is_milestone(&self, _type_id: i64) -> Result<bool, StoreError> {
            Ok(self.milestone)
        }
        async fn edit_options(&self) -> EditOptions {
            EditOptions::default()
        }
        async fn is_watching(&self, login: &str, id: i64) -> Result<bool, StoreError> {
            Ok(self
                .watchers
                .lock()
                .unwrap()
                .contains(&(login.to_owned(), id)))
        }
        async fn set_watching(
            &self,
            login: &str,
            id: i64,
            watching: bool,
        ) -> Result<(), StoreError> {
            let mut set = self.watchers.lock().unwrap();
            if watching {
                set.insert((login.to_owned(), id));
            } else {
                set.remove(&(login.to_owned(), id));
            }
            Ok(())
        }
        async fn update_unit_of_work(
            &self,
            _caller: &Caller,
            id: i64,
            dto: UpdateWorkPackageDto,
        ) -> Result<op_db::work_packages::WorkPackageRow, MutationError> {
            if self.update_fails {
                return Err(MutationError::Store("db down".into()));
            }
            self.updates.lock().unwrap().push((id, dto));
            Ok(wp())
        }
    }

    impl time_log::TimeStore for Fake {
        async fn user_id(&self, _login: &str) -> Result<Option<i64>, StoreError> {
            Ok(Some(42))
        }
        async fn active_activities(
            &self,
            _project_id: i64,
        ) -> Result<Vec<time_log::Activity>, StoreError> {
            self.activities.clone()
        }
        async fn insert_entry(&self, entry: time_log::NewEntry) -> Result<(), StoreError> {
            if self.entry_insert_fails {
                return Err(StoreError("db down".into()));
            }
            self.entries.lock().unwrap().push(entry);
            Ok(())
        }
    }

    // The create and delete seams, on the same fake: `PageStore<Fake>` answers the
    // authorization reads from `WpStore`, and records what it is asked to write.
    impl DeleteStore for PageStore<'_, Fake> {
        async fn delete_unit_of_work(
            &self,
            _caller: &Caller,
            id: i64,
        ) -> Result<(), MutationError> {
            self.0.deletes.lock().unwrap().push(id);
            Ok(())
        }
    }

    impl CopyStore for PageStore<'_, Fake> {
        async fn insert_relation(&self, dto: CreateRelationDto) -> Result<(), String> {
            if self.0.relation_fails {
                return Err("relation insert failed".into());
            }
            self.0.relations.lock().unwrap().push(dto);
            Ok(())
        }
        async fn assignable_version_ids(&self, _project_id: i64) -> Result<Vec<i64>, String> {
            if self.0.lists_fail.contains(&"versions") {
                return Err("versions unreadable".into());
            }
            Ok(self.0.assignable_versions.clone())
        }
        async fn assignable_user_ids(&self, _project_id: i64) -> Result<Vec<i64>, String> {
            if self.0.lists_fail.contains(&"people") {
                return Err("people unreadable".into());
            }
            Ok(self.0.assignable_users.clone())
        }
        async fn category_ids(&self, _project_id: i64) -> Result<Vec<i64>, String> {
            if self.0.lists_fail.contains(&"categories") {
                return Err("categories unreadable".into());
            }
            Ok(self.0.categories.clone())
        }
    }

    impl CreationStore for PageStore<'_, Fake> {
        async fn author_id(&self, caller: &Caller) -> Result<Option<i64>, mutation::StoreFailure> {
            Ok(matches!(caller, Caller::Actor { .. }).then_some(1))
        }
        async fn type_enabled(
            &self,
            _project_id: i64,
            _type_id: i64,
        ) -> Result<bool, mutation::StoreFailure> {
            Ok(true)
        }
        async fn first_enabled_type(
            &self,
            _project_id: i64,
        ) -> Result<Option<i64>, mutation::StoreFailure> {
            Ok(Some(42))
        }
        async fn default_status(&self) -> Result<Option<i64>, mutation::StoreFailure> {
            Ok(Some(99))
        }
        async fn default_priority(&self) -> Result<Option<i64>, mutation::StoreFailure> {
            Ok(Some(55))
        }
        async fn status_is_closed(
            &self,
            _status_id: i64,
        ) -> Result<Option<bool>, mutation::StoreFailure> {
            Ok(Some(false))
        }
        async fn insert_wp(
            &self,
            dto: op_db::work_packages::CreateWorkPackageDto,
        ) -> Result<op_db::work_packages::WorkPackageRow, mutation::StoreFailure> {
            let mut row = wp();
            row.id = 500;
            row.project_id = dto.project_id;
            row.subject = dto.subject.clone();
            self.0.inserts.lock().unwrap().push(dto);
            Ok(row)
        }
        async fn create_unit_of_work(
            &self,
            caller: &Caller,
            params: WorkPackageParams,
        ) -> Result<op_db::work_packages::WorkPackageRow, MutationError> {
            mutation::create_in(self, caller, params).await
        }
    }

    fn alice() -> Who {
        Who::Caller {
            actor: "oidc:alice".into(),
            role: "Member".into(),
        }
    }

    fn headers_with_cookie(cookie: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            format!("{}={cookie}", write_guard::CSRF_COOKIE)
                .parse()
                .unwrap(),
        );
        h
    }

    fn ctx<'a>(who: Option<&'a Who>, headers: &'a HeaderMap, anon: bool) -> WriteCtx<'a> {
        WriteCtx {
            who,
            headers,
            allow_anonymous: anon,
            secret: SECRET,
            secure_cookie: false,
        }
    }

    fn good_form(cookie: &str, actor: &str) -> HashMap<String, String> {
        let mut f = HashMap::new();
        f.insert("subject".into(), "New subject".into());
        f.insert(
            CSRF_FIELD.into(),
            write_guard::token_for(SECRET, cookie, actor),
        );
        f
    }

    async fn body(resp: Response) -> String {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn cookie() -> String {
        write_guard::new_cookie_value()
    }

    // ── positive ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn an_authorized_member_with_a_valid_token_updates_and_is_redirected() {
        let store = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let resp = update_core(
            &store,
            101,
            &ctx(Some(&who), &headers, false),
            &good_form(&c, "oidc:alice"),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(resp.headers()[header::LOCATION], "/work_packages/101");
        let updates = store.updates.lock().unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].0, 101);
        assert_eq!(updates[0].1.subject.as_deref(), Some("New subject"));
    }

    #[tokio::test]
    async fn an_admin_without_a_membership_may_edit() {
        let mut store = Fake::new();
        store.admin = true;
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let resp = update_core(
            &store,
            101,
            &ctx(Some(&who), &headers, false),
            &good_form(&c, "oidc:alice"),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(store.writes(), 1);
    }

    #[tokio::test]
    async fn anonymous_may_not_write_even_with_the_demo_opt_in() {
        let c = cookie();
        let headers = headers_with_cookie(&c);
        let form = good_form(&c, "anonymous");

        let store = Fake::new();
        let denied = update_core(&store, 101, &ctx(None, &headers, false), &form).await;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        assert_eq!(store.writes(), 0);

        // The demo opt-in does not open editing: an anonymous edit could not be journaled
        // (docs/decisions/0001-journaled-edits.md §2).
        let store = Fake::new();
        let demo = update_core(&store, 101, &ctx(None, &headers, true), &form).await;
        assert_eq!(demo.status(), StatusCode::FORBIDDEN);
        assert_eq!(store.writes(), 0);
    }

    // ── authorization ────────────────────────────────────────────────

    #[tokio::test]
    async fn a_member_without_the_edit_permission_gets_403_and_no_write() {
        let store = Fake::new().member_of(PROJECT, &["view_work_packages"]);
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let resp = update_core(
            &store,
            101,
            &ctx(Some(&who), &headers, false),
            &good_form(&c, "oidc:alice"),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(store.writes(), 0);
    }

    #[tokio::test]
    async fn a_user_with_no_membership_at_all_gets_403_and_no_write() {
        let store = Fake::new();
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let resp = update_core(
            &store,
            101,
            &ctx(Some(&who), &headers, false),
            &good_form(&c, "oidc:alice"),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(store.writes(), 0);
    }

    #[tokio::test]
    async fn a_member_of_another_project_may_not_edit_this_projects_work_package() {
        // Full edit rights, but in OTHER_PROJECT; the work package is in PROJECT.
        let store = Fake::new().member_of(OTHER_PROJECT, &[EDIT_WORK_PACKAGES]);
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let resp = update_core(
            &store,
            101,
            &ctx(Some(&who), &headers, false),
            &good_form(&c, "oidc:alice"),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(store.writes(), 0);
    }

    #[tokio::test]
    async fn an_archived_project_allows_no_edit_even_for_an_admin() {
        let mut store = Fake::new();
        store.admin = true;
        store.active = Ok(false);
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let resp = update_core(
            &store,
            101,
            &ctx(Some(&who), &headers, false),
            &good_form(&c, "oidc:alice"),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(store.writes(), 0);
    }

    #[tokio::test]
    async fn the_edit_form_is_not_rendered_for_someone_who_cannot_edit() {
        let store = Fake::new().member_of(PROJECT, &["view_work_packages"]);
        let who = alice();
        let headers = HeaderMap::new();
        let resp = edit_form_core(&store, 101, &ctx(Some(&who), &headers, false)).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(resp.headers().get(header::SET_COOKIE).is_none());
        let html = body(resp).await;
        assert!(!html.contains("<form"), "{html}");
        assert!(!html.contains(CSRF_FIELD), "{html}");
    }

    // ── CSRF ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn a_missing_csrf_token_gets_403_and_no_write() {
        let store = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let mut form = good_form(&c, "oidc:alice");
        form.remove(CSRF_FIELD);
        let resp = update_core(&store, 101, &ctx(Some(&who), &headers, false), &form).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(store.writes(), 0);
    }

    #[tokio::test]
    async fn a_missing_csrf_cookie_gets_403_and_no_write() {
        let store = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
        let (who, c) = (alice(), cookie());
        let headers = HeaderMap::new(); // token is right for `c`, but the browser sent no cookie
        let resp = update_core(
            &store,
            101,
            &ctx(Some(&who), &headers, false),
            &good_form(&c, "oidc:alice"),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(store.writes(), 0);
    }

    #[tokio::test]
    async fn a_wrong_csrf_token_gets_403_and_no_write() {
        let store = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let mut form = good_form(&c, "oidc:alice");
        form.insert(CSRF_FIELD.into(), "0".repeat(64));
        let resp = update_core(&store, 101, &ctx(Some(&who), &headers, false), &form).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(store.writes(), 0);
    }

    #[tokio::test]
    async fn another_actors_token_does_not_authorize_this_actors_write() {
        let store = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let form = good_form(&c, "oidc:mallory"); // minted for someone else
        let resp = update_core(&store, 101, &ctx(Some(&who), &headers, false), &form).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(store.writes(), 0);
    }

    #[tokio::test]
    async fn the_edit_form_embeds_a_token_that_the_update_then_accepts() {
        let store = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
        let who = alice();
        let no_cookie = HeaderMap::new();
        let resp = edit_form_core(&store, 101, &ctx(Some(&who), &no_cookie, false)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let set_cookie = resp.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();
        assert!(set_cookie.contains("HttpOnly") && set_cookie.contains("SameSite=Lax"));
        let cookie_value = set_cookie
            .strip_prefix("op_csrf=")
            .and_then(|r| r.split(';').next())
            .unwrap()
            .to_owned();
        let html = body(resp).await;
        let token = write_guard::token_for(SECRET, &cookie_value, "oidc:alice");
        assert!(
            html.contains(&format!("name=\"{CSRF_FIELD}\" value=\"{token}\"")),
            "{html}"
        );

        // Round trip: the browser returns the cookie and posts the embedded token.
        let headers = headers_with_cookie(&cookie_value);
        let mut form = HashMap::new();
        form.insert("subject".to_string(), "Round trip".to_string());
        form.insert(CSRF_FIELD.to_string(), token);
        let resp = update_core(&store, 101, &ctx(Some(&who), &headers, false), &form).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(store.writes(), 1);

        // A browser that already holds a cookie is not issued another.
        let again = edit_form_core(&store, 101, &ctx(Some(&who), &headers, false)).await;
        assert!(again.headers().get(header::SET_COOKIE).is_none());
    }

    // ── 422 on malformed fields ──────────────────────────────────────

    #[tokio::test]
    async fn a_malformed_date_gets_422_naming_the_field_and_no_write() {
        for (field, bad) in [
            ("start_date", "2026-13-45"),
            ("start_date", "tomorrow"),
            ("due_date", "31/12/2026"),
            ("due_date", "2026-02-30"),
        ] {
            let store = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
            let (who, c) = (alice(), cookie());
            let headers = headers_with_cookie(&c);
            let mut form = good_form(&c, "oidc:alice");
            form.insert(field.into(), bad.into());
            let resp = update_core(&store, 101, &ctx(Some(&who), &headers, false), &form).await;
            assert_eq!(
                resp.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "{field}={bad}"
            );
            let html = body(resp).await;
            assert!(html.contains(field), "names the field: {html}");
            assert!(html.contains(bad), "echoes the value: {html}");
            assert_eq!(store.writes(), 0, "{field}={bad}: nothing may be saved");
        }
    }

    #[tokio::test]
    async fn a_blank_date_still_clears_it_and_is_not_an_error() {
        let store = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let mut form = good_form(&c, "oidc:alice");
        form.insert("start_date".into(), "".into());
        form.insert("due_date".into(), "2026-12-31".into());
        let resp = update_core(&store, 101, &ctx(Some(&who), &headers, false), &form).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let updates = store.updates.lock().unwrap();
        assert_eq!(updates[0].1.start_date, None);
        assert_eq!(
            updates[0].1.due_date,
            chrono::NaiveDate::from_ymd_opt(2026, 12, 31)
        );
    }

    #[test]
    fn malformed_numeric_fields_are_errors_too_not_silently_dropped() {
        let existing = wp();
        for (field, bad) in [
            ("estimated_hours", "lots"),
            ("estimated_hours", "NaN"),
            ("done_ratio", "half"),
            ("assigned_to_id", "bob"),
            ("status_id", "x"),
            ("lock_version", "-"),
        ] {
            let mut form = HashMap::new();
            form.insert(field.to_string(), bad.to_string());
            let err = parse_wp_update(&form, &existing).unwrap_err();
            assert_eq!(err.field, field, "{field}={bad}");
        }
    }

    // ── 404 vs 500 ───────────────────────────────────────────────────

    #[tokio::test]
    async fn a_missing_work_package_is_404_on_form_and_update_and_never_writes() {
        let mut store = Fake::new();
        store.wp = Ok(None);
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let cx = ctx(Some(&who), &headers, false);
        assert_eq!(
            edit_form_core(&store, 101, &cx).await.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            update_core(&store, 101, &cx, &good_form(&c, "oidc:alice"))
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(store.writes(), 0);
    }

    #[tokio::test]
    async fn a_lookup_failure_is_500_not_404_and_never_writes() {
        let mut store = Fake::new();
        store.wp = Err(StoreError("connection reset".into()));
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let cx = ctx(Some(&who), &headers, false);
        let form_resp = edit_form_core(&store, 101, &cx).await;
        assert_eq!(form_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        // The database error text is logged, not shown.
        assert!(!body(form_resp).await.contains("connection reset"));
        assert_eq!(
            update_core(&store, 101, &cx, &good_form(&c, "oidc:alice"))
                .await
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(store.writes(), 0);
    }

    #[tokio::test]
    async fn an_authorization_lookup_failure_is_500_and_never_writes() {
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let cx = ctx(Some(&who), &headers, false);

        let mut store = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
        store.principal_fails = true;
        assert_eq!(
            update_core(&store, 101, &cx, &good_form(&c, "oidc:alice"))
                .await
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(store.writes(), 0);

        let mut store = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
        store.active = Err(StoreError("timeout".into()));
        assert_eq!(
            update_core(&store, 101, &cx, &good_form(&c, "oidc:alice"))
                .await
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(store.writes(), 0);
    }

    #[tokio::test]
    async fn a_failed_save_is_500_not_a_200_page() {
        let mut store = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
        store.update_fails = true;
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let resp = update_core(
            &store,
            101,
            &ctx(Some(&who), &headers, false),
            &good_form(&c, "oidc:alice"),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// The detail route's lookup (it needs the whole DB for display names, so its 404/500
    /// decision is the shared `lookup` helper, tested directly).
    #[tokio::test]
    async fn lookup_maps_none_to_404_and_errors_to_500_and_found_to_the_record() {
        let found: Result<Option<i32>, StoreError> = Ok(Some(7));
        assert_eq!(lookup(found, "Work package", 1).ok(), Some(7));
        let none: Result<Option<i32>, StoreError> = Ok(None);
        assert_eq!(
            lookup(none, "Work package", 1).unwrap_err().status(),
            StatusCode::NOT_FOUND
        );
        let err: Result<Option<i32>, StoreError> = Err(StoreError("x".into()));
        assert_eq!(
            lookup(err, "Work package", 1).unwrap_err().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn the_rendered_forms_carry_the_token_field() {
        let html = render_wp_edit(&wp(), &[], &[], &[], &[], "TOKEN-WP");
        assert!(
            html.contains("name=\"authenticity_token\" value=\"TOKEN-WP\""),
            "{html}"
        );
    }

    // ── one rule for pages and API ───────────────────────────────────

    /// What a request was told, reduced to the decision.
    #[derive(Debug, PartialEq, Eq)]
    enum Decision {
        Allowed,
        Refused,
        NotFound,
    }

    fn api_patch() -> op_api::handlers::work_packages::UpdateWorkPackageDto {
        op_api::handlers::work_packages::UpdateWorkPackageDto {
            subject: Some("New subject".into()),
            description: None,
            type_id: None,
            status_id: None,
            priority_id: None,
            assigned_to_id: None,
            estimated_hours: None,
            done_ratio: None,
            lock_version: 1,
        }
    }

    /// The page and the JSON API answer the same decision for the same principal and record: the
    /// page's `update_core` and the API's `update_work_package_core` run over the SAME store
    /// (the page store seen through the boundary), with the same sign-in outcome.
    #[tokio::test]
    async fn the_page_and_the_api_decide_the_same_for_the_same_principal_and_record() {
        let signed_in = alice();
        let refused = Who::Refused {
            actor: "oidc:eve".into(),
        };
        let whos: [(&str, Option<&Who>, bool); 5] = [
            ("anonymous", None, false),
            ("anonymous, demo opt-in", None, true),
            ("signed in", Some(&signed_in), false),
            ("signed in, demo opt-in", Some(&signed_in), true),
            ("refused", Some(&refused), false),
        ];
        let rights: [(&str, bool, &[&str]); 4] = [
            ("editor", false, &[EDIT_WORK_PACKAGES]),
            ("viewer", false, &["view_work_packages"]),
            ("no membership", false, &[]),
            ("admin", true, &[]),
        ];
        let (mut allowed, mut refused_n, mut not_found) = (0, 0, 0);
        for (who_name, who, anon) in whos {
            for (rights_name, admin, perms) in rights {
                for (project_active, record_exists) in [(true, true), (false, true), (true, false)]
                {
                    let label = format!(
                        "{who_name} / {rights_name} / active={project_active} / exists={record_exists}"
                    );
                    let mut store = Fake::new().member_of(PROJECT, perms);
                    store.admin = admin;
                    store.active = Ok(project_active);
                    if !record_exists {
                        store.wp = Ok(None);
                    }

                    // The page.
                    let c = cookie();
                    let headers = headers_with_cookie(&c);
                    let actor = actor_key(who);
                    let resp = update_core(
                        &store,
                        101,
                        &ctx(who, &headers, anon),
                        &good_form(&c, &actor),
                    )
                    .await;
                    let page = match resp.status() {
                        StatusCode::SEE_OTHER => Decision::Allowed,
                        StatusCode::FORBIDDEN => Decision::Refused,
                        StatusCode::NOT_FOUND => Decision::NotFound,
                        other => panic!("{label}: page answered {other}"),
                    };

                    // The API, over the same store and the same sign-in outcome.
                    let caller = write_guard::caller_of(who, anon);
                    let api = match op_api::handlers::work_packages::update_work_package_core(
                        &PageStore(&store),
                        &caller,
                        101,
                        api_patch(),
                    )
                    .await
                    {
                        Ok(_) => Decision::Allowed,
                        Err(e) => match e.status_code().as_u16() {
                            401 | 403 => Decision::Refused,
                            404 => Decision::NotFound,
                            other => panic!("{label}: api answered {other}"),
                        },
                    };
                    assert_eq!(page, api, "{label}");
                    match page {
                        Decision::Allowed => allowed += 1,
                        Decision::Refused => refused_n += 1,
                        Decision::NotFound => not_found += 1,
                    }
                }
            }
        }
        // The matrix is not vacuous: every outcome occurs.
        assert!(
            allowed > 0 && refused_n > 0 && not_found > 0,
            "{allowed}/{refused_n}/{not_found}"
        );
    }

    /// The detail page's Edit link follows the edit form's own decision for
    /// every kind of caller: shown exactly when `edit_form_core` answers 200.
    #[tokio::test]
    async fn the_detail_page_shows_edit_exactly_when_the_edit_form_opens() {
        let alice = alice();
        let none = HeaderMap::new();
        let member = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
        let elsewhere = Fake::new().member_of(OTHER_PROJECT, &[EDIT_WORK_PACKAGES]);
        let mut broken = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
        broken.wp = Err(StoreError("connection reset".into()));
        let cases: [(&str, &Fake, Option<&Who>, bool); 4] = [
            ("member with edit", &member, Some(&alice), true),
            ("member of another project", &elsewhere, Some(&alice), false),
            ("signed out", &member, None, false),
            ("store fault", &broken, Some(&alice), false),
        ];
        let mut shown_any = false;
        for (label, store, who, expect) in cases {
            let cx = ctx(who, &none, false);
            let form_opens = edit_form_core(store, 101, &cx).await.status() == StatusCode::OK;
            let toolbar = wp_detail_toolbar(store, &cx, 101).await.html;
            let shown = toolbar.contains("href=\"/work_packages/101/edit\"");
            assert_eq!(shown, expect, "{label}: {toolbar}");
            assert_eq!(shown, form_opens, "{label}: link and form disagree");
            shown_any |= shown;
        }
        assert!(
            shown_any,
            "the link is shown for someone, or this proves nothing"
        );
    }

    // ── create ───────────────────────────────────────────────────────

    fn create_form(cookie: &str, fields: &[(&str, &str)]) -> HashMap<String, String> {
        let mut f: HashMap<String, String> = fields
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        f.insert(
            CSRF_FIELD.into(),
            write_guard::token_for(SECRET, cookie, "oidc:alice"),
        );
        f
    }

    #[tokio::test]
    async fn a_new_work_package_is_created_through_the_boundary_and_opened() {
        let fake = Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES]);
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let form = create_form(&c, &[("project_id", "10"), ("subject", "Fresh task")]);
        let resp = create_core(&PageStore(&fake), &ctx(Some(&who), &headers, false), &form).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(resp.headers()[header::LOCATION], "/work_packages/500");
        let inserts = fake.inserts.lock().unwrap();
        assert_eq!(inserts.len(), 1);
        let dto = &inserts[0];
        assert_eq!(
            (dto.project_id, dto.subject.as_str()),
            (PROJECT, "Fresh task")
        );
        // Blank type and status take the boundary's defaults, the author is the caller.
        assert_eq!((dto.type_id, dto.status_id, dto.author_id), (42, 99, 1));
    }

    #[tokio::test]
    async fn a_create_is_refused_before_any_insert() {
        let c = cookie();
        let headers = headers_with_cookie(&c);
        let alice = alice();
        let good = create_form(&c, &[("project_id", "10"), ("subject", "x")]);
        let mut bad_token = good.clone();
        bad_token.insert(CSRF_FIELD.into(), "forged".into());
        let no_project = create_form(&c, &[("subject", "x")]);
        let bad_date = create_form(
            &c,
            &[
                ("project_id", "10"),
                ("subject", "x"),
                ("due_date", "31.12.2026"),
            ],
        );
        let adder = || Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES]);
        let cases: [(
            &str,
            Fake,
            Option<&Who>,
            &HashMap<String, String>,
            StatusCode,
            &str,
        ); 5] = [
            (
                "signed out",
                adder(),
                None,
                &good,
                StatusCode::FORBIDDEN,
                "signed-in",
            ),
            (
                "forged token",
                adder(),
                Some(&alice),
                &bad_token,
                StatusCode::FORBIDDEN,
                "form token",
            ),
            (
                "no add permission",
                Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]),
                Some(&alice),
                &good,
                StatusCode::FORBIDDEN,
                "not allowed to add",
            ),
            (
                "no project",
                adder(),
                Some(&alice),
                &no_project,
                StatusCode::UNPROCESSABLE_ENTITY,
                "project: blank",
            ),
            (
                "unreadable date",
                adder(),
                Some(&alice),
                &bad_date,
                StatusCode::UNPROCESSABLE_ENTITY,
                "31.12.2026",
            ),
        ];
        for (label, fake, who, form, status, says) in cases {
            let resp = create_core(&PageStore(&fake), &ctx(who, &headers, false), form).await;
            assert_eq!(resp.status(), status, "{label}");
            let text = body(resp).await;
            assert!(text.contains(says), "{label}: {text}");
            assert_eq!(
                fake.inserts.lock().unwrap().len(),
                0,
                "{label}: nothing inserted"
            );
        }
    }

    fn project_row(id: i64) -> ProjectRow {
        ProjectRow {
            id,
            name: "Demo".into(),
            description: None,
            identifier: "demo".into(),
            public: false,
            parent_id: None,
            lft: 1,
            rgt: 2,
            active: true,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    /// The project page offers "New work package" exactly when the new form
    /// opens for that project.
    #[tokio::test]
    async fn the_project_page_offers_new_exactly_when_the_new_form_opens() {
        let alice = alice();
        let none = HeaderMap::new();
        let adder = Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES]);
        let elsewhere = Fake::new().member_of(OTHER_PROJECT, &[mutation::ADD_WORK_PACKAGES]);
        let editor = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
        let query = HashMap::from([("project_id".to_string(), PROJECT.to_string())]);
        let cases: [(&str, &Fake, Option<&Who>, bool); 4] = [
            ("may add here", &adder, Some(&alice), true),
            ("may add elsewhere", &elsewhere, Some(&alice), false),
            ("may only edit", &editor, Some(&alice), false),
            ("signed out", &adder, None, false),
        ];
        let mut offered_any = false;
        for (label, fake, who, expect) in cases {
            let cx = ctx(who, &none, false);
            let opens = new_form_core(fake, &cx, &query, &[]).await.status() == StatusCode::OK;
            let caller = write_guard::caller_of(who, false);
            let principal = mutation::MutationStore::principal(&PageStore(fake), &caller, PROJECT)
                .await
                .ok();
            let bar = project_toolbar(&project_row(PROJECT), principal.as_ref(), &cx);
            let offered = bar.contains("href=\"/work_packages/new?project_id=10\"");
            assert_eq!(offered, expect, "{label}: {bar}");
            assert_eq!(offered, opens, "{label}: link and form disagree");
            offered_any |= offered;
        }
        assert!(offered_any, "offered to someone, or this proves nothing");
    }

    // ── the dual page's rail ─────────────────────────────────────────

    /// The rail's links for a caller, as the list handlers render them.
    async fn rail_for(
        fake: &Fake,
        who: Option<&Who>,
        anon: bool,
        selected: Option<i64>,
        new: Option<RailNew>,
    ) -> String {
        let none = HeaderMap::new();
        render_rail_tools(&rail_tools(fake, &ctx(who, &none, anon), selected, new).await)
    }

    fn project_new() -> Option<RailNew> {
        Some(RailNew::Project(PROJECT))
    }

    #[tokio::test]
    async fn the_rail_offers_edit_delete_and_open_to_a_permitted_caller() {
        let alice = alice();
        let fake = Fake::new().member_of(
            PROJECT,
            &[EDIT_WORK_PACKAGES, mutation::DELETE_WORK_PACKAGES],
        );
        let rail = rail_for(&fake, Some(&alice), false, Some(101), None).await;
        assert!(
            rail.starts_with("<nav class=\"rail-tools\" aria-label=\"Tools\">"),
            "{rail}"
        );
        assert!(
            rail.contains(
                "href=\"/work_packages/101/edit\" title=\"Edit\" aria-label=\"Edit\">✏️</a>"
            ),
            "{rail}"
        );
        assert!(
            rail.contains(
                "href=\"/work_packages/101/delete\" title=\"Delete\" aria-label=\"Delete\">🗑️</a>"
            ),
            "{rail}"
        );
        assert!(
            rail.contains("href=\"/work_packages/101\" title=\"Open full page\""),
            "{rail}"
        );
    }

    #[tokio::test]
    async fn a_caller_without_edit_or_delete_rights_sees_only_open() {
        let alice = alice();
        let viewer = Fake::new().member_of(PROJECT, &[]);
        let elsewhere = Fake::new().member_of(
            OTHER_PROJECT,
            &[EDIT_WORK_PACKAGES, mutation::DELETE_WORK_PACKAGES],
        );
        for (label, fake) in [
            ("no rights", &viewer),
            ("rights in another project", &elsewhere),
        ] {
            let rail = rail_for(fake, Some(&alice), false, Some(101), None).await;
            assert!(
                rail.contains("href=\"/work_packages/101\""),
                "{label}: {rail}"
            );
            assert!(!rail.contains("/edit"), "{label}: {rail}");
            assert!(!rail.contains("/delete"), "{label}: {rail}");
        }
    }

    #[tokio::test]
    async fn an_anonymous_caller_never_gets_edit_delete_or_new() {
        let mut fake = Fake::new().member_of(
            PROJECT,
            &[
                EDIT_WORK_PACKAGES,
                mutation::DELETE_WORK_PACKAGES,
                mutation::ADD_WORK_PACKAGES,
            ],
        );
        fake.admin = true;
        for anon in [false, true] {
            let rail = rail_for(&fake, None, anon, Some(101), project_new()).await;
            assert!(rail.contains("href=\"/work_packages/101\""), "{rail}");
            assert!(!rail.contains("/edit"), "anon={anon}: {rail}");
            assert!(!rail.contains("/delete"), "anon={anon}: {rail}");
            assert!(!rail.contains("/new"), "anon={anon}: {rail}");
        }
        // The same fake does offer all of it to a signed-in person, so the above is not vacuous.
        let alice = alice();
        let rail = rail_for(&fake, Some(&alice), false, Some(101), project_new()).await;
        assert!(
            rail.contains("/edit") && rail.contains("/delete") && rail.contains("/new"),
            "{rail}"
        );
    }

    #[tokio::test]
    async fn the_rail_offers_new_exactly_when_the_new_form_opens() {
        let alice = alice();
        let none = HeaderMap::new();
        let adder = Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES]);
        let elsewhere = Fake::new().member_of(OTHER_PROJECT, &[mutation::ADD_WORK_PACKAGES]);
        let editor = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
        let mut archived = Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES]);
        archived.active = Ok(false);
        let query = HashMap::from([("project_id".to_string(), PROJECT.to_string())]);
        let cases: [(&str, &Fake, Option<&Who>, bool); 5] = [
            ("may add here", &adder, Some(&alice), true),
            ("may add elsewhere", &elsewhere, Some(&alice), false),
            ("may only edit", &editor, Some(&alice), false),
            ("archived project", &archived, Some(&alice), false),
            ("signed out", &adder, None, false),
        ];
        let mut offered_any = false;
        for (label, fake, who, expect) in cases {
            let opens = new_form_core(fake, &ctx(who, &none, false), &query, &[])
                .await
                .status()
                == StatusCode::OK;
            let rail = rail_for(fake, who, false, None, project_new()).await;
            let offered = rail.contains("href=\"/work_packages/new?project_id=10\"");
            assert_eq!(offered, expect, "{label}: {rail}");
            assert_eq!(offered, opens, "{label}: rail and form disagree");
            offered_any |= offered;
        }
        assert!(offered_any, "offered to someone, or this proves nothing");
    }

    /// On the global list the rail offers New exactly when the new form opens for some
    /// active project: the global answer agrees with the per-project one.
    #[tokio::test]
    async fn the_global_rail_offers_new_exactly_when_some_projects_new_form_opens() {
        let alice = alice();
        let none = HeaderMap::new();
        let adder = Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES]);
        let elsewhere = Fake::new().member_of(OTHER_PROJECT, &[mutation::ADD_WORK_PACKAGES]);
        let editor = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
        let mut archived = Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES]);
        archived.active = Ok(false);
        let mut admin = Fake::new();
        admin.admin = true;
        let mut broken = Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES]);
        broken.principal_fails = true;
        let cases: [(&str, &Fake, Option<&Who>, bool); 8] = [
            ("may add in the first project", &adder, Some(&alice), true),
            ("may add only in the second", &elsewhere, Some(&alice), true),
            ("may only edit", &editor, Some(&alice), false),
            ("archived projects", &archived, Some(&alice), false),
            ("admin", &admin, Some(&alice), true),
            ("signed out", &adder, None, false),
            ("signed out admin", &admin, None, false),
            ("store fault", &broken, Some(&alice), false),
        ];
        let mut offered_any = false;
        let mut refused_any = false;
        for (label, fake, who, expect) in cases {
            // The active projects the list knows: none when every project is archived.
            let active: Vec<i64> = if fake.active == Ok(true) {
                vec![PROJECT, OTHER_PROJECT]
            } else {
                vec![]
            };
            let mut opens = false;
            for id in &active {
                let query = HashMap::from([("project_id".to_string(), id.to_string())]);
                opens |= new_form_core(fake, &ctx(who, &none, false), &query, &[])
                    .await
                    .status()
                    == StatusCode::OK;
            }
            let rail = rail_for(fake, who, false, None, Some(RailNew::Global { active })).await;
            let offered = rail.contains("href=\"/work_packages/new\"");
            assert_eq!(offered, expect, "{label}: {rail}");
            assert_eq!(offered, opens, "{label}: rail and forms disagree");
            offered_any |= offered;
            refused_any |= !offered;
        }
        assert!(offered_any && refused_any, "both outcomes occur");
        // An admin with no active project has nowhere to add.
        let rail = rail_for(
            &admin,
            Some(&alice),
            false,
            None,
            Some(RailNew::Global { active: vec![] }),
        )
        .await;
        assert!(!rail.contains("/new"), "{rail}");
    }

    /// The rail's Edit and Delete are present exactly when the edit form and the
    /// delete confirmation open.
    #[tokio::test]
    async fn the_rail_offers_edit_and_delete_exactly_when_their_pages_open() {
        let alice = alice();
        let none = HeaderMap::new();
        let both = Fake::new().member_of(
            PROJECT,
            &[EDIT_WORK_PACKAGES, mutation::DELETE_WORK_PACKAGES],
        );
        let edit_only = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
        let delete_only = Fake::new().member_of(PROJECT, &[mutation::DELETE_WORK_PACKAGES]);
        let elsewhere = Fake::new().member_of(
            OTHER_PROJECT,
            &[EDIT_WORK_PACKAGES, mutation::DELETE_WORK_PACKAGES],
        );
        let mut admin = Fake::new();
        admin.admin = true;
        let cases: [(&str, &Fake, Option<&Who>, bool, bool, bool); 7] = [
            ("edit and delete", &both, Some(&alice), false, true, true),
            ("edit only", &edit_only, Some(&alice), false, true, false),
            (
                "delete only",
                &delete_only,
                Some(&alice),
                false,
                false,
                true,
            ),
            (
                "rights elsewhere",
                &elsewhere,
                Some(&alice),
                false,
                false,
                false,
            ),
            ("admin", &admin, Some(&alice), false, true, true),
            ("signed out", &both, None, false, false, false),
            ("demo anonymous", &both, None, true, false, false),
        ];
        let (mut edit_seen, mut delete_seen) = ([false; 2], [false; 2]);
        for (label, fake, who, anon, expect_edit, expect_delete) in cases {
            let cx = ctx(who, &none, anon);
            let edit_opens = edit_form_core(fake, 101, &cx).await.status() == StatusCode::OK;
            let delete_opens = delete_form_core(fake, 101, &cx).await.status() == StatusCode::OK;
            let rail = rail_for(fake, who, anon, Some(101), None).await;
            let edit = rail.contains("href=\"/work_packages/101/edit\"");
            let delete = rail.contains("href=\"/work_packages/101/delete\"");
            assert_eq!(
                (edit, delete),
                (expect_edit, expect_delete),
                "{label}: {rail}"
            );
            assert_eq!(edit, edit_opens, "{label}: rail and edit form disagree");
            assert_eq!(
                delete, delete_opens,
                "{label}: rail and delete page disagree"
            );
            edit_seen[usize::from(edit)] = true;
            delete_seen[usize::from(delete)] = true;
        }
        assert!(
            edit_seen == [true; 2] && delete_seen == [true; 2],
            "both outcomes occur"
        );
    }

    #[tokio::test]
    async fn without_a_selection_the_rail_has_no_work_package_tools() {
        let alice = alice();
        let mut fake = Fake::new();
        fake.admin = true;
        let rail = rail_for(&fake, Some(&alice), false, None, None).await;
        assert_eq!(
            rail,
            "<nav class=\"rail-tools\" aria-label=\"Tools\"></nav>"
        );
        let rail = rail_for(&fake, Some(&alice), false, None, project_new()).await;
        assert!(
            !rail.contains("/edit")
                && !rail.contains("/delete")
                && !rail.contains("/work_packages/101"),
            "{rail}"
        );
    }

    #[test]
    fn the_rail_is_inside_the_rail_aside_and_selection_is_scoped_to_the_list() {
        let html = page_shell_duo_at(
            "/work_packages",
            "t",
            "a",
            "b",
            "<nav class=\"rail-tools\"></nav>",
        );
        assert!(
            html.contains("data-region=\"rail\"><nav class=\"rail-tools\"></nav></aside>"),
            "{html}"
        );
        let tables = WpListTables {
            statuses: vec![],
            types: vec![],
            users: vec![],
            projects: vec![],
            priorities: vec![],
        };
        let names = tables.names();
        let rows = vec![wp()];
        assert_eq!(selected_wp(&rows, &names, Some(101)), Some(101));
        assert_eq!(selected_wp(&rows, &names, Some(999)), None);
        assert_eq!(selected_wp(&rows, &names, None), None);
    }

    /// A work package of the page whose status is closed is not in the list's open
    /// rows, so it is not a selection (the right plane shows the overview for it).
    #[test]
    fn a_closed_work_package_is_not_a_selection() {
        let status = |id: i64, is_closed: bool| StatusRow {
            id,
            name: format!("s{id}"),
            is_closed,
            is_default: false,
            is_readonly: false,
            position: id as i32,
            default_done_ratio: 0,
            color_id: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let tables = WpListTables {
            statuses: vec![status(1, false), status(2, true)],
            types: vec![],
            users: vec![],
            projects: vec![],
            priorities: vec![],
        };
        let names = tables.names();
        let open_wp = wp();
        let mut closed_wp = wp();
        closed_wp.id = 102;
        closed_wp.status_id = 2;
        let rows = vec![open_wp, closed_wp];
        assert_eq!(selected_wp(&rows, &names, Some(101)), Some(101));
        assert_eq!(selected_wp(&rows, &names, Some(102)), None);
    }

    /// The per-user pages are marked `private, no-store`. (The list and detail handlers
    /// need Postgres, so there is no handler-level test; they all wrap their page in this.)
    #[test]
    fn per_user_pages_are_private_and_not_stored() {
        let resp = private_no_store(Html("x").into_response());
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "private, no-store");
    }

    #[tokio::test]
    async fn the_new_form_posts_to_create_with_a_token_and_the_fixed_project() {
        let fake = Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES]);
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let query = HashMap::from([("project_id".to_string(), "10".to_string())]);
        let resp = new_form_core(&fake, &ctx(Some(&who), &headers, false), &query, &[]).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let html = body(resp).await;
        assert!(html.contains("action=\"/work_packages\""), "{html}");
        let token = write_guard::token_for(SECRET, &c, "oidc:alice");
        assert!(
            html.contains(&token),
            "the form carries the token create accepts"
        );
        assert!(html.contains("name=\"project_id\""), "{html}");
        assert!(html.contains("value=\"10\""), "{html}");
        assert!(!html.contains("name=\"lock_version\""), "{html}");
    }

    // ── delete ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn a_delete_needs_the_permission_and_the_token_then_returns_to_the_project() {
        let deleter = || Fake::new().member_of(PROJECT, &[mutation::DELETE_WORK_PACKAGES]);
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let token_form = HashMap::from([(
            CSRF_FIELD.to_string(),
            write_guard::token_for(SECRET, &c, "oidc:alice"),
        )]);

        // Allowed: the confirm page opens and carries the token; the post deletes.
        let fake = deleter();
        let cx = ctx(Some(&who), &headers, false);
        let confirm = delete_form_core(&fake, 101, &cx).await;
        assert_eq!(confirm.status(), StatusCode::OK);
        assert!(body(confirm).await.contains(&token_form[CSRF_FIELD]));
        let resp = delete_core(&PageStore(&fake), 101, &cx, &token_form).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(resp.headers()[header::LOCATION], "/projects/10");
        assert_eq!(*fake.deletes.lock().unwrap(), vec![101]);

        // Refused, each before any delete.
        let editor = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
        let forged = HashMap::from([(CSRF_FIELD.to_string(), "forged".to_string())]);
        let fake2 = deleter();
        let cases: [(
            &str,
            &Fake,
            Option<&Who>,
            &HashMap<String, String>,
            StatusCode,
        ); 3] = [
            (
                "may only edit",
                &editor,
                Some(&who),
                &token_form,
                StatusCode::FORBIDDEN,
            ),
            (
                "signed out",
                &fake2,
                None,
                &token_form,
                StatusCode::FORBIDDEN,
            ),
            (
                "forged token",
                &fake2,
                Some(&who),
                &forged,
                StatusCode::FORBIDDEN,
            ),
        ];
        for (label, fake, who, form, status) in cases {
            let cx = ctx(who, &headers, false);
            assert_eq!(
                delete_core(&PageStore(fake), 101, &cx, form).await.status(),
                status,
                "{label}"
            );
            assert!(
                fake.deletes.lock().unwrap().is_empty(),
                "{label}: nothing deleted"
            );
        }
        assert_eq!(
            delete_form_core(&editor, 101, &ctx(Some(&who), &headers, false))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
    }

    /// The Delete link follows the confirm page's own decision.
    #[tokio::test]
    async fn the_detail_page_shows_delete_exactly_when_the_confirm_page_opens() {
        let alice = alice();
        let none = HeaderMap::new();
        let deleter = Fake::new().member_of(PROJECT, &[mutation::DELETE_WORK_PACKAGES]);
        let editor = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
        let cases: [(&str, &Fake, Option<&Who>, bool); 3] = [
            ("may delete", &deleter, Some(&alice), true),
            ("may only edit", &editor, Some(&alice), false),
            ("signed out", &deleter, None, false),
        ];
        let mut shown_any = false;
        for (label, fake, who, expect) in cases {
            let cx = ctx(who, &none, false);
            let opens = delete_form_core(fake, 101, &cx).await.status() == StatusCode::OK;
            let bar = wp_detail_toolbar(fake, &cx, 101).await.html;
            let shown = bar.contains("href=\"/work_packages/101/delete\"");
            assert_eq!(shown, expect, "{label}: {bar}");
            assert_eq!(shown, opens, "{label}: link and page disagree");
            shown_any |= shown;
        }
        assert!(shown_any, "shown to someone, or this proves nothing");
    }

    /// Demo posture (`OP_ALLOW_ANONYMOUS`): the anonymous visitor may view, and
    /// nothing offers or accepts a delete (decision 0001 §2).
    #[tokio::test]
    async fn the_demo_anonymous_visitor_cannot_delete() {
        let fake = Fake::new().member_of(PROJECT, &[mutation::DELETE_WORK_PACKAGES]);
        let c = cookie();
        let headers = headers_with_cookie(&c);
        let demo = ctx(None, &headers, true);
        // In this posture the anonymous principal passes `may`: only the boundary's
        // anonymous refusal stands between the visitor and the row.
        assert!(write_guard::may(
            &Principal::Anonymous { allowed: true },
            true,
            mutation::DELETE_WORK_PACKAGES
        ));
        let token = HashMap::from([(
            CSRF_FIELD.to_string(),
            write_guard::token_for(SECRET, &c, &actor_key(None)),
        )]);
        assert_eq!(
            delete_form_core(&fake, 101, &demo).await.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            delete_core(&PageStore(&fake), 101, &demo, &token)
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        assert!(fake.deletes.lock().unwrap().is_empty(), "nothing deleted");
        let bar = wp_detail_toolbar(&fake, &demo, 101).await.html;
        assert!(!bar.contains("/delete"), "{bar}");
    }

    // ── watch / unwatch ──────────────────────────────────────────────

    /// The detail page's cookie wiring: a request without the cookie gets one back, and the
    /// token in the toolbar is bound to exactly that cookie; a request that has it gets none.
    #[tokio::test]
    async fn the_detail_page_sets_the_cookie_its_token_is_bound_to_only_when_it_minted_one() {
        let who = alice();
        let fake = Fake::new().member_of(PROJECT, &[VIEW_WORK_PACKAGES]);
        let none = HeaderMap::new();
        let bar = wp_detail_toolbar(&fake, &ctx(Some(&who), &none, false), 101).await;
        let resp = with_form_cookie(
            Html(bar.html.clone()).into_response(),
            bar.fresh_cookie.as_deref(),
            false,
        );
        let set = resp.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();
        let minted = set
            .strip_prefix(&format!("{}=", write_guard::CSRF_COOKIE))
            .and_then(|r| r.split(';').next())
            .unwrap()
            .to_owned();
        let token = write_guard::token_for(SECRET, &minted, "oidc:alice");
        assert!(
            bar.html.contains(&token),
            "token bound to the cookie that is set"
        );

        let c = cookie();
        let headers = headers_with_cookie(&c);
        let bar = wp_detail_toolbar(&fake, &ctx(Some(&who), &headers, false), 101).await;
        let resp = with_form_cookie(
            Html(bar.html).into_response(),
            bar.fresh_cookie.as_deref(),
            false,
        );
        assert!(resp.headers().get(header::SET_COOKIE).is_none());
    }

    fn viewer() -> Fake {
        Fake::new().member_of(PROJECT, &[VIEW_WORK_PACKAGES])
    }

    fn token_only(c: &str, actor: &str) -> HashMap<String, String> {
        HashMap::from([(
            CSRF_FIELD.to_string(),
            write_guard::token_for(SECRET, c, actor),
        )])
    }

    #[tokio::test]
    async fn the_toolbar_offers_watch_or_unwatch_by_the_current_state() {
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let cx = ctx(Some(&who), &headers, false);
        let fake = viewer();

        let bar = wp_detail_toolbar(&fake, &cx, 101).await;
        assert!(
            bar.html.contains("action=\"/work_packages/101/watch\""),
            "{}",
            bar.html
        );
        assert!(bar.html.contains(">Watch</button>"), "{}", bar.html);
        assert!(!bar.html.contains("Unwatch"), "{}", bar.html);
        let token = write_guard::token_for(SECRET, &c, "oidc:alice");
        assert!(bar
            .html
            .contains(&format!("name=\"{CSRF_FIELD}\" value=\"{token}\"")));
        assert!(
            bar.fresh_cookie.is_none(),
            "the browser already has its cookie"
        );

        fake.watchers
            .lock()
            .unwrap()
            .insert(("oidc:alice".into(), 101));
        let bar = wp_detail_toolbar(&fake, &cx, 101).await;
        assert!(
            bar.html.contains("action=\"/work_packages/101/unwatch\""),
            "{}",
            bar.html
        );
        assert!(bar.html.contains(">Unwatch</button>"), "{}", bar.html);

        // Someone else watching does not change this caller's button.
        let other = viewer();
        other
            .watchers
            .lock()
            .unwrap()
            .insert(("oidc:bob".into(), 101));
        let bar = wp_detail_toolbar(&other, &cx, 101).await;
        assert!(bar.html.contains(">Watch</button>"), "{}", bar.html);

        // No cookie yet: the page must set the one the token is bound to.
        let none = HeaderMap::new();
        let bar = wp_detail_toolbar(&fake, &ctx(Some(&who), &none, false), 101).await;
        let fresh = bar.fresh_cookie.expect("a fresh cookie");
        let t = write_guard::token_for(SECRET, &fresh, "oidc:alice");
        assert!(bar.html.contains(&t), "token bound to the fresh cookie");
    }

    #[tokio::test]
    async fn the_watch_button_is_hidden_unless_the_post_would_be_accepted() {
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let reader = viewer();
        let editor = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
        let mut broken = viewer();
        broken.principal_fails = true;
        let mut admin = Fake::new();
        admin.admin = true;
        let cases: [(&str, &Fake, Option<&Who>, bool, bool); 6] = [
            ("may view", &reader, Some(&who), false, true),
            ("admin", &admin, Some(&who), false, true),
            ("cannot view", &editor, Some(&who), false, false),
            ("signed out", &reader, None, false, false),
            ("demo anonymous", &reader, None, true, false),
            ("store fault", &broken, Some(&who), false, false),
        ];
        let mut shown_any = false;
        for (label, fake, who, anon, expect) in cases {
            let cx = ctx(who, &headers, anon);
            let bar = wp_detail_toolbar(fake, &cx, 101).await.html;
            let shown = bar.contains("class=\"watch-btn\"");
            assert_eq!(shown, expect, "{label}: {bar}");
            let form = token_only(&c, &actor_key(who));
            let accepted =
                watch_core(fake, 101, &cx, &form, true).await.status() == StatusCode::SEE_OTHER;
            assert_eq!(shown, accepted, "{label}: button and post disagree");
            shown_any |= shown;
        }
        assert!(shown_any, "shown to someone, or this proves nothing");
    }

    #[tokio::test]
    async fn watch_then_unwatch_write_and_return_to_the_page_and_are_idempotent() {
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let cx = ctx(Some(&who), &headers, false);
        let form = token_only(&c, "oidc:alice");
        let fake = viewer();
        let watching = || fake.watchers.lock().unwrap().len();

        // Unwatching while not watching: no error, nothing to remove.
        let resp = watch_core(&fake, 101, &cx, &form, false).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(watching(), 0);

        let resp = watch_core(&fake, 101, &cx, &form, true).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(resp.headers()[header::LOCATION], "/work_packages/101");
        assert_eq!(watching(), 1);
        assert!(fake.is_watching("oidc:alice", 101).await.unwrap());

        // Watching twice: still one watcher, still a redirect.
        let resp = watch_core(&fake, 101, &cx, &form, true).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(watching(), 1);

        let resp = watch_core(&fake, 101, &cx, &form, false).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(resp.headers()[header::LOCATION], "/work_packages/101");
        assert_eq!(watching(), 0);
    }

    #[tokio::test]
    async fn a_watch_post_without_a_valid_token_or_a_person_writes_nothing() {
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let fake = viewer();
        fake.watchers
            .lock()
            .unwrap()
            .insert(("oidc:alice".into(), 101));
        let forged = HashMap::from([(CSRF_FIELD.to_string(), "forged".to_string())]);
        let missing = HashMap::new();
        // A token minted for another person.
        let bobs = token_only(&c, "oidc:bob");
        for (label, who, anon, form) in [
            ("missing token", Some(&who), false, &missing),
            ("forged token", Some(&who), false, &forged),
            ("another person's token", Some(&who), false, &bobs),
            ("signed out", None, false, &token_only(&c, "anonymous")),
            ("demo anonymous", None, true, &token_only(&c, "anonymous")),
        ] {
            let cx = ctx(who, &headers, anon);
            for watching in [true, false] {
                let resp = watch_core(&fake, 101, &cx, form, watching).await;
                assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{label} {watching}");
            }
        }
        let set = fake.watchers.lock().unwrap();
        assert_eq!(set.len(), 1, "nothing written");
        assert!(set.contains(&("oidc:alice".to_string(), 101)));
        drop(set);

        // A caller who may not view, and an unknown work package.
        let editor = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
        let cx = ctx(Some(&who), &headers, false);
        let form = token_only(&c, "oidc:alice");
        assert_eq!(
            watch_core(&editor, 101, &cx, &form, true).await.status(),
            StatusCode::FORBIDDEN
        );
        assert!(editor.watchers.lock().unwrap().is_empty());
        let mut gone = viewer();
        gone.wp = Ok(None);
        assert_eq!(
            watch_core(&gone, 101, &cx, &form, true).await.status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn a_refused_create_links_back_to_the_form_for_its_project() {
        let fake = Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES]);
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let form = create_form(&c, &[("project_id", "10"), ("due_date", "soon")]);
        let resp = create_core(&PageStore(&fake), &ctx(Some(&who), &headers, false), &form).await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let html = body(resp).await;
        assert!(
            html.contains("href=\"/work_packages/new?project_id=10\""),
            "{html}"
        );
    }

    // ── row 6: unknown work package id ───────────────────────────────

    /// An id that names nothing is a 404 carrying OpenProject's `notice_file_not_found` text, and
    /// a database failure stays a 500: the detail page and its tabs both decide through this.
    #[tokio::test]
    async fn an_unknown_work_package_id_is_a_404_with_openprojects_notice() {
        let found: Result<Option<i32>, StoreError> = Ok(Some(7));
        assert_eq!(lookup_wp(found).ok(), Some(7));
        let none: Result<Option<i32>, StoreError> = Ok(None);
        let resp = lookup_wp(none).unwrap_err();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let html = body(resp).await;
        assert!(html.contains(&esc(notice_file_not_found())), "{html}");
        let err: Result<Option<i32>, StoreError> = Err(StoreError("x".into()));
        assert_eq!(
            lookup_wp(err).unwrap_err().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    // ── row 29: create new child ─────────────────────────────────────

    const VIEW: &str = VIEW_WORK_PACKAGES;
    const HIDDEN_PARENT: &str = "<input type=\"hidden\" name=\"parent_id\" value=\"101\">";
    const HIDDEN_PROJECT: &str = "<input type=\"hidden\" name=\"project_id\" value=\"10\">";

    fn parent_row() -> op_db::work_packages::WorkPackageRow {
        let mut row = wp();
        row.id = 101;
        row.subject = "Parent <b>subject".into();
        row.start_date = chrono::NaiveDate::from_ymd_opt(2026, 3, 2);
        row.due_date = chrono::NaiveDate::from_ymd_opt(2026, 3, 6);
        row
    }

    fn child_query(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    /// `?parent_id=` fixes the project to the parent's (a stray `project_id` loses), carries the
    /// parent as a hidden field and shows the "Parent" line. The dates are not prefilled (see
    /// `render_wp_new`).
    #[tokio::test]
    async fn the_child_form_is_prefilled_from_its_parent() {
        let mut fake = Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES, VIEW]);
        fake.wp = Ok(Some(parent_row()));
        let (who, none) = (alice(), HeaderMap::new());
        let query = child_query(&[("parent_id", "101"), ("project_id", "20")]);
        let resp = new_form_core(&fake, &ctx(Some(&who), &none, false), &query, &[]).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let html = body(resp).await;
        assert!(
            html.contains(
                "Parent: <a href=\"/work_packages/101\">#101 Parent &lt;b&gt;subject</a>"
            ),
            "{html}"
        );
        assert!(html.contains(HIDDEN_PARENT), "{html}");
        assert!(
            html.contains(HIDDEN_PROJECT),
            "parent's project wins: {html}"
        );
        // The parent's dates are NOT prefilled: the boundary would copy a cleared date back
        // (see `render_wp_new`), so a blank field is the only honest one.
        for date in ["start_date", "due_date"] {
            let at = html
                .find(&format!("name=\"{date}\""))
                .unwrap_or_else(|| panic!("{date} input missing: {html}"));
            let tag_start = html[..at].rfind('<').unwrap();
            let tag_end = at + html[at..].find('>').unwrap();
            let tag = &html[tag_start..=tag_end];
            assert!(!tag.contains("value=\"2"), "{date} is prefilled: {tag}");
        }
        assert!(
            !html.contains("2026-03-02") && !html.contains("2026-03-06"),
            "{html}"
        );
        // The ordinary form carries none of it.
        let plain = new_form_core(
            &fake,
            &ctx(Some(&who), &none, false),
            &child_query(&[("project_id", "10")]),
            &[],
        )
        .await;
        let plain = body(plain).await;
        assert!(
            !plain.contains("parent_id") && !plain.contains("Parent:"),
            "{plain}"
        );
    }

    /// A parent that does not exist, or is not a number, is a 404 and no form; a caller without
    /// add rights in the parent's project gets the same 403 as the plain form.
    #[tokio::test]
    async fn the_child_form_refuses_a_missing_parent_and_a_foreign_project() {
        let (who, none) = (alice(), HeaderMap::new());
        let cx = ctx(Some(&who), &none, false);
        let mut gone = Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES, VIEW]);
        gone.wp = Ok(None);
        for raw in ["101", "abc"] {
            let r = new_form_core(&gone, &cx, &child_query(&[("parent_id", raw)]), &[]).await;
            assert_eq!(r.status(), StatusCode::NOT_FOUND, "{raw}");
        }
        // May view the parent but not add in its project: the plain form's 403.
        let mut viewer = Fake::new().member_of(PROJECT, &[VIEW]);
        viewer.wp = Ok(Some(parent_row()));
        let r = new_form_core(&viewer, &cx, &child_query(&[("parent_id", "101")]), &[]).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
    }

    /// A parent the caller may not view answers like one that does not exist (404, no form, no
    /// leak), even for a caller who may add work packages in its project; a milestone parent is
    /// refused with a 422.
    #[tokio::test]
    async fn the_child_form_refuses_an_unviewable_and_a_milestone_parent() {
        let (who, none) = (alice(), HeaderMap::new());
        let cx = ctx(Some(&who), &none, false);
        let query = child_query(&[("parent_id", "101")]);

        let mut hidden = Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES]);
        hidden.wp = Ok(Some(parent_row()));
        let r = new_form_core(&hidden, &cx, &query, &[]).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        assert!(!body(r).await.contains("name=\"parent_id\""));

        let mut milestone = Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES, VIEW]);
        milestone.wp = Ok(Some(parent_row()));
        milestone.milestone = true;
        let r = new_form_core(&milestone, &cx, &query, &[]).await;
        assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let html = body(r).await;
        assert!(html.contains("Parent cannot be a milestone."), "{html}");
        assert!(!html.contains("name=\"parent_id\""), "{html}");
    }

    /// The "+ Create child" link is on the work package page exactly when the child form opens.
    #[tokio::test]
    async fn the_create_child_link_follows_the_add_permission() {
        let alice = alice();
        let none = HeaderMap::new();
        let adder = Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES, VIEW]);
        let editor = Fake::new().member_of(PROJECT, &[EDIT_WORK_PACKAGES]);
        let mut broken = Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES, VIEW]);
        broken.wp = Err(StoreError("connection reset".into()));
        let mut milestone = Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES, VIEW]);
        milestone.milestone = true;
        let cases: [(&str, &Fake, Option<&Who>, bool); 5] = [
            ("may add", &adder, Some(&alice), true),
            ("milestone", &milestone, Some(&alice), false),
            ("may only edit", &editor, Some(&alice), false),
            ("signed out", &adder, None, false),
            ("store fault", &broken, Some(&alice), false),
        ];
        let mut shown_any = false;
        for (label, store, who, expect) in cases {
            let cx = ctx(who, &none, false);
            let query = child_query(&[("parent_id", "101")]);
            let opens = new_form_core(store, &cx, &query, &[]).await.status() == StatusCode::OK;
            let bar = wp_detail_toolbar(store, &cx, 101).await.html;
            let shown = bar.contains("href=\"/work_packages/new?parent_id=101\"")
                && bar.contains("+ Create child");
            assert_eq!(shown, expect, "{label}: {bar}");
            if label != "store fault" {
                assert_eq!(shown, opens, "{label}: link and form disagree");
            }
            shown_any |= shown;
        }
        assert!(shown_any, "shown to someone, or this proves nothing");
    }

    /// The create POST hands the hidden `parent_id` to the boundary; an unreadable one is a 422
    /// before anything is written, and the way back from a refusal keeps the parent.
    #[tokio::test]
    async fn the_create_post_passes_parent_id_through() {
        // Setting a parent needs `manage_subtasks` besides `add_work_packages` (the boundary's
        // `parent` rule, unchanged here); without it the create is refused and nothing is stored.
        let refused = Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES, VIEW]);
        let fake = Fake::new().member_of(
            PROJECT,
            &[mutation::ADD_WORK_PACKAGES, "manage_subtasks", VIEW],
        );
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let cx = ctx(Some(&who), &headers, false);
        let form = create_form(
            &c,
            &[
                ("project_id", "10"),
                ("subject", "child"),
                ("parent_id", "101"),
            ],
        );
        let resp = create_core(&PageStore(&fake), &cx, &form).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let inserts = fake.inserts.lock().unwrap();
        assert_eq!(inserts.len(), 1);
        assert_eq!(inserts[0].parent_id, Some(101));
        drop(inserts);

        let resp = create_core(&PageStore(&refused), &cx, &form).await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(refused.inserts.lock().unwrap().is_empty(), "nothing stored");

        let bad = create_form(
            &c,
            &[("project_id", "10"), ("subject", "x"), ("parent_id", "abc")],
        );
        let resp = create_core(&PageStore(&fake), &cx, &bad).await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let html = body(resp).await;
        assert!(
            html.contains("href=\"/work_packages/new?project_id=10\""),
            "{html}"
        );
        assert_eq!(fake.inserts.lock().unwrap().len(), 1, "nothing written");
    }

    /// The create POST refuses a parent the boundary does not check: each refusal is a 422 with
    /// OpenProject's message, and nothing is stored. The allowed case is stored.
    #[tokio::test]
    async fn the_create_post_refuses_a_parent_the_boundary_does_not_check() {
        let all = [mutation::ADD_WORK_PACKAGES, "manage_subtasks", VIEW];
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let cx = ctx(Some(&who), &headers, false);
        let form = create_form(
            &c,
            &[
                ("project_id", "10"),
                ("subject", "child"),
                ("parent_id", "101"),
            ],
        );
        let mut gone = Fake::new().member_of(PROJECT, &all);
        gone.wp = Ok(None);
        let mut milestone = Fake::new().member_of(PROJECT, &all);
        milestone.wp = Ok(Some(parent_row()));
        milestone.milestone = true;
        // The parent is in another project than the child (10).
        let mut foreign_row = parent_row();
        foreign_row.project_id = OTHER_PROJECT;
        let mut foreign = Fake::new()
            .member_of(PROJECT, &all)
            .member_of(OTHER_PROJECT, &all);
        foreign.wp = Ok(Some(foreign_row.clone()));
        // The caller may add in the child's project but not view the parent's.
        let mut unviewable = Fake::new()
            .member_of(PROJECT, &all)
            .member_of(OTHER_PROJECT, &["manage_subtasks"]);
        unviewable.wp = Ok(Some(foreign_row.clone()));
        let unviewable_form = create_form(
            &c,
            &[
                ("project_id", "20"),
                ("subject", "child"),
                ("parent_id", "101"),
            ],
        );
        // Viewable parent, but no `manage_subtasks` in the parent's project.
        let mut no_subtasks = Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES, VIEW]);
        no_subtasks.wp = Ok(Some(parent_row()));
        let mut store_fault = Fake::new().member_of(PROJECT, &all);
        store_fault.wp = Err(StoreError("boom".into()));

        let cases: [(&str, &Fake, &HashMap<String, String>, StatusCode, &str); 6] = [
            (
                "missing",
                &gone,
                &form,
                StatusCode::UNPROCESSABLE_ENTITY,
                "Parent does not exist.",
            ),
            (
                "milestone",
                &milestone,
                &form,
                StatusCode::UNPROCESSABLE_ENTITY,
                "Parent cannot be a milestone.",
            ),
            (
                "other project",
                &foreign,
                &form,
                StatusCode::UNPROCESSABLE_ENTITY,
                "Parent cannot be in another project.",
            ),
            (
                "not viewable",
                &unviewable,
                &unviewable_form,
                StatusCode::UNPROCESSABLE_ENTITY,
                "Parent may not be accessed.",
            ),
            (
                "no manage_subtasks",
                &no_subtasks,
                &form,
                StatusCode::UNPROCESSABLE_ENTITY,
                "Parent may not be accessed.",
            ),
            (
                "store fault",
                &store_fault,
                &form,
                StatusCode::INTERNAL_SERVER_ERROR,
                "",
            ),
        ];
        for (label, fake, f, status, text) in cases {
            let resp = create_core(&PageStore(fake), &cx, f).await;
            assert_eq!(resp.status(), status, "{label}");
            assert!(body(resp).await.contains(text), "{label}");
            assert!(fake.inserts.lock().unwrap().is_empty(), "{label}: stored");
        }

        let mut ok = Fake::new().member_of(PROJECT, &all);
        ok.wp = Ok(Some(parent_row()));
        let resp = create_core(&PageStore(&ok), &cx, &form).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(ok.inserts.lock().unwrap().len(), 1);
    }

    /// The detail handler's lookup: an unknown id is the not-found page (404, OpenProject's
    /// notice), a store fault a 500, and a hit passes through.
    #[tokio::test]
    async fn the_detail_lookup_answers_the_not_found_page() {
        let mut gone = Fake::new();
        gone.wp = Ok(None);
        let resp = detail_lookup(&gone, 999_999).await.unwrap_err();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let html = body(resp).await;
        assert!(html.contains("Work package not found"), "{html}");
        assert!(html.contains(notice_file_not_found()), "{html}");

        let mut broken = Fake::new();
        broken.wp = Err(StoreError("boom".into()));
        let resp = detail_lookup(&broken, 1).await.unwrap_err();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

        assert_eq!(
            detail_lookup(&Fake::new(), wp().id).await.unwrap().id,
            wp().id
        );
    }

    /// An unknown id on the edit, update and delete pages is the same not-found page.
    #[tokio::test]
    async fn a_mutation_not_found_is_the_work_package_not_found_page() {
        for resp in [
            mutation_error_page(MutationError::NotFound),
            delete_error_page(MutationError::NotFound),
        ] {
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
            let html = body(resp).await;
            assert!(html.contains(notice_file_not_found()), "{html}");
        }
    }

    /// A refused child create links back to the child form, not to the bare project form.
    #[tokio::test]
    async fn a_refused_child_create_links_back_to_the_child_form() {
        let fake = Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES]);
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let form = create_form(
            &c,
            &[
                ("project_id", "10"),
                ("parent_id", "101"),
                ("due_date", "soon"),
            ],
        );
        let resp = create_core(&PageStore(&fake), &ctx(Some(&who), &headers, false), &form).await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let html = body(resp).await;
        assert!(
            html.contains("href=\"/work_packages/new?parent_id=101\""),
            "{html}"
        );
    }

    // ── row 34: short URL ────────────────────────────────────────────

    #[test]
    fn the_short_url_target_is_escaped_and_keeps_an_alphanumeric_format() {
        assert_eq!(wp_short_target("12"), "/work_packages/12");
        assert_eq!(wp_short_target("12.json"), "/work_packages/12.json");
        assert_eq!(wp_short_target("12/activity"), "/work_packages/12/activity");
        assert_eq!(wp_short_target("a b"), "/work_packages/a%20b");
        // A non-alphanumeric "format" is dropped, as the Rails block drops it.
        assert_eq!(wp_short_target("12.x-y"), "/work_packages/12");
    }

    // ── row 37: Log time ─────────────────────────────────────────────

    const LOG_OWN: &str = "log_own_time";
    const LOG_ALL: &str = "log_time";
    const TODAY: &str = "2026-11-30";

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, 30).unwrap()
    }

    /// A valid post for work package 101 by `actor`, with `extra` replacing or adding keys.
    fn time_form(cookie: &str, actor: &str, extra: &[(&str, &str)]) -> HashMap<String, String> {
        let mut f = HashMap::from([
            (
                CSRF_FIELD.to_string(),
                write_guard::token_for(SECRET, cookie, actor),
            ),
            ("time_entry[entity_id]".to_string(), "101".to_string()),
            (
                "time_entry[entity_type]".to_string(),
                "WorkPackage".to_string(),
            ),
            ("time_entry[spent_on]".to_string(), "2026-11-27".to_string()),
            ("time_entry[hours]".to_string(), "1.5".to_string()),
            ("time_entry[activity_id]".to_string(), "7".to_string()),
            (
                "time_entry[comments]".to_string(),
                "Reviewed the patch".to_string(),
            ),
        ]);
        for (k, v) in extra {
            f.insert((*k).to_string(), (*v).to_string());
        }
        f
    }

    fn with_perms(perms: &[&str]) -> Fake {
        Fake::new().member_of(PROJECT, perms)
    }

    fn entries(fake: &Fake) -> Vec<time_log::NewEntry> {
        fake.entries.lock().unwrap().clone()
    }

    /// The toolbar link, the form and the post are one decision: across every kind of caller
    /// the link is shown exactly when the form opens and a valid post is accepted.
    #[tokio::test]
    async fn the_log_time_link_the_form_and_the_post_agree_for_every_caller() {
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let own = with_perms(&[VIEW_WORK_PACKAGES, LOG_OWN]);
        let all = with_perms(&[VIEW_WORK_PACKAGES, LOG_ALL]);
        let view_only = with_perms(&[VIEW_WORK_PACKAGES]);
        let log_without_view = with_perms(&[LOG_OWN, LOG_ALL]);
        let elsewhere = Fake::new().member_of(OTHER_PROJECT, &[VIEW_WORK_PACKAGES, LOG_OWN]);
        let mut admin = Fake::new();
        admin.admin = true;
        let mut archived = with_perms(&[VIEW_WORK_PACKAGES, LOG_OWN]);
        archived.active = Ok(false);
        let mut broken = with_perms(&[VIEW_WORK_PACKAGES, LOG_OWN]);
        broken.principal_fails = true;
        let cases: [(&str, &Fake, Option<&Who>, bool, bool); 10] = [
            ("log_own_time", &own, Some(&who), false, true),
            ("log_time", &all, Some(&who), false, true),
            ("admin", &admin, Some(&who), false, true),
            ("view only", &view_only, Some(&who), false, false),
            (
                "log without view",
                &log_without_view,
                Some(&who),
                false,
                false,
            ),
            ("member elsewhere", &elsewhere, Some(&who), false, false),
            ("signed out", &own, None, false, false),
            ("demo anonymous", &own, None, true, false),
            ("archived project", &archived, Some(&who), false, false),
            ("store fault", &broken, Some(&who), false, false),
        ];
        let (mut shown_any, mut hidden_any) = (false, false);
        for (label, fake, who, anon, expect) in cases {
            let cx = ctx(who, &headers, anon);
            let bar = wp_detail_toolbar(fake, &cx, 101).await.html;
            let shown = bar.contains("class=\"log-time-link\"");
            assert_eq!(shown, expect, "{label}: {bar}");
            if shown {
                assert!(
                    bar.contains("href=\"/work_packages/101/time_entries/dialog\" class=\"log-time-link\">Log time</a>"),
                    "{label}: {bar}"
                );
            }
            let opens =
                time_log::form_core(fake, 101, &cx, today()).await.status() == StatusCode::OK;
            assert_eq!(shown, opens, "{label}: link and form disagree");
            let form = time_form(&c, &actor_key(who), &[]);
            let before = entries(fake).len();
            let accepted =
                time_log::create_core(fake, &cx, &form).await.status() == StatusCode::SEE_OTHER;
            assert_eq!(shown, accepted, "{label}: link and post disagree");
            assert_eq!(
                entries(fake).len() - before,
                usize::from(accepted),
                "{label}: one entry per accepted post, none otherwise"
            );
            shown_any |= shown;
            hidden_any |= !shown;
        }
        assert!(
            shown_any && hidden_any,
            "both outcomes, or this proves nothing"
        );
    }

    #[tokio::test]
    async fn the_refusals_name_what_was_refused() {
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let cx = ctx(Some(&who), &headers, false);
        async fn post_status(fake: &Fake, who: &Who, headers: &HeaderMap, c: &str) -> StatusCode {
            let form = time_form(c, "oidc:alice", &[]);
            time_log::create_core(fake, &ctx(Some(who), headers, false), &form)
                .await
                .status()
        }
        // View only: the work package is visible, so 403, not 404.
        let view_only = with_perms(&[VIEW_WORK_PACKAGES]);
        assert_eq!(
            post_status(&view_only, &who, &headers, &c).await,
            StatusCode::FORBIDDEN
        );
        // No view: the work package does not exist for this caller.
        let blind = with_perms(&[LOG_OWN]);
        assert_eq!(
            post_status(&blind, &who, &headers, &c).await,
            StatusCode::NOT_FOUND
        );
        // An unknown work package reads the same.
        let mut missing = with_perms(&[VIEW_WORK_PACKAGES, LOG_OWN]);
        missing.wp = Ok(None);
        assert_eq!(
            post_status(&missing, &who, &headers, &c).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            time_log::form_core(&missing, 101, &cx, today())
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        // A store fault is 500, never "not found".
        let mut down = with_perms(&[VIEW_WORK_PACKAGES, LOG_OWN]);
        down.wp = Err(StoreError("boom".into()));
        assert_eq!(
            post_status(&down, &who, &headers, &c).await,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        for f in [&view_only, &blind, &missing, &down] {
            assert!(entries(f).is_empty());
        }
    }

    // ── UI language: the log time page, its validation lines and the refusals ─────

    /// The Log time page in German: OpenProject's dialog caption, attribute names and
    /// button words (`caption_log_time_dialog`, `activerecord.attributes.time_entry.*`,
    /// `button_log_time`, `button_cancel`), and in English the port's old text unchanged.
    #[tokio::test]
    async fn the_log_time_page_follows_the_ui_language() {
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let fake = with_perms(&[VIEW_WORK_PACKAGES, LOG_OWN]);
        let cx = ctx(Some(&who), &headers, false);
        let open = || time_log::form_core(&fake, 101, &cx, today());
        let _g = i18n::use_locale(i18n::Locale::De);
        let html = body(open().await).await;
        for text in [
            "<title>Zeit buchen",
            "<h1>Zeit buchen – Arbeitspaket #101",
            "<label>Datum <input",
            "<label>Stunden <input",
            "<label>Aktivität <select",
            "<label>Kommentar <textarea",
            ">Buchen</button>",
            ">Abbrechen</a>",
        ] {
            assert!(html.contains(text), "{text}: {html}");
        }
        for english in ["Log time", "Hours <input", ">Cancel<"] {
            assert!(!html.contains(english), "{english} in German: {html}");
        }
        drop(_g);
        let _g = i18n::use_locale(i18n::Locale::En);
        let html = body(open().await).await;
        for text in [
            "<h1>Log time on work package #101",
            "<label>Date <input",
            "<label>Hours <input",
            "<label>Activity <select",
            "<label>Comment <textarea",
            ">Log time</button>",
            ">Cancel</a>",
        ] {
            assert!(html.contains(text), "{text}: {html}");
        }
    }

    /// A refused post lists each message the Rails way, `%{attribute} %{message}`, in the
    /// attribute names and message texts of `de.yml`.
    #[tokio::test]
    async fn german_validation_lines_are_attribute_then_message() {
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let fake = with_perms(&[VIEW_WORK_PACKAGES, LOG_OWN]);
        let long = "x".repeat(1_001);
        let cases: [(&str, (&str, &str), &str); 6] = [
            (
                "blank hours",
                ("time_entry[hours]", ""),
                "Stunden muss ausgefüllt werden.",
            ),
            (
                "invalid hours",
                ("time_entry[hours]", "-1"),
                "Stunden ist ungültig.",
            ),
            (
                "blank date",
                ("time_entry[spent_on]", ""),
                "Datum muss ausgefüllt werden.",
            ),
            (
                "late date",
                ("time_entry[spent_on]", "10000-01-01"),
                "Datum muss vor oder gleich 9999-12-31 sein.",
            ),
            (
                "foreign activity",
                ("time_entry[activity_id]", "99"),
                "Aktivität ist nicht auf einen erlaubten Wert gesetzt.",
            ),
            (
                "long comment",
                ("time_entry[comments]", long.as_str()),
                "Kommentar ist zu lang (nicht mehr als 1000 Zeichen).",
            ),
        ];
        for (locale, expect_english) in [(i18n::Locale::De, false), (i18n::Locale::En, true)] {
            let _g = i18n::use_locale(locale);
            for (label, (key, value), german) in cases {
                let form = time_form(&c, "oidc:alice", &[(key, value)]);
                let resp =
                    time_log::create_core(&fake, &ctx(Some(&who), &headers, false), &form).await;
                assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY, "{label}");
                let html = body(resp).await;
                if expect_english {
                    assert!(!html.contains(german), "{label}: German under en: {html}");
                } else {
                    assert!(html.contains(german), "{label}: {html}");
                    assert!(!html.contains("can't be blank"), "{label}: {html}");
                }
            }
        }
        assert!(entries(&fake).is_empty());
    }

    /// The 403 and 500 pages: German is OpenProject's own refusal text; English keeps the
    /// port's sentence.
    #[tokio::test]
    async fn refusal_pages_say_openprojects_words_in_german() {
        let signed_out = || {
            let c = cookie();
            let headers = headers_with_cookie(&c);
            let fake = with_perms(&[VIEW_WORK_PACKAGES, LOG_OWN]);
            async move {
                body(time_log::form_core(&fake, 101, &ctx(None, &headers, false), today()).await)
                    .await
            }
        };
        let not_allowed = || async { body(delete_error_page(MutationError::Forbidden)).await };
        let not_allowed_copy = || async { body(copy_refusal_page(CopyRefusal::Forbidden)).await };
        let broken = || async { body(internal_error("boom")).await };
        let _g = i18n::use_locale(i18n::Locale::De);
        let refusal = "Sie sind nicht berechtigt, auf diese Seite zuzugreifen.";
        assert!(not_allowed().await.contains(refusal));
        assert!(not_allowed_copy().await.contains(refusal));
        let html = signed_out().await;
        assert!(html.contains(">Anmelden<"), "{html}");
        assert!(!html.contains("needs a signed-in user"), "{html}");
        let html = broken().await;
        assert!(
            html.contains("Kontaktieren Sie bitte Ihren OpenProject Administrator"),
            "{html}"
        );
        assert!(!html.contains("%{app_title}"), "{html}");
        assert!(
            !html.contains("boom"),
            "the database error is not echoed: {html}"
        );
        drop(_g);
        let _g = i18n::use_locale(i18n::Locale::En);
        assert!(not_allowed()
            .await
            .contains("You are not allowed to delete this work package."));
        assert!(not_allowed_copy()
            .await
            .contains("You are not allowed to duplicate this work package."));
        assert!(signed_out().await.contains("needs a signed-in user"));
        assert!(broken()
            .await
            .contains("Something went wrong on the server."));
    }

    /// The parent refusals, the assignee refusal and the delete question: OpenProject's
    /// own sentences in German, the port's words in English.
    #[test]
    fn german_contract_messages_are_openprojects_own() {
        let refusals = [
            (
                ParentRefusal::Missing,
                "Parent does not exist.",
                "Übergeordnetes Arbeitspaket existiert nicht.",
            ),
            (
                ParentRefusal::Hidden,
                "Parent may not be accessed.",
                "Übergeordnetes Arbeitspaket kann nicht zugegriffen werden.",
            ),
            (
                ParentRefusal::Milestone,
                "Parent cannot be a milestone.",
                "Übergeordnetes Arbeitspaket darf kein Meilenstein sein.",
            ),
            (
                ParentRefusal::OtherProject,
                "Parent cannot be in another project.",
                "Übergeordnetes Arbeitspaket darf nicht in einem anderen Projekt sein.",
            ),
        ];
        for (refusal, english, german) in refusals {
            let _g = i18n::use_locale(i18n::Locale::En);
            assert_eq!(refusal.message(), english);
            drop(_g);
            let _g = i18n::use_locale(i18n::Locale::De);
            assert_eq!(refusal.message(), german);
        }
        let _g = i18n::use_locale(i18n::Locale::De);
        assert_eq!(
            delete_question(7, "Fix it"),
            "Arbeitspaket #7 “Fix it”: Sind Sie sicher, dass Sie die ausgewählten \
             Arbeitspakete löschen möchten?"
        );
        drop(_g);
        let _g = i18n::use_locale(i18n::Locale::En);
        assert_eq!(
            delete_question(7, "Fix it"),
            "Delete work package #7 “Fix it”? This cannot be undone."
        );
    }

    /// A signed-out caller is told to sign in, whatever the work package is: the demo posture
    /// does not let the anonymous caller write, and nothing is learned about the record.
    #[tokio::test]
    async fn signed_out_callers_are_told_to_sign_in_not_that_the_page_is_missing() {
        let c = cookie();
        let headers = headers_with_cookie(&c);
        let present = with_perms(&[VIEW_WORK_PACKAGES, LOG_OWN]);
        let mut missing = with_perms(&[VIEW_WORK_PACKAGES, LOG_OWN]);
        missing.wp = Ok(None);
        for (label, fake) in [("present", &present), ("missing", &missing)] {
            for anon in [false, true] {
                let cx = ctx(None, &headers, anon);
                let resp = time_log::form_core(fake, 101, &cx, today()).await;
                assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{label} {anon}");
                assert!(body(resp).await.contains("needs a signed-in user"));
                let form = time_form(&c, &actor_key(None), &[]);
                let resp = time_log::create_core(fake, &cx, &form).await;
                assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{label} {anon}");
                assert!(body(resp).await.contains("needs a signed-in user"));
                // Not even a malformed post is answered before the sign-in check.
                let form = time_form(&c, &actor_key(None), &[("time_entry[entity_id]", "")]);
                let resp = time_log::create_core(fake, &cx, &form).await;
                assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{label} {anon}");
                assert!(entries(fake).is_empty());
            }
        }
    }

    #[tokio::test]
    async fn the_form_opens_on_today_with_the_active_activities_and_a_token() {
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let fake = with_perms(&[VIEW_WORK_PACKAGES, LOG_OWN]);
        let resp =
            time_log::form_core(&fake, 101, &ctx(Some(&who), &headers, false), today()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            resp.headers().get(header::SET_COOKIE).is_none(),
            "cookie already held"
        );
        let html = body(resp).await;
        assert!(
            html.contains("method=\"post\" action=\"/time_entries\""),
            "{html}"
        );
        assert!(
            html.contains(&format!("name=\"time_entry[spent_on]\" value=\"{TODAY}\"")),
            "{html}"
        );
        assert!(html.contains("name=\"time_entry[hours]\""), "{html}");
        assert!(
            html.contains("<option value=\"7\">Development</option>"),
            "{html}"
        );
        assert!(
            html.contains("<option value=\"8\">Support</option>"),
            "{html}"
        );
        assert!(html.contains("name=\"time_entry[comments]\""), "{html}");
        assert!(
            html.contains("name=\"time_entry[entity_id]\" value=\"101\""),
            "{html}"
        );
        let token = write_guard::token_for(SECRET, &c, "oidc:alice");
        assert!(
            html.contains(&format!("name=\"{CSRF_FIELD}\" value=\"{token}\"")),
            "{html}"
        );
        // No cookie yet: the page mints one and the token is bound to it.
        let none = HeaderMap::new();
        let resp = time_log::form_core(&fake, 101, &ctx(Some(&who), &none, false), today()).await;
        let set = resp.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();
        let minted = set
            .strip_prefix(&format!("{}=", write_guard::CSRF_COOKIE))
            .and_then(|r| r.split(';').next())
            .unwrap()
            .to_owned();
        let html = body(resp).await;
        assert!(html.contains(&write_guard::token_for(SECRET, &minted, "oidc:alice")));
        // An activity list that cannot be read is a server fault, not an empty select.
        let mut broken = with_perms(&[VIEW_WORK_PACKAGES, LOG_OWN]);
        broken.activities = Err(StoreError("boom".into()));
        let resp =
            time_log::form_core(&broken, 101, &ctx(Some(&who), &headers, false), today()).await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn a_valid_post_stores_exactly_one_entry_and_returns_to_the_work_package() {
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let fake = with_perms(&[VIEW_WORK_PACKAGES, LOG_OWN]);
        // A posted `project_id` is ignored: the entry belongs to the work package's project.
        let form = time_form(
            &c,
            "oidc:alice",
            &[
                ("time_entry[hours]", "1:30"),
                ("time_entry[project_id]", &OTHER_PROJECT.to_string()),
            ],
        );
        let resp = time_log::create_core(&fake, &ctx(Some(&who), &headers, false), &form).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(resp.headers()[header::LOCATION], "/work_packages/101");
        assert_eq!(
            entries(&fake),
            vec![time_log::NewEntry {
                project_id: PROJECT,
                user_id: 42,
                work_package_id: 101,
                hours: 1.5,
                comments: Some("Reviewed the patch".into()),
                activity_id: 7,
                spent_on: NaiveDate::from_ymd_opt(2026, 11, 27).unwrap(),
            }]
        );
        // A blank comment is stored as `""` (Rails keeps the empty string), a missing one as
        // NULL; the caller's own id posted back is accepted.
        let form = time_form(
            &c,
            "oidc:alice",
            &[("time_entry[comments]", ""), ("time_entry[user_id]", "42")],
        );
        let resp = time_log::create_core(&fake, &ctx(Some(&who), &headers, false), &form).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(entries(&fake)[1].comments, Some(String::new()));
        let mut form = time_form(&c, "oidc:alice", &[]);
        form.remove("time_entry[comments]");
        let resp = time_log::create_core(&fake, &ctx(Some(&who), &headers, false), &form).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(entries(&fake)[2].comments, None);
    }

    #[tokio::test]
    async fn every_validation_refusal_shows_the_form_again_and_stores_nothing() {
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let fake = with_perms(&[VIEW_WORK_PACKAGES, LOG_OWN]);
        let long = "x".repeat(1_001);
        let edge = "x".repeat(1_000);
        let cases: [(&str, (&str, &str), &str); 17] = [
            (
                "blank date",
                ("time_entry[spent_on]", ""),
                "Date can't be blank.",
            ),
            (
                "not a date",
                ("time_entry[spent_on]", "2026-13-40"),
                "Date can't be blank.",
            ),
            (
                "date past 9999, signed",
                ("time_entry[spent_on]", "+10000-01-01"),
                "Date must be before or equal to 9999-12-31.",
            ),
            (
                "date past 9999, as a browser posts it",
                ("time_entry[spent_on]", "10000-01-01"),
                "Date must be before or equal to 9999-12-31.",
            ),
            (
                "blank hours",
                ("time_entry[hours]", " "),
                "Hours can't be blank.",
            ),
            (
                "zero hours",
                ("time_entry[hours]", "0"),
                "Hours can't be blank.",
            ),
            (
                "zero as h:mm",
                ("time_entry[hours]", "0:00"),
                "Hours can't be blank.",
            ),
            (
                "negative hours",
                ("time_entry[hours]", "-1"),
                "Hours is invalid.",
            ),
            // The Float type reads `lots` as `0.0`, the service turns zero into nil.
            (
                "hours not a number",
                ("time_entry[hours]", "lots"),
                "Hours can't be blank.",
            ),
            (
                "hours a bare unit",
                ("time_entry[hours]", "h"),
                "Hours can't be blank.",
            ),
            (
                "hours negative text",
                ("time_entry[hours]", "-abc"),
                "Hours can't be blank.",
            ),
            // A non-zero `to_f` prefix keeps its value; the numericality check says invalid.
            (
                "hours with a float prefix",
                ("time_entry[hours]", "1.e5"),
                "Hours is invalid.",
            ),
            (
                "hours out of float range",
                ("time_entry[hours]", "1e400"),
                "Hours is invalid.",
            ),
            (
                "blank activity",
                ("time_entry[activity_id]", ""),
                "Activity is not set to one of the allowed values.",
            ),
            (
                "inactive or foreign activity",
                ("time_entry[activity_id]", "99"),
                "Activity is not set to one of the allowed values.",
            ),
            (
                "comment too long",
                ("time_entry[comments]", long.as_str()),
                "Comment is too long (maximum is 1000 characters).",
            ),
            (
                "someone else's time",
                ("time_entry[user_id]", "5"),
                "You don't have permissions to log time for this work package.",
            ),
        ];
        for (label, (key, value), message) in cases {
            let form = time_form(&c, "oidc:alice", &[(key, value)]);
            let resp = time_log::create_core(&fake, &ctx(Some(&who), &headers, false), &form).await;
            assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY, "{label}");
            let html = body(resp).await;
            assert!(html.contains(message), "{label}: {html}");
            assert!(html.contains("Nothing was saved."), "{label}");
            assert!(
                html.contains("action=\"/time_entries\""),
                "{label}: the form again"
            );
            assert!(entries(&fake).is_empty(), "{label}: stored");
        }
        // The boundary, so the table above is not refusing everything.
        let form = time_form(&c, "oidc:alice", &[("time_entry[comments]", edge.as_str())]);
        let resp = time_log::create_core(&fake, &ctx(Some(&who), &headers, false), &form).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(entries(&fake).len(), 1);
    }

    #[tokio::test]
    async fn a_refused_post_keeps_what_was_typed_and_escapes_it() {
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let fake = with_perms(&[VIEW_WORK_PACKAGES, LOG_OWN]);
        let form = time_form(
            &c,
            "oidc:alice",
            &[
                ("time_entry[hours]", "0"),
                ("time_entry[comments]", "<script>alert(1)</script>"),
                ("time_entry[activity_id]", "8"),
            ],
        );
        let resp = time_log::create_core(&fake, &ctx(Some(&who), &headers, false), &form).await;
        let html = body(resp).await;
        assert!(!html.contains("<script>alert(1)"), "{html}");
        assert!(
            html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
            "{html}"
        );
        assert!(
            html.contains("<option value=\"8\" selected>Support</option>"),
            "{html}"
        );
        assert!(html.contains("value=\"2026-11-27\""), "{html}");
        assert!(entries(&fake).is_empty());
    }

    #[tokio::test]
    async fn a_post_that_names_no_loggable_work_package_stores_nothing() {
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let fake = with_perms(&[VIEW_WORK_PACKAGES, LOG_OWN]);
        let cx = ctx(Some(&who), &headers, false);
        for (label, extra) in [
            ("no entity", vec![("time_entry[entity_id]", "")]),
            (
                "entity not a number",
                vec![("time_entry[entity_id]", "abc")],
            ),
            ("a meeting", vec![("time_entry[entity_type]", "Meeting")]),
        ] {
            let form = time_form(&c, "oidc:alice", &extra);
            let resp = time_log::create_core(&fake, &cx, &form).await;
            assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY, "{label}");
        }
        assert!(entries(&fake).is_empty());
        // A broken write is a server fault and leaves nothing behind.
        let mut down = with_perms(&[VIEW_WORK_PACKAGES, LOG_OWN]);
        down.entry_insert_fails = true;
        let resp = time_log::create_core(&down, &cx, &time_form(&c, "oidc:alice", &[])).await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(entries(&down).is_empty());
        // An activity list that cannot be read cannot validate: server fault, nothing stored.
        let mut blind = with_perms(&[VIEW_WORK_PACKAGES, LOG_OWN]);
        blind.activities = Err(StoreError("boom".into()));
        let resp = time_log::create_core(&blind, &cx, &time_form(&c, "oidc:alice", &[])).await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(entries(&blind).is_empty());
    }

    #[tokio::test]
    async fn a_post_without_a_valid_token_stores_nothing() {
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let fake = with_perms(&[VIEW_WORK_PACKAGES, LOG_OWN]);
        let cx = ctx(Some(&who), &headers, false);
        let mut no_token = time_form(&c, "oidc:alice", &[]);
        no_token.remove(CSRF_FIELD);
        let wrong_actor = time_form(&c, "oidc:mallory", &[]);
        let wrong_cookie = time_form(&cookie(), "oidc:alice", &[]);
        for (label, form) in [
            ("no token", no_token),
            ("another actor's token", wrong_actor),
            ("another browser's token", wrong_cookie),
        ] {
            let resp = time_log::create_core(&fake, &cx, &form).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{label}");
        }
        // The browser holds no cookie at all.
        let none = HeaderMap::new();
        let resp = time_log::create_core(
            &fake,
            &ctx(Some(&who), &none, false),
            &time_form(&c, "oidc:alice", &[]),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(entries(&fake).is_empty());
        // Authorization comes first: a caller who may not log time learns that, not "bad token".
        let view_only = with_perms(&[VIEW_WORK_PACKAGES]);
        let mut bad = time_form(&c, "oidc:alice", &[]);
        bad.remove(CSRF_FIELD);
        let resp = time_log::create_core(&view_only, &cx, &bad).await;
        assert!(body(resp).await.contains("permissions to log time"));
    }

    #[test]
    fn hours_read_as_openproject_reads_them() {
        use time_log::to_hours as h;
        for (text, want) in [
            ("2", Some(2.0)),
            ("2.5", Some(2.5)),
            ("2,5", Some(2.5)),
            ("2h", Some(2.0)),
            ("2:30", Some(2.5)),
            ("2h30", Some(2.5)),
            ("2h 30m", Some(2.5)),
            ("2 hours 15 min", Some(2.25)),
            ("30m", Some(0.5)),
            ("90min", Some(1.5)),
            (" 1.25 ", Some(1.25)),
            ("-1", Some(-1.0)),
            ("0", Some(0.0)),
            ("", None),
            ("abc", None),
            ("inf", None),
            ("1.", None),
            ("2x", None),
            // `Kernel.Float` reads `.5` and `1_000`, but not `1.e5`, `1e`, `1__0`; a float Ruby
            // reads as infinite is refused.
            (".5", Some(0.5)),
            ("-.5", Some(-0.5)),
            ("1e2", Some(100.0)),
            ("1_000", Some(1000.0)),
            ("1_0,5", Some(10.5)),
            ("1.e5", None),
            ("1e", None),
            ("1__0", None),
            ("_1", None),
            ("1e400", None),
        ] {
            assert_eq!(h(text), want, "{text:?}");
        }
        // A long digit string overflows in every branch, not only the float fallback.
        let long = "9".repeat(400);
        for text in [
            long.clone(),
            format!("{long}.5"),
            format!("{long}h"),
            format!("{long}:30"),
            format!("{long}h 30m"),
            format!("{long}min"),
        ] {
            assert_eq!(h(&text), None, "{} digits: {}", long.len(), &text[400..]);
        }
    }

    // ── duplicate ────────────────────────────────────────────────────

    const DUPLICATOR: [&str; 3] = [
        VIEW_WORK_PACKAGES,
        mutation::ADD_WORK_PACKAGES,
        COPY_WORK_PACKAGES,
    ];

    /// A work package with every attribute a copy carries, in `PROJECT`.
    fn original() -> op_db::work_packages::WorkPackageRow {
        let mut o = wp();
        o.subject = "Source subject".into();
        o.description = Some("Source body".into());
        o.priority_id = Some(5);
        o.assigned_to_id = Some(8);
        o.responsible_id = Some(9);
        o.version_id = Some(3);
        o.parent_id = Some(50);
        o.category_id = Some(2);
        o
    }

    /// Everything a duplicate needs, plus the permissions that let it carry the original's
    /// version and parent and relate the copy to it.
    fn carrier() -> Fake {
        let mut f = Fake::new().member_of(
            PROJECT,
            &[
                VIEW_WORK_PACKAGES,
                mutation::ADD_WORK_PACKAGES,
                COPY_WORK_PACKAGES,
                ASSIGN_VERSIONS,
                MANAGE_SUBTASKS,
                MANAGE_WORK_PACKAGE_RELATIONS,
            ],
        );
        f.wp = Ok(Some(original()));
        // The original's parent, in the same project.
        f.others.insert(50, {
            let mut p = original();
            p.id = 50;
            p.parent_id = None;
            p
        });
        // What the original's version, responsible person and category are checked against.
        f.assignable_versions = vec![3];
        f.assignable_users = vec![8, 9];
        f.categories = vec![2];
        f
    }

    fn duplicator() -> Fake {
        let mut f = Fake::new().member_of(PROJECT, &DUPLICATOR);
        f.wp = Ok(Some(original()));
        f
    }

    #[tokio::test]
    async fn the_copy_form_opens_prefilled_for_a_permitted_member() {
        let (who, none) = (alice(), HeaderMap::new());
        let resp = copy_form_core(&duplicator(), 101, &ctx(Some(&who), &none, false)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let html = body(resp).await;
        assert!(html.contains("value=\"Source subject\""), "{html}");
        assert!(html.contains("Source body"), "{html}");
        assert!(
            html.contains("<input type=\"hidden\" name=\"copied_from\" value=\"101\">"),
            "{html}"
        );
        assert!(
            html.contains("<input type=\"hidden\" name=\"project_id\" value=\"10\">"),
            "{html}"
        );
    }

    /// The Duplicate link, the copy form and the create that carries `copied_from` give one
    /// answer for every kind of caller.
    #[tokio::test]
    async fn the_duplicate_link_the_form_and_the_create_agree_across_callers() {
        let alice = alice();
        let none = HeaderMap::new();
        let with = |project: i64, perms: &[&str]| {
            let mut f = Fake::new().member_of(project, perms);
            f.wp = Ok(Some(original()));
            f
        };
        let may_add_only = with(PROJECT, &[VIEW_WORK_PACKAGES, mutation::ADD_WORK_PACKAGES]);
        let may_copy_only = with(PROJECT, &[VIEW_WORK_PACKAGES, COPY_WORK_PACKAGES]);
        let may_edit_only = with(PROJECT, &[VIEW_WORK_PACKAGES, EDIT_WORK_PACKAGES]);
        // Add and copy but no view: OpenProject could not read the original for the form.
        let blind = with(PROJECT, &[mutation::ADD_WORK_PACKAGES, COPY_WORK_PACKAGES]);
        let may_all = duplicator();
        // View and add in the original's project, copy only through a membership elsewhere:
        // the page route asks for `copy_work_packages` in any project.
        let mut copy_elsewhere = with(PROJECT, &[VIEW_WORK_PACKAGES, mutation::ADD_WORK_PACKAGES]);
        copy_elsewhere.memberships.insert(
            OTHER_PROJECT,
            HashSet::from([COPY_WORK_PACKAGES.to_string()]),
        );
        let mut admin = Fake::new();
        admin.admin = true;
        admin.wp = Ok(Some(original()));
        let mut elsewhere = with(OTHER_PROJECT, &DUPLICATOR);
        elsewhere.wp = Ok(Some(original()));
        let mut archived = duplicator();
        archived.active = Ok(false);
        let mut broken = duplicator();
        broken.wp = Err(StoreError("connection reset".into()));
        // (label, store, caller, the demo posture, expected)
        let cases: [(&str, &Fake, Option<&Who>, bool, bool); 12] = [
            ("add, view and copy", &may_all, Some(&alice), false, true),
            (
                "add without copy",
                &may_add_only,
                Some(&alice),
                false,
                false,
            ),
            (
                "copy without add",
                &may_copy_only,
                Some(&alice),
                false,
                false,
            ),
            (
                "add and copy without view",
                &blind,
                Some(&alice),
                false,
                false,
            ),
            ("only edit", &may_edit_only, Some(&alice), false, false),
            (
                "copy only elsewhere",
                &copy_elsewhere,
                Some(&alice),
                false,
                true,
            ),
            ("admin", &admin, Some(&alice), false, true),
            (
                "member of another project",
                &elsewhere,
                Some(&alice),
                false,
                false,
            ),
            ("archived project", &archived, Some(&alice), false, false),
            ("signed out", &may_all, None, false, false),
            // The demo posture lets an anonymous principal pass every permission, so the
            // sign-in guard is the only thing that refuses it.
            ("anonymous, demo posture", &may_all, None, true, false),
            ("store fault", &broken, Some(&alice), false, false),
        ];
        let mut shown_any = false;
        for (label, fake, who, demo, expect) in cases {
            let cx = ctx(who, &none, demo);
            let opens = copy_form_core(fake, 101, &cx).await.status() == StatusCode::OK;
            let bar = wp_detail_toolbar(fake, &cx, 101).await.html;
            let shown = bar.contains("href=\"/work_packages/101/copy\"");
            assert_eq!(shown, expect, "{label}: {bar}");
            assert_eq!(shown, opens, "{label}: link and form disagree");
            // The create refuses exactly where the form does.
            let c = cookie();
            let headers = headers_with_cookie(&c);
            let form = create_form(
                &c,
                &[
                    ("project_id", "10"),
                    ("subject", "x"),
                    ("copied_from", "101"),
                ],
            );
            let (writes, relations) = (
                fake.inserts.lock().unwrap().len(),
                fake.relations.lock().unwrap().len(),
            );
            let created = create_core(&PageStore(fake), &ctx(who, &headers, demo), &form)
                .await
                .status()
                == StatusCode::SEE_OTHER;
            assert_eq!(created, opens, "{label}: create and form disagree");
            if !created {
                assert_eq!(fake.inserts.lock().unwrap().len(), writes, "{label}: wrote");
                assert_eq!(
                    fake.relations.lock().unwrap().len(),
                    relations,
                    "{label}: related"
                );
            }
            shown_any |= shown;
        }
        assert!(shown_any, "shown to someone, or this proves nothing");
    }

    /// The copy form turns a signed-out caller away with the sign-in message, even in the demo
    /// posture where an anonymous principal would pass every permission check.
    #[tokio::test]
    async fn the_copy_form_asks_a_signed_out_caller_to_sign_in() {
        let none = HeaderMap::new();
        for demo in [false, true] {
            let resp = copy_form_core(&duplicator(), 101, &ctx(None, &none, demo)).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "demo={demo}");
            assert!(body(resp).await.contains(SIGN_IN_TO_EDIT), "demo={demo}");
        }
    }

    /// A work package the caller may not view answers exactly like an id that names nothing, on
    /// the copy form and on the create, so the answer is not an existence oracle; one the caller
    /// may view but not duplicate is a plain 403.
    #[tokio::test]
    async fn a_hidden_original_answers_like_an_unknown_one() {
        let (who, none) = (alice(), HeaderMap::new());
        let cx = ctx(Some(&who), &none, false);
        let mut hidden =
            Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES, COPY_WORK_PACKAGES]);
        hidden.wp = Ok(Some(original()));
        let mut unknown = Fake::new();
        unknown.wp = Ok(None);
        let (h, u) = (
            copy_form_core(&hidden, 101, &cx).await,
            copy_form_core(&unknown, 101, &cx).await,
        );
        assert_eq!(
            (h.status(), u.status()),
            (StatusCode::NOT_FOUND, StatusCode::NOT_FOUND)
        );
        assert_eq!(body(h).await, body(u).await);
        let c = cookie();
        let headers = headers_with_cookie(&c);
        let form = create_form(
            &c,
            &[
                ("project_id", "10"),
                ("subject", "x"),
                ("copied_from", "101"),
            ],
        );
        let cx = ctx(Some(&who), &headers, false);
        let (h, u) = (
            create_core(&PageStore(&hidden), &cx, &form).await,
            create_core(&PageStore(&unknown), &cx, &form).await,
        );
        assert_eq!(
            (h.status(), u.status()),
            (StatusCode::NOT_FOUND, StatusCode::NOT_FOUND)
        );
        assert_eq!(body(h).await, body(u).await);
        // Viewable but not duplicable: the caller can see it exists, so 403 leaks nothing.
        let mut viewable = Fake::new().member_of(PROJECT, &[VIEW_WORK_PACKAGES]);
        viewable.wp = Ok(Some(original()));
        let none = HeaderMap::new();
        let resp = copy_form_core(&viewable, 101, &ctx(Some(&who), &none, false)).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn the_copy_form_answers_404_for_an_unknown_original() {
        let (who, none) = (alice(), HeaderMap::new());
        let mut gone = duplicator();
        gone.wp = Ok(None);
        let resp = copy_form_core(&gone, 101, &ctx(Some(&who), &none, false)).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_duplicate_is_created_with_the_originals_attributes_and_one_relates_relation() {
        let fake = carrier();
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let form = create_form(
            &c,
            &[
                ("project_id", "10"),
                ("subject", "Edited copy"),
                ("assigned_to_id", "8"),
                ("priority_id", "5"),
                ("copied_from", "101"),
            ],
        );
        let resp = create_core(&PageStore(&fake), &ctx(Some(&who), &headers, false), &form).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{}", body(resp).await);
        assert_eq!(resp.headers()[header::LOCATION], "/work_packages/500");
        let inserts = fake.inserts.lock().unwrap();
        assert_eq!(inserts.len(), 1);
        let dto = &inserts[0];
        // The edited subject is kept; assignee and priority are the original's; the attributes
        // the form does not carry come from the original.
        assert_eq!(dto.subject, "Edited copy");
        assert_eq!((dto.assigned_to_id, dto.priority_id), (Some(8), Some(5)));
        assert_eq!(
            (
                dto.version_id,
                dto.parent_id,
                dto.category_id,
                dto.responsible_id
            ),
            (Some(3), Some(50), Some(2), Some(9))
        );
        // Exactly one relation: from the copy to the original, of type relates.
        let relations = fake.relations.lock().unwrap();
        assert_eq!(relations.len(), 1);
        let r = &relations[0];
        assert_eq!(
            (r.from_id, r.to_id, r.relation_type.as_str()),
            (500, 101, "relates")
        );
    }

    /// Create the duplicate of `original()` on `fake` and return the response and the one row it
    /// inserted (if any).
    async fn duplicate_on(
        fake: &Fake,
    ) -> (Response, Option<op_db::work_packages::CreateWorkPackageDto>) {
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let form = create_form(
            &c,
            &[
                ("project_id", "10"),
                ("subject", "c"),
                ("copied_from", "101"),
            ],
        );
        let resp = create_core(&PageStore(fake), &ctx(Some(&who), &headers, false), &form).await;
        let row = fake.inserts.lock().unwrap().first().cloned();
        (resp, row)
    }

    fn location(resp: &Response) -> String {
        resp.headers()[header::LOCATION]
            .to_str()
            .unwrap()
            .to_owned()
    }

    /// Everything the original has passes the create contract's checks for the copy, so all four
    /// server-carried attributes are carried and the copy is not flagged.
    #[tokio::test]
    async fn a_duplicate_carries_what_the_contract_would_accept() {
        let (resp, row) = duplicate_on(&carrier()).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(location(&resp), "/work_packages/500");
        let dto = row.unwrap();
        assert_eq!(
            (
                dto.version_id,
                dto.parent_id,
                dto.category_id,
                dto.responsible_id
            ),
            (Some(3), Some(50), Some(2), Some(9))
        );
    }

    /// Each server-carried attribute is dropped when OpenProject's create contract would refuse
    /// it for the copy, the copy is still created with the rest, and the redirect names exactly
    /// the dropped attribute. One case per rule, each on a store that carries everything else.
    #[tokio::test]
    async fn a_duplicate_drops_and_names_each_attribute_the_contract_would_refuse() {
        let without = |mut f: Fake, perm: &str| {
            f.memberships.get_mut(&PROJECT).unwrap().remove(perm);
            f
        };
        let mut milestone_parent = carrier();
        milestone_parent.milestone = true;
        let mut parent_elsewhere = carrier();
        parent_elsewhere.others.insert(50, {
            let mut p = original();
            p.id = 50;
            p.project_id = OTHER_PROJECT;
            p
        });
        // The caller may view the parent and manage subtasks in its project, so only the
        // other-project rule can drop it.
        parent_elsewhere.memberships.insert(
            OTHER_PROJECT,
            HashSet::from([VIEW_WORK_PACKAGES.to_string(), MANAGE_SUBTASKS.to_string()]),
        );
        let mut closed_version = carrier();
        closed_version.assignable_versions = vec![];
        let mut other_category = carrier();
        other_category.categories = vec![7];
        let mut nobody_to_assign = carrier();
        nobody_to_assign.assignable_users = vec![];
        // (label, store, dropped attribute, the four attributes the copy gets:
        //  version, parent, category, responsible)
        let cases = [
            (
                "no manage_subtasks",
                without(carrier(), MANAGE_SUBTASKS),
                "parent",
                (Some(3), None, Some(2), Some(9)),
            ),
            (
                "parent is a milestone",
                milestone_parent,
                "parent",
                (Some(3), None, Some(2), Some(9)),
            ),
            (
                "parent in a project the caller may view, but another project",
                parent_elsewhere,
                "parent",
                (Some(3), None, Some(2), Some(9)),
            ),
            (
                "no assign_versions",
                without(carrier(), ASSIGN_VERSIONS),
                "version",
                (None, Some(50), Some(2), Some(9)),
            ),
            (
                "version closed or not shared",
                closed_version,
                "version",
                (None, Some(50), Some(2), Some(9)),
            ),
            (
                "category of another project",
                other_category,
                "category",
                (Some(3), Some(50), None, Some(9)),
            ),
            (
                "responsible not assignable",
                nobody_to_assign,
                "responsible",
                (Some(3), Some(50), Some(2), None),
            ),
        ];
        for (label, fake, dropped, carried) in cases {
            let (resp, row) = duplicate_on(&fake).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{label}");
            assert_eq!(
                location(&resp),
                format!("/work_packages/500?copy_dropped={dropped}"),
                "{label}"
            );
            let dto = row.unwrap_or_else(|| panic!("{label}: nothing created"));
            assert_eq!(
                (
                    dto.version_id,
                    dto.parent_id,
                    dto.category_id,
                    dto.responsible_id
                ),
                carried,
                "{label}"
            );
        }
    }

    /// The scenario the permission checks exist for: the original's parent is in a project the
    /// caller cannot view. The copy must not become its child, and must not reveal it either.
    #[tokio::test]
    async fn a_duplicate_does_not_become_the_child_of_a_parent_the_caller_cannot_view() {
        let mut fake = carrier();
        fake.others.insert(50, {
            let mut p = original();
            p.id = 50;
            p.project_id = OTHER_PROJECT;
            p
        });
        // No membership at all in OTHER_PROJECT: the parent is invisible to the caller.
        let (resp, row) = duplicate_on(&fake).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(row.unwrap().parent_id, None);
        assert_eq!(location(&resp), "/work_packages/500?copy_dropped=parent");
    }

    /// Post a create for `PROJECT` with `extra` fields on top of subject and project, and return
    /// the response.
    async fn create_with(fake: &Fake, extra: &[(&str, &str)]) -> Response {
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let mut fields = vec![("project_id", "10"), ("subject", "c")];
        fields.extend_from_slice(extra);
        let form = create_form(&c, &fields);
        create_core(&PageStore(fake), &ctx(Some(&who), &headers, false), &form).await
    }

    /// The assignee is validated against the project's assignable people, like the responsible
    /// person: for a duplicate and for a plain create. One case per kind of refusal the store
    /// answers with "not in the list" (a locked person, a person with no assignable role, a
    /// non-member are all absent from it); nothing is stored and no relation is added.
    #[tokio::test]
    async fn an_assignee_who_cannot_be_assigned_is_refused_with_nothing_stored() {
        for (label, assignee) in [("locked", "7"), ("not assignable or not a member", "8")] {
            for copy in [false, true] {
                let mut fake = carrier();
                // Locked 7 and non-assignable 8 are both absent from the list.
                fake.assignable_users = vec![9];
                let mut extra = vec![("assigned_to_id", assignee)];
                if copy {
                    extra.push(("copied_from", "101"));
                }
                let resp = create_with(&fake, &extra).await;
                assert_eq!(
                    resp.status(),
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "{label} copy={copy}"
                );
                let html = body(resp).await;
                assert!(
                    html.contains("not allowed to be &#39;Assignee&#39;")
                        || html.contains("not allowed to be 'Assignee'"),
                    "{label} copy={copy}: {html}"
                );
                assert!(fake.inserts.lock().unwrap().is_empty(), "{label}: stored");
                assert!(
                    fake.relations.lock().unwrap().is_empty(),
                    "{label}: related"
                );
            }
        }
    }

    /// An assignable assignee, and a blank or zero one (which the contract does not check), is
    /// accepted, for a duplicate and a plain create.
    #[tokio::test]
    async fn an_assignable_assignee_creates() {
        for copy in [false, true] {
            for (assignee, expected) in [("8", Some(8)), ("0", Some(0)), ("", None)] {
                let fake = carrier();
                let mut extra = vec![("assigned_to_id", assignee)];
                if copy {
                    extra.push(("copied_from", "101"));
                }
                let resp = create_with(&fake, &extra).await;
                assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{assignee:?} {copy}");
                let inserts = fake.inserts.lock().unwrap();
                assert_eq!(inserts.len(), 1);
                assert_eq!(inserts[0].assigned_to_id, expected, "{assignee:?} {copy}");
            }
        }
    }

    /// A caller who may not add work packages in the project gets the create's own refusal, not
    /// an answer about who is assignable there. Disable-check: reading the list before the
    /// permission would turn this 403 into a 422.
    #[tokio::test]
    async fn the_assignee_list_is_not_read_for_a_caller_who_may_not_add() {
        let mut fake = Fake::new().member_of(PROJECT, &[VIEW_WORK_PACKAGES]);
        fake.assignable_users = vec![9];
        let resp = create_with(&fake, &[("assigned_to_id", "7")]).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(fake.inserts.lock().unwrap().is_empty());
        // The same caller with the permission is told.
        let mut allowed = Fake::new().member_of(PROJECT, &[mutation::ADD_WORK_PACKAGES]);
        allowed.assignable_users = vec![9];
        let resp = create_with(&allowed, &[("assigned_to_id", "7")]).await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    /// A fault reading the assignable people for the assignee is a 500 and writes nothing.
    #[tokio::test]
    async fn a_fault_reading_the_assignees_writes_nothing() {
        let mut fake = carrier();
        fake.lists_fail = vec!["people"];
        let resp = create_with(&fake, &[("assigned_to_id", "8")]).await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(fake.inserts.lock().unwrap().is_empty());
    }

    /// A duplicate whose `parent_id` is posted by hand gets the create's parent check, not the
    /// original's parent: a parent the caller cannot view and a milestone are refused, and
    /// nothing is stored or related.
    #[tokio::test]
    async fn a_duplicate_with_a_hand_posted_parent_is_checked_like_a_create() {
        let mut hidden = carrier();
        hidden.others.insert(60, {
            let mut p = original();
            p.id = 60;
            p.project_id = OTHER_PROJECT;
            p
        });
        let mut milestone = carrier();
        milestone.milestone = true;
        for (label, fake, parent, message) in [
            ("hidden parent", hidden, "60", "Parent may not be accessed."),
            (
                "milestone parent",
                milestone,
                "50",
                "Parent cannot be a milestone.",
            ),
        ] {
            let resp = create_with(&fake, &[("copied_from", "101"), ("parent_id", parent)]).await;
            assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY, "{label}");
            assert!(body(resp).await.contains(message), "{label}");
            assert!(fake.inserts.lock().unwrap().is_empty(), "{label}: stored");
            assert!(
                fake.relations.lock().unwrap().is_empty(),
                "{label}: related"
            );
        }
    }

    /// A fault reading any one of the lists the carried attributes are checked against is a 500
    /// and writes nothing: an attribute is never dropped, or carried, on a guess. Each list is
    /// failed alone, so none can hide behind another's error.
    #[tokio::test]
    async fn a_fault_reading_an_assignable_list_writes_nothing() {
        for list in ["versions", "people", "categories"] {
            let mut fake = carrier();
            fake.lists_fail = vec![list];
            let (resp, row) = duplicate_on(&fake).await;
            assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR, "{list}");
            assert!(row.is_none(), "{list}: wrote");
            assert!(fake.relations.lock().unwrap().is_empty(), "{list}: related");
        }
    }

    /// The notice on the detail page reads only the four attribute names a duplicate can drop.
    #[test]
    fn the_dropped_attribute_notice_names_only_known_attributes() {
        let q = |v: &str| HashMap::from([("copy_dropped".to_string(), v.to_string())]);
        assert_eq!(copy_dropped_notice(&HashMap::new()), "");
        let html = copy_dropped_notice(&q("responsible,parent"));
        assert!(
            html.contains("original's parent, responsible person"),
            "fixed order, readable names: {html}"
        );
        // Nothing else is echoed.
        assert_eq!(copy_dropped_notice(&q("<script>alert(1)</script>,id")), "");
        let html = copy_dropped_notice(&q("version,<b>x</b>"));
        assert!(
            html.contains("original's version:") && !html.contains("<b>"),
            "{html}"
        );
    }

    /// A failed relation insert leaves the copy, with no relation and no notice (the relation is
    /// not an attribute of the copy).
    #[tokio::test]
    async fn a_failed_relation_insert_still_creates_the_copy() {
        let mut fake = carrier();
        fake.relation_fails = true;
        let (resp, row) = duplicate_on(&fake).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(location(&resp), "/work_packages/500");
        assert!(row.is_some());
        assert!(fake.relations.lock().unwrap().is_empty());
    }

    /// A plain create, with no `copied_from`, adds no relation and takes nothing from any
    /// other work package; a version and a category posted by hand are ignored.
    #[tokio::test]
    async fn a_plain_create_adds_no_relation_and_ignores_copy_only_fields() {
        let fake = duplicator();
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let form = create_form(
            &c,
            &[
                ("project_id", "10"),
                ("subject", "Plain"),
                ("version_id", "3"),
                ("category_id", "2"),
            ],
        );
        let resp = create_core(&PageStore(&fake), &ctx(Some(&who), &headers, false), &form).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert!(fake.relations.lock().unwrap().is_empty());
        let inserts = fake.inserts.lock().unwrap();
        assert_eq!((inserts[0].version_id, inserts[0].parent_id), (None, None));
    }

    /// Without `manage_work_package_relations` the copy is created and no relation is added,
    /// the way the relation API refuses the browser's second request.
    #[tokio::test]
    async fn the_relation_needs_manage_work_package_relations() {
        let mut with = duplicator();
        with.memberships
            .get_mut(&PROJECT)
            .unwrap()
            .insert(MANAGE_WORK_PACKAGE_RELATIONS.to_string());
        let without = duplicator();
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let form = create_form(
            &c,
            &[
                ("project_id", "10"),
                ("subject", "c"),
                ("copied_from", "101"),
            ],
        );
        for (fake, expected) in [(&with, 1), (&without, 0)] {
            let resp =
                create_core(&PageStore(fake), &ctx(Some(&who), &headers, false), &form).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            assert_eq!(fake.inserts.lock().unwrap().len(), 1);
            assert_eq!(fake.relations.lock().unwrap().len(), expected);
        }
    }

    /// The relation is its own request, made against the project as it is when the copy is
    /// saved: an archived project, or one whose state cannot be read, gets no relation. The
    /// copy and its redirect are not the helper's to undo, so the helper is tested directly (the
    /// fake's project state cannot change between the create and the relation step).
    #[tokio::test]
    async fn the_relation_is_refused_in_an_archived_project_and_when_the_state_is_unreadable() {
        let caller = Caller::Actor {
            login: "alice".into(),
        };
        let mut copy = original();
        copy.id = 500;
        let mut active = carrier();
        active.active = Ok(true);
        let mut archived = carrier();
        archived.active = Ok(false);
        let mut unreadable = carrier();
        unreadable.active = Err(StoreError("boom".into()));
        for (label, fake, expected) in [
            ("active", &active, 1),
            ("archived", &archived, 0),
            ("unreadable", &unreadable, 0),
        ] {
            relate_copy_to_original(&PageStore(fake), &caller, &copy, 101).await;
            assert_eq!(fake.relations.lock().unwrap().len(), expected, "{label}");
        }
    }

    /// A refused create adds no relation: an invalid copy (422), a copy posted for another
    /// project than its original's, and an unreadable `copied_from`.
    #[tokio::test]
    async fn a_refused_duplicate_adds_no_relation() {
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let mut adds_elsewhere = duplicator();
        adds_elsewhere.memberships.insert(
            OTHER_PROJECT,
            DUPLICATOR.iter().map(|p| p.to_string()).collect(),
        );
        let cases = [
            (
                "bad date",
                &duplicator(),
                vec![("project_id", "10"), ("due_date", "soon")],
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                "other project",
                &adds_elsewhere,
                vec![("project_id", "20"), ("subject", "x")],
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                "unreadable copied_from",
                &duplicator(),
                vec![
                    ("project_id", "10"),
                    ("subject", "x"),
                    ("copied_from", "abc"),
                ],
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ];
        for (label, fake, mut fields, status) in cases {
            if !fields.iter().any(|(k, _)| *k == "copied_from") {
                fields.push(("copied_from", "101"));
            }
            let form = create_form(&c, &fields);
            let resp =
                create_core(&PageStore(fake), &ctx(Some(&who), &headers, false), &form).await;
            assert_eq!(resp.status(), status, "{label}");
            assert!(fake.inserts.lock().unwrap().is_empty(), "{label}: wrote");
            assert!(
                fake.relations.lock().unwrap().is_empty(),
                "{label}: related"
            );
        }
    }

    #[tokio::test]
    async fn a_refused_duplicate_links_back_to_its_copy_form() {
        let fake = duplicator();
        let (who, c) = (alice(), cookie());
        let headers = headers_with_cookie(&c);
        let form = create_form(
            &c,
            &[
                ("project_id", "10"),
                ("due_date", "soon"),
                ("copied_from", "101"),
            ],
        );
        let resp = create_core(&PageStore(&fake), &ctx(Some(&who), &headers, false), &form).await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let html = body(resp).await;
        assert!(html.contains("href=\"/work_packages/101/copy\""), "{html}");
    }
}
