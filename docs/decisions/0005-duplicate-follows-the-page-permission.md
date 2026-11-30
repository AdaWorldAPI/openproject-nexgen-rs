# 0005 — Duplicate is offered where its page opens

Status: accepted (Klickwege row 32). Number chosen next after 0004; renumber on merge if a parallel
branch took it.

## What "Duplicate" is in OpenProject

Duplicating one work package on the full page is a frontend flow, not `WorkPackages::CopyService`
(that service is project copy and bulk copy, Klickwege row 33).

- The toolbar entry links to `work_packages/:id/copy`. The API representer shows that link when the
  user has `add_work_packages` in the project
  (`lib/api/v3/work_packages/work_package_representer.rb:110-120`, `add_work_packages_allowed?` at
  `:848-851`).
- The page is `WorkPackagesController#copy`. Its route has no project, so the controller's
  `load_and_authorize_in_optional_project` authorizes globally: `do_authorize(..., global: true)`
  asks for `copy_work_packages` in any project, or on any shared work package
  (`app/controllers/work_packages_controller.rb:51,124-131`,
  `app/controllers/concerns/accounts/authorization.rb:83-87`). The permission is declared
  `permissible_on: %i[work_package project]` and routes `work_packages: %i[copy]`
  (`config/initializers/permissions.rb:339-347`); `add_work_packages` does not include it
  (`:314-321`).
- The page is an Angular component (`wp-copy.controller.ts`). It reads the original through the API
  as the caller (so `view_work_packages`), then `wpCreate.copyWorkPackage` posts the original's
  whole `$source` to the create form (`wp-create.service.ts:139-160`) and sets `scheduleManually`
  to `true`. The form validates every attribute for the new work package: a readonly or invalid
  attribute is an error on the form. Saving is the ordinary create through `CreateService`, which
  needs `add_work_packages` in the project the copy is saved in.
- After the copy is saved the browser relates it to the original in a second request:
  `addCommonRelation(copy, 'relates', original)` (`wp-copy.controller.ts:55-61`), posting
  `from = copy`, `to = original`, `type = relates` (`wp-relations.service.ts:185-204`). That
  request needs `manage_work_package_relations`.

## Decision

The toolbar link, the copy form (`GET /work_packages/:id/copy`) and the create that carries
`copied_from` use one decision, `authorize_copy`:

1. The caller is signed in. The demo posture (`allow_anonymous`) does not count: an anonymous
   principal would otherwise pass every permission.
2. `view_work_packages` in the original's project, else **404**, the same page as for an id that
   names nothing. A work package the caller cannot view (or one in an archived project) therefore
   does not reveal that it exists.
3. `add_work_packages` in the original's project, else 403. The copy is saved there.
4. `copy_work_packages` through a membership in **any** active project, else 403 (an admin passes).
   This is the page route's own rule; it is read from `MemberRepository
   ::active_project_ids_with_permission`, the query the global "New" tool already uses.

OpenProject shows the link on `add_work_packages` alone and lets the page refuse; the port shows the
link only where the page opens, so the end-to-end outcome for every caller is the same and only the
dead link is gone.

### Who the port refuses that OpenProject lets in

- A signed-in person whose only `copy_work_packages` comes from the non-member or anonymous role of a
  public project. The permission is read from project memberships, as the rest of the port reads
  it, not from the builtin roles.
- A person who holds `copy_work_packages` only on a work package shared with them. Work package
  shares (members with `entity_type = 'WorkPackage'`) are not modelled: the query ignores them.

If either matters for a deployment, the fix is in the store query, not in the page.

### The relation

The relation is added by the same create request, after the copy is committed, because the port has
no second browser request. As in OpenProject it is separate from the copy: without
`manage_work_package_relations` the copy is created and no relation is added; a failed insert is
logged and the copy stands.

## What the copy carries

Type, status, subject, description, assignee, priority, start and due dates and estimated hours are
prefilled in the form and posted. If the original's type, status, priority or assignee is missing
from the form's option list (a store fault, or the 500-user cap), it is added as an option so the
copy does not silently lose it.

Parent, version, category and responsible person have no form field. The server reads them from the
original and carries each one only where OpenProject's create contract would accept it for this
caller in the original's project:

- **parent**: `check_parent` (viewable, not a milestone, same project, `manage_subtasks`);
- **version**: `assign_versions`, and the version is open and shared with the project
  (`assignable_versions`);
- **category**: one of the project's categories (`validate_category`);
- **responsible**: in the project's assignable people (`validate_people_visible`,
  `base_contract.rb:111-116`; `Member.assignable`: not locked, a role with
  `work_package_assigned`).

Where the contract would refuse, OpenProject shows a readonly or invalid error on the form and the
user clears the field. The port has no field to show it on, so it **drops the attribute, creates the
copy, and names the dropped attributes in a notice** on the page the create redirects to
(`?copy_dropped=parent,version`). That silent-drop-with-notice is a divergence. A fault reading the
version, person or category list is a 500 that writes nothing; an attribute is never carried or
dropped on a guess. A duplicate is refused if posted for another project than its original's.

## Gaps

Not carried: custom fields, remaining hours, duration and `ignore_non_working_days` (all part of the
resource OpenProject posts to the create form; the port's work package row has none of them), and
`scheduleManually`, which OpenProject forces to `true` for a copy (the row has no such column).
Watchers and share members are not part of what single-package Duplicate writes, so they are not
gaps; they belong to project and bulk copy (row 33). Attachments are not carried by the port;
whether the create form honours the original's attachment links was not checked. The project-scoped
route `/projects/:p/work_packages/:id/copy` and the project picker are not served. Work package
shares are not modelled (see above).
