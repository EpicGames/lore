---
type: feature
---

- `lore-capi`: `lore_notification_subscribe` now delivers
  `LORE_EVENT_NOTIFICATION_REPOSITORY_RENAMED` (`lore_notification_repository_renamed_event_data_t`)
  with the new name, previous name, and user ID when a subscribed repository is renamed.
  `previous_name` is empty on a repeated rename where the new name is already set.
- `lore-client`: `lore notification subscribe` prints repository rename events.
