// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use lore_revision::lock::enforcement::LoreEnforcement;
use lore_revision::metadata::Metadata;
use lore_revision::metadata::MetadataType;
use lore_revision::metadata::repository::CHAIN_ENFORCEMENT;
use lore_revision::metadata::repository::LOCK_ENFORCEMENT;
use lore_revision::metadata::repository::RepositoryMetadataError;

/// The enforcement `value` stored under the lock enforcement key reads as, as `lore repository
/// info` reads it, with how many refusals it handed to the warning.
fn read(value: &[u8], kind: MetadataType) -> (LoreEnforcement, usize) {
    let mut metadata = Metadata::new();
    metadata
        .set(LOCK_ENFORCEMENT.as_bytes(), value, kind)
        .expect("the key sets");
    let mut refused = 0;
    let read = LoreEnforcement::from_entry_or_strict(
        LOCK_ENFORCEMENT,
        metadata.find_typed(LOCK_ENFORCEMENT),
        |_| refused += 1,
    );
    (read, refused)
}

/// A stored value other than `strict` or `advisory`, or one that isn't text, reads as strict and
/// hands its refusal to the warning once; `strict`, `advisory` and an absent key read as they are,
/// with no warning.
#[test]
fn a_stored_value_neither_strict_nor_advisory_reads_as_strict_with_a_warning() {
    assert_eq!(
        read(b"lenient", MetadataType::String),
        (LoreEnforcement::Strict, 1)
    );
    assert_eq!(
        read(b"advisory", MetadataType::Numeric),
        (LoreEnforcement::Strict, 1)
    );
    assert_eq!(
        read(b"advisory", MetadataType::String),
        (LoreEnforcement::Advisory, 0)
    );
    assert_eq!(
        read(b"strict", MetadataType::String),
        (LoreEnforcement::Strict, 0)
    );
    let mut refused = 0;
    assert_eq!(
        LoreEnforcement::from_entry_or_strict(
            LOCK_ENFORCEMENT,
            Metadata::new().find_typed(LOCK_ENFORCEMENT),
            |_| refused += 1,
        ),
        LoreEnforcement::Strict
    );
    assert_eq!(refused, 0);
}

/// A metadata set that gives an enforcement key a value other than the text `strict` or
/// `advisory`, as a binary payload or as other text, fails with `InvalidArguments` before it reads
/// the repository's metadata or uploads the payload: through a repository whose every read and
/// write fails, it fails with nothing else.
#[tokio::test]
async fn a_refused_enforcement_value_is_refused_before_any_read_or_upload() {
    let set = async |key: &str, value: &[u8], format: MetadataType| {
        let repository = crate::state::null_repository().await;
        lore_revision::metadata::repository::set_boxed(
            repository,
            &[key.as_bytes()],
            &[value],
            &[format],
        )
        .await
    };
    lore_base::runtime::LORE_CONTEXT
        .scope(
            crate::fs::filesystem_provider::setup_test_execution(),
            async {
                for (key, value, format) in [
                    (LOCK_ENFORCEMENT, &b"strict"[..], MetadataType::Binary),
                    (CHAIN_ENFORCEMENT, &b"loose"[..], MetadataType::String),
                ] {
                    let refused = set(key, value, format).await;
                    assert!(
                        matches!(refused, Err(RepositoryMetadataError::InvalidArguments(_))),
                        "{key}: got {refused:?}"
                    );
                }
            },
        )
        .await;
}
