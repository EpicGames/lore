// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use std::sync::Arc;

use lore_revision::instance::InstanceId;
use lore_revision::instance::instance_key;
use lore_revision::lore::RepositoryId;
use lore_revision::repository::SALT_LORE;
use lore_storage::Hash;

/// Point the registration key of `instance_id` at `blob`, directly in the store.
pub(crate) async fn store_registration_key(
    mutable_store: &Arc<dyn lore_storage::MutableStore>,
    repository_id: RepositoryId,
    instance_id: InstanceId,
    blob: Hash,
) {
    let (key, key_type) = instance_key(SALT_LORE, instance_id);
    mutable_store
        .clone()
        .store(repository_id, key, blob, key_type)
        .await
        .expect("store registration key failed");
}
