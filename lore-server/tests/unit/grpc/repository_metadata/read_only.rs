// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The read-only keys a repository metadata write keeps: it adds, changes and removes none of
//! them, and changes the other keys beside them.
use lore_base::types::Context;
use lore_revision::metadata::Metadata;
use lore_revision::metadata::repository::READ_ONLY_KEYS;
use lore_revision::repository;
use lore_server::grpc::repository_metadata::validate_read_only_fields;
use tonic::Code;

/// Metadata with every read-only key set to a known value, so a test changes exactly one of
/// them and the refusal is attributable to that change.
fn baseline() -> Metadata {
    let mut metadata = Metadata::new();
    metadata.set_string(repository::NAME, "repo").unwrap();
    metadata
        .set_context(repository::DEFAULT_BRANCH, Context::default())
        .unwrap();
    metadata
        .set_string(repository::DEFAULT_BRANCH_NAME, "main")
        .unwrap();
    metadata.set_string(repository::CREATOR, "alice").unwrap();
    metadata.set_u64(repository::CREATED, 100).unwrap();
    metadata
}

/// Asserts `proposed` over `current` is refused with `invalid_argument`.
fn assert_refused(current: &Metadata, proposed: &Metadata) {
    let err = validate_read_only_fields(current, proposed).expect_err("the write is refused");
    assert_eq!(err.code(), Code::InvalidArgument);
}

#[test]
fn accepts_unchanged_read_only_fields_with_writable_change() {
    let current = baseline();
    let mut proposed = baseline();
    proposed
        .set_string(repository::DESCRIPTION, "edited description")
        .unwrap();
    validate_read_only_fields(&current, &proposed)
        .expect("description is writable, all read-only fields unchanged");
}

#[test]
fn rejects_name_modification() {
    let current = baseline();
    let mut proposed = baseline();
    proposed.set_string(repository::NAME, "renamed").unwrap();
    assert_refused(&current, &proposed);
}

#[test]
fn rejects_creator_modification() {
    let current = baseline();
    let mut proposed = baseline();
    proposed.set_string(repository::CREATOR, "bob").unwrap();
    assert_refused(&current, &proposed);
}

#[test]
fn rejects_default_branch_modification() {
    let current = baseline();
    let mut proposed = baseline();
    proposed
        .set_context(repository::DEFAULT_BRANCH, Context::from([1u8; 16]))
        .unwrap();
    assert_refused(&current, &proposed);
}

#[test]
fn rejects_default_branch_name_modification() {
    let current = baseline();
    let mut proposed = baseline();
    proposed
        .set_string(repository::DEFAULT_BRANCH_NAME, "trunk")
        .unwrap();
    assert_refused(&current, &proposed);
}

#[test]
fn rejects_created_modification() {
    let current = baseline();
    let mut proposed = baseline();
    proposed.set_u64(repository::CREATED, 200).unwrap();
    assert_refused(&current, &proposed);
}

#[test]
fn rejects_read_only_key_removal() {
    let current = baseline();
    let mut proposed = baseline();
    assert!(proposed.remove_key(repository::CREATOR));
    assert_refused(&current, &proposed);
}

/// Each read-only key the current metadata lacks is refused where the proposed metadata adds it,
/// beside the other read-only keys unchanged.
#[test]
fn rejects_each_read_only_key_the_current_metadata_lacks() {
    for key in READ_ONLY_KEYS {
        let mut current = baseline();
        assert!(current.remove_key(key));
        assert_refused(&current, &baseline());
    }
}

/// A read-only key under a type tag that is no [`MetadataType`] is compared as stored, so it is
/// refused where it is added or removed, and taken where it is unchanged.
///
/// [`MetadataType`]: lore_revision::metadata::MetadataType
#[test]
fn compares_a_read_only_key_under_an_unknown_type_tag() {
    let mut untagged = Metadata::new();
    untagged
        .set_string(repository::DESCRIPTION, "a")
        .expect("the description sets");
    let mut tagged = untagged.clone();
    tagged.append_raw_entry(repository::NAME.as_bytes(), b"repo", 99);
    assert_refused(&untagged, &tagged);
    assert_refused(&tagged, &untagged);
    validate_read_only_fields(&tagged, &tagged).expect("an unchanged key is taken");
}

#[test]
fn ignores_read_only_keys_absent_from_both() {
    validate_read_only_fields(&Metadata::new(), &Metadata::new())
        .expect("absence on both sides is a no-op");
}

#[test]
fn type_mismatch_on_read_only_key_is_rejected() {
    // The same bytes under another type tag: only the tag tells the two apart.
    let mut current = Metadata::new();
    current.set_string(repository::NAME, "repo").unwrap();
    let mut proposed = Metadata::new();
    proposed.set_binary(repository::NAME, b"repo").unwrap();
    assert_refused(&current, &proposed);
}
