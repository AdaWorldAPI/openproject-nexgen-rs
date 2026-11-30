# 0004 — The work-package lists as a dual page

Status: accepted (owner layout, 2026-11-30). Follows the K2 lists (`GET /work_packages`,
`GET /projects/:id/work_packages`).

## OpenProject behaviour

OpenProject's work-package list has a split screen: the list on the left, the selected work
package's details on the right. In OpenProject 2725194 that is the split view component
(`frontend/src/app/features/work-packages/routing/wp-split-view/`, registered as the custom
element `opce-wp-split-view` in `frontend/src/app/app.module.ts:401`).

## Port

The two list routes render on the shared `a2ui-layout` grid in `LayoutMode::MainWide` (210px menu |
centre | 70px rail). The centre carries the `.a2-duo` class, which splits it into two equal planes:
1920px = 210 + 2 × 820 + 70 (`a2ui-layout` pins this arithmetic in its tests). The two planes are
`<div class="plane" data-plane="1|2">` inside `<div class="region-center a2-duo">`. The rail is the
`<aside class="region-right_panel … rightmenu" data-region="rail">`, holding the tool icons (DP3);
the dual page always
renders it, whatever the region mask says, because the grid has the column either way.

- **Left plane (navigator).** Each project is a folder: 📂 when it holds the selected work package
  (or is the only project listed, on `/projects/:id/work_packages`), 📁 otherwise. Beneath it the
  project's open work packages form a tree by `parent_id`; a work package with children shows
  📁, or 📂 when it is the selected one or an ancestor of it. A work package whose parent is not
  among the listed rows of its project (closed, truncated, or in another project) is a root.
  A link keeps the list in place and selects with `?open=<work package id>`, preserving a valid
  `sort=subject:asc|desc`.
- **Right plane (preview).** With a selected work package: `render_wp_detail` plus an "Open full
  page" link to `/work_packages/:id`. Otherwise an overview: one row per open status, in status
  position order, with the number of listed work packages in it.
- **Selection is scoped to the list.** An `open` id that is not in the list (unknown, closed, or
  another project's on the per-project route) selects nothing and shows the overview; it is not
  an error.
- **Data rules are K2's.** Open work packages only (`find_open`), newest first, subject sort on
  request, truncation note unchanged. `open_sorted` is the one place the rule lives; both
  `render_wp_list` and the navigator use it.
- **Phone width.** `PHONE_CSS` (emitted last) makes `.a2-duo` a block, so the planes stack.

## DP2 — overview views in the right plane

With nothing selected the right plane offers three overviews behind a plain link parameter,
`?pane=status|board|calendar` (absent or unknown is `status`). The tabs "Status · Board · Calendar"
sit above the overview, the current one marked `aria-current`; they keep the list's `sort` and drop
`open` and `month`. A selected work package replaces the overview and shows no tabs.

The overview survives a click. While the request shows the board or the calendar, the navigator's
sort control keeps `pane` (and `month` for the calendar), so sorting on the board stays on the
board. Board cards and calendar entries select with `?open=` plus `pane` (and `month`) and the
sort. When a selection arrives with `pane=board` or `pane=calendar`, the detail shows a
"← Board" or "← Calendar" link back to that overview, keeping the scope, the sort and the month.
Navigator tree links carry no `pane`: choosing from the tree is not a way back to an overview. Every
href separates its parameters with `&amp;`. Board cards and calendar entries follow the requested
sort.

- **Status** is the K2-era per-status count table.
- **Board** is a kanban: one column per open status in the status position order (the order the
  status table uses; a status the lookup lacks follows, as `#id`), empty columns included with a 0
  count. Each card links `?open=<id>` (with the pane and the sort) and shows the assignee and due
  date when present. It works like OpenProject's Status action board (all open statuses as
  columns); OpenProject also offers assignee/version/subproject/subtask action boards and free
  boards (`frontend/src/app/features/boards`).
- **Calendar** is a Monday-first month grid (7 columns, weeks as rows) for `?month=YYYY-MM`. A
  month is exactly four ASCII digits, a dash and two ASCII digits, the year in 1..=9999 and the
  month in 1..=12; anything else (`+202-01`, `2026-+1`, `0000-01`, `2026-13`) is an absent month,
  which is the month of the earliest due date in the list. With no due date there is only the note
  "No work package in this list has a due date." Previous/next links keep `pane=calendar` and
  `sort`, and are offered only while the target year is within 1..=9999. OpenProject shows
  start→due; this port uses `due_date` only.

All three are pure renderers over the rows the list already loaded; no new query.

## DP3 — the tool rail

The 70px rail holds `<nav class="rail-tools" aria-label="Tools">`, a vertical stack of icon links
(44px tap targets, brand tokens only). Each is a plain link to an existing page, with the text label
in `title` and `aria-label`, and each is shown only when the caller may use that page. The nav is
always rendered, empty when nothing applies, so the column stays.

| Icon | Target | Shown when |
|---|---|---|
| ✏️ Edit | `/work_packages/<id>/edit` | a work package is selected and signed in and `authorize_update` allows |
| 🗑️ Delete | `/work_packages/<id>/delete` | a work package is selected and signed in and `authorize_delete` allows |
| ↗ Open full page | `/work_packages/<id>` | a work package is selected (`?open=` names a work package of the list) |
| ➕ New work package | `/work_packages/new?project_id=<id>` on `/projects/:id/work_packages`; `/work_packages/new` on `/work_packages` | signed in and `add_work_packages` in an active project |

- **Same checks as the pages.** Edit and Delete use `wp_edit_delete_rights`, the code the detail
  toolbar uses (`authorize_update`, `authorize_delete`). New on a project's list uses the check
  `new_form_core` runs for a fixed project (`project_active`, `principal`,
  `write_guard::may(…, ADD_WORK_PACKAGES)`). The tests assert that the rail and the target page
  agree for each kind of caller, for New (per project and on the global list), Edit and Delete:
  the icon is present exactly when the new form, the edit form or the delete confirmation opens.
  An anonymous caller never gets Edit, Delete or New, also under `OP_ALLOW_ANONYMOUS`.
- **Global list.** The new form there asks for a project, so New is shown when the caller may add
  in at least one project. `WpStore::add_grants` answers it in at most two queries, however many
  projects there are, with `mutation::may`'s rules: an unprovisioned or locked user, or none, gets
  nothing; an admin may add in every active project (so the icon needs at least one active project
  on the list); anyone else gets the active projects returned by one query,
  `MemberRepository::active_project_ids_with_permission`, which joins `members` (the project's own
  member rows, `entity_type IS NULL`) to `member_roles`, `role_permissions` and `projects WHERE
  active`. The icon is shown when that set is not empty. The SQL was run against the migrated
  schema in a scratch PostgreSQL: it returned only the project where a role grants the permission,
  and left out an archived project, a viewer-only membership, an entity-scoped member and a global
  member. No test in the suite runs it, because the suite has no Postgres.
- **Caching.** Both list pages and the work-package detail page are per-user, so they answer with
  `Cache-Control: private, no-store`. A unit test pins the header helper; the handlers need
  Postgres and have no handler-level test.
- **Selection is the list's.** An `open` id that is not in the list shows no work-package tools, as
  it shows the overview.
- **Phone width.** The existing phone rule hides the rail (`aside.sidemenu-region.rightmenu`); the
  selected work package's "Open full page" link remains in the right plane.

## Decision

The folder navigator is the port's choice for the 820px left plane, with the owner's layout. It is
not OpenProject's table: the column table `render_wp_list` remains in the code and is no longer
what the two list routes render.

Not done: the navigator lists every open work package of the fetched page (at most `LIST_LIMIT`,
500) without collapsing folders; a project with thousands of open work packages shows the newest
500, with the truncation note.

**Revisit when** a project's open work packages outgrow one page and folders must load their children on demand.
