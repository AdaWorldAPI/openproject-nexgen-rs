# 0005 — Duplicate is offered where its page opens

Status: accepted (Klickwege row 32). Number chosen next after 0004; renumber on merge if a parallel
branch took it.

## OpenProject behaviour

- The Duplicate action on the full page links to `work_packages/:id/copy`. The API representer
  shows that link when the user has `add_work_packages` in the project
  (`lib/api/v3/work_packages/work_package_representer.rb:110-120`, `add_work_packages_allowed?` at
  `:848-851`).
- The `copy` page itself is authorized by the route map, which lists `work_packages: %i[copy]` under
  `copy_work_packages` (`config/initializers/permissions.rb:339-347`), and `add_work_packages` does
  not include it (`:314-321`). The controller authorizes through
  `load_and_authorize_in_optional_project` (`app/controllers/work_packages_controller.rb:51,124-131`).
- Saving the copy is a create, so it needs `add_work_packages` (`WorkPackages::CopyService#create`
  calls `CreateService`, `app/services/work_packages/copy_service.rb:72-80`).
- The copy is related to the original by the browser, in a second request after the copy is saved:
  `addCommonRelation(copy, 'relates', original)` (`frontend/.../wp-copy/wp-copy.controller.ts:55-61`),
  posting `from = copy`, `to = original`, `type = relates`
  (`wp-relations.service.ts:185-204`). That request needs `manage_work_package_relations`.

## Divergence

A user with `add_work_packages` but without `copy_work_packages` sees the link in OpenProject and
is refused at the page. The port offers the link only when the page opens: the toolbar link, the
form (`GET /work_packages/:id/copy`) and the create that carries `copied_from` all use one decision
(`authorize_copy`): signed in, and `view_work_packages`, `add_work_packages` and
`copy_work_packages` in the original's project. The end-to-end outcome for every caller is the same
as OpenProject's; only the dead link is gone.

The relation is added by the same create request, after the copy is committed, because the port has
no second browser request. As in OpenProject it is separate from the copy: without
`manage_work_package_relations` the copy is created and no relation is added; a failed insert is
logged and the copy stands.

## What the copy carries

Type, status, subject, description, assignee, priority, start and due dates and estimated hours are
prefilled in the form and posted. Version, parent, category and responsible are not in the form: the
create takes them from the original on the server (`copy_service.rb:82-102`), never from the posted
values, and refuses a copy posted for another project than its original's.

## Gaps

Custom fields, attachments, watchers and share members (`copy_service.rb:56-70`), the percent
complete and the "copy options" are not carried.
