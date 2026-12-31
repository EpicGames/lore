// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! The read of a repository's built-in metadata keys.
use std::sync::Arc;

use lore_base::error::is_absent;
use lore_base::error::is_damaged;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Context;
use lore_revision::metadata::Metadata;
use lore_revision::metadata::MetadataType;
use lore_revision::repository;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryMetadata;
use lore_revision::state::no_link_traversal;

/// `description` is optional: absent, or holding bytes that aren't UTF-8, it reads as empty, and
/// every other key reads as stored.
#[tokio::test]
async fn an_absent_or_non_utf8_description_reads_as_empty() {
    let (immutable, mutable, execution) = crate::helper::test_store_create()
        .await
        .expect("creating the stores");
    let repository = Arc::new(RepositoryContext::new_server_context(
        immutable,
        mutable,
        Context::from(uuid::Uuid::now_v7()).into(),
        no_link_traversal(),
    ));
    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stored = RepositoryMetadata {
            name: "the-repository".to_string(),
            description: "the description".to_string(),
            default_branch: Context::from(uuid::Uuid::now_v7()),
            default_branch_name: "main".to_string(),
            creator: "the-creator".to_string(),
            created: 1_700_000_000,
        };
        let hash = repository::metadata_store(repository.clone(), stored.clone())
            .await
            .expect("storing the metadata");
        let edits: [fn(&mut Metadata); 2] = [
            |metadata| {
                metadata.remove_key(repository::DESCRIPTION);
            },
            |metadata| {
                metadata
                    .set_typed(repository::DESCRIPTION, b"\xff\xfe", MetadataType::String)
                    .expect("setting a description that isn't UTF-8");
            },
        ];
        for edit in edits {
            let mut blob = Metadata::deserialize(repository.clone(), hash)
                .await
                .expect("reading the metadata");
            edit(&mut blob);
            let edited = blob
                .serialize(repository.clone())
                .await
                .expect("storing the edited metadata");
            assert_eq!(
                repository::metadata(repository.clone(), edited)
                    .await
                    .expect("the metadata reads"),
                RepositoryMetadata {
                    description: String::new(),
                    ..stored.clone()
                }
            );
        }
    }))
    .await;
}

/// Metadata that lacks a key every repository has, or holds it as another type, reads as damaged
/// content, not as metadata the store doesn't hold.
#[tokio::test]
async fn metadata_without_a_readable_name_reads_as_damaged() {
    let (immutable, mutable, execution) = crate::helper::test_store_create()
        .await
        .expect("creating the stores");
    let repository = Arc::new(RepositoryContext::new_server_context(
        immutable,
        mutable,
        Context::from(uuid::Uuid::now_v7()).into(),
        no_link_traversal(),
    ));
    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let hash = repository::metadata_store(repository.clone(), RepositoryMetadata::default())
            .await
            .expect("storing the metadata");
        let edits: [fn(&mut Metadata); 2] = [
            |metadata| {
                metadata.remove_key(repository::NAME);
            },
            |metadata| {
                metadata
                    .set_typed(repository::NAME, b"\xff\xfe", MetadataType::String)
                    .expect("setting a name that isn't UTF-8");
            },
        ];
        for edit in edits {
            let mut blob = Metadata::deserialize(repository.clone(), hash)
                .await
                .expect("reading the metadata");
            edit(&mut blob);
            let edited = blob
                .serialize(repository.clone())
                .await
                .expect("storing the edited metadata");

            let read = repository::metadata(repository.clone(), edited).await;

            assert!(
                read.as_ref()
                    .is_err_and(|err| is_damaged(err) && !is_absent(err)),
                "{read:?}"
            );
        }
    }))
    .await;
}
