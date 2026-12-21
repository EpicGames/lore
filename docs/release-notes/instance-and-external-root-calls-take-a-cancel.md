---
type: feature
---

- `lore-capi`: `lore_repository_instance_clone`, `lore_repository_instance_move`,
  `lore_repository_instance_delete`, `lore_repository_instance_prune`,
  `lore_repository_update_path`, `lore_repository_delete` and `lore_service_set_external_directory`,
  and their `_async` forms, stop when their cancel token is cancelled while they run in the calling
  process, and complete with `LORE_ERROR_CODE_CANCELLED`. `lore_repository_instance_clone` stops
  before and during its copy, before each entry, and removes what it copied, leaving nothing at its
  destination; once it places the copy it runs to its end. A move stops only before it changes
  anything, and from there runs to its end. A delete stops only before it removes the instance's
  registration, and from there runs to its end. A stop before the delete removes the registration
  may follow the changes that opening an instance for writing makes, such as moving legacy
  file-based anchors to the new records. A prune stops between two registrations, each removed or
  kept, and reports those it removed. An update of the path stops before it writes
  the registration. A repository delete stops before it asks the remote to delete the repository.
  A move of the external root stops before it stops the service, or before its final switch, where
  it undoes the move as a failed move does. An adopt or an abandon of the external root stops
  before it writes anything. A cancelled call that has stopped the service starts it again, unless
  the service is of another build. The service may not be running when the call completes. A call
  on a virtual instance runs to its end, and the caller's cancel does not stop a call once it is
  relayed to the service process.
