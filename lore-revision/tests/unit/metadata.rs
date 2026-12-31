// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
mod keys_tests;

use lore_base::error::is_damaged;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Fragment;
use lore_base::types::Hash;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::metadata::*;
use lore_revision::repository::RemoteState;
use lore_revision::test_util::context_with_state;
use lore_transport::Connection;
use lore_transport::test_util::MemoryPeer;

use crate::immutable::session_tests::under_globals;

/// A number that names no type is refused rather than defaulted: a buffer
/// carrying one was written by something that disagrees with this build
/// about what tags mean, and guessing would hand the caller a value of the
/// wrong type instead of saying the metadata is unreadable. That every tag
/// decodes to its own type needs no assertion — the decoder is written from
/// the same discriminants.
#[test]
fn a_tag_that_names_no_type_is_refused() {
    for unknown in [0u32, 7, 254, 256, u32::MAX] {
        assert!(
            MetadataType::try_from(unknown).is_err(),
            "{unknown} is not a type and must be refused, not defaulted"
        );
    }
}

/// `set_typed` is the only setter that carries the type tag separately from
/// the value, so the tag has to survive to the read rather than being
/// implied by a Rust type. Binary is the case the typed getters cannot
/// express, which is why it is the one that matters.
#[test]
fn set_typed_round_trips_every_type_tag() {
    let cases: [(&str, &[u8], MetadataType); 4] = [
        ("text", b"hello", MetadataType::String),
        ("count", &42u64.to_le_bytes(), MetadataType::Numeric),
        ("flag", &[1u8], MetadataType::Boolean),
        ("blob", &[0xde, 0xad, 0xbe, 0xef], MetadataType::Binary),
    ];

    let mut metadata = Metadata::new();
    for (key, value, value_type) in cases {
        metadata.set_typed(key, value, value_type).unwrap();
    }
    for (key, value, value_type) in cases {
        let (read_value, read_type) = metadata.get_typed(key).unwrap();
        assert_eq!(read_value, value, "value for {key}");
        assert_eq!(read_type, value_type, "type tag for {key}");
    }
}

/// Overwrite the stored kind of the entry at `entry_index` with a number no
/// build knows, standing in for metadata written by something newer. No
/// setter can express this: they all take a [`MetadataType`].
fn plant_unknown_tag(metadata: &mut Metadata, entries: &[(&str, &str)], entry_index: usize) {
    let header_size = std::mem::size_of::<u32>() * 2;
    let item_size = std::mem::size_of::<u32>() * 3;
    let item_start = entries[..entry_index]
        .iter()
        .fold(header_size, |offset, (key, value)| {
            offset + item_size + key.len() + value.len()
        });
    let tag = item_start + std::mem::size_of::<u32>() * 2;
    metadata.buffer[tag..tag + std::mem::size_of::<u32>()].copy_from_slice(&99u32.to_ne_bytes());
}

fn metadata_of(entries: &[(&str, &str)]) -> Metadata {
    let mut metadata = Metadata::new();
    for (key, value) in entries {
        metadata
            .set_typed(key, value.as_bytes(), MetadataType::String)
            .unwrap();
    }
    metadata
}

/// Every accessor trusts the stored lengths, so a blob arriving from the
/// store has to be shown to stay inside itself before one reads it. A
/// truncated blob and a forged length are the two ways it would not.
#[test]
fn a_buffer_whose_entries_leave_it_is_refused() {
    let entries = [("key", "value")];
    let sound = metadata_of(&entries);
    sound
        .check_buffer()
        .expect("a buffer written here must pass");

    for cut in 1..sound.buffer.len() - std::mem::size_of::<u32>() * 2 {
        let mut truncated = sound.clone();
        truncated.buffer.truncate(sound.buffer.len() - cut);
        assert!(
            truncated.check_buffer().is_err_and(|err| is_damaged(&err)),
            "a blob cut {cut} bytes short must be refused as damaged"
        );
    }

    let mut forged = sound.clone();
    let length = std::mem::size_of::<u32>() * 2 + std::mem::size_of::<u32>();
    forged.buffer[length..length + std::mem::size_of::<u32>()]
        .copy_from_slice(&u32::MAX.to_ne_bytes());
    assert!(
        forged.check_buffer().is_err_and(|err| is_damaged(&err)),
        "a value length reaching past the blob must be refused as damaged"
    );
}

/// A key held twice is refused as an invalid argument wherever its entries stand, whatever their
/// values and type tags, a tag no build knows included. Keys that differ only in length, or of
/// which one is empty, are distinct.
#[test]
fn a_key_held_twice_is_refused() {
    let entries = [("a", "1"), ("ab", "2"), ("", "3"), ("b", "4")];
    let sound = metadata_of(&entries);
    sound
        .check_unique_keys()
        .expect("distinct keys, empty and prefixed ones included, must pass");

    let string = MetadataType::String as u32;
    let binary = MetadataType::Binary as u32;
    for (key, _) in entries {
        for (value, tag) in [("1", string), ("other", binary), ("1", 99)] {
            let mut doubled = sound.clone();
            doubled.append_raw_entry(key.as_bytes(), value.as_bytes(), tag);
            let refused = doubled.check_unique_keys();
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|err| err.is_invalid_arguments()),
                "`{key}` held twice under tag {tag} must be refused, got {refused:?}"
            );
        }
    }

    let mut unknown = metadata_of(&entries);
    plant_unknown_tag(&mut unknown, &entries, 0);
    unknown
        .check_unique_keys()
        .expect("an entry under a tag no build knows is one key like any other");
    unknown.append_raw_entry(b"a", b"1", 99);
    assert!(
        unknown
            .check_unique_keys()
            .is_err_and(|err| err.is_invalid_arguments()),
        "a key held twice under a tag no build knows must be refused"
    );
}

/// The refusal of a key held twice names a bounded part of the key, so a key as large as the
/// metadata allows doesn't make a message as large.
#[test]
fn the_refusal_of_a_large_key_held_twice_stays_short() {
    let key = vec![b'k'; METADATA_MAX_SIZE / 4];
    let mut doubled = Metadata::new();
    doubled
        .set(&key, b"", MetadataType::String)
        .expect("sets the key");
    doubled.append_raw_entry(&key, b"", MetadataType::String as u32);
    let refused = doubled
        .check_unique_keys()
        .expect_err("a key held twice must be refused");
    assert!(refused.is_invalid_arguments(), "{refused:?}");
    assert!(
        refused.to_string().len() < 1024,
        "the refusal holds {} bytes",
        refused.to_string().len()
    );
}

/// The `index`-th key in order of length, then of bytes: the empty key, then every key of one
/// byte, then every key of two bytes, and so on.
fn short_key(mut index: usize) -> Vec<u8> {
    let mut length = 0;
    while index >= 1 << (8 * length) {
        index -= 1 << (8 * length);
        length += 1;
    }
    (0..length)
        .rev()
        .map(|byte| (index >> (8 * byte)) as u8)
        .collect()
}

/// Metadata of the first `count` keys of [`short_key`], each with an empty value.
fn metadata_of_short_keys(count: usize) -> Metadata {
    let mut metadata = Metadata::new();
    metadata
        .set_typed("", b"", MetadataType::String)
        .expect("sets the empty key");
    for index in 1..count {
        metadata.append_raw_entry(&short_key(index), b"", MetadataType::String as u32);
    }
    metadata
}

/// The most entries of distinct keys metadata holds, its shortest keys with empty values, pass,
/// and the same metadata with its last key replaced by its first is refused. Metadata over
/// [`METADATA_MAX_SIZE`] is refused as oversized.
#[test]
fn the_largest_metadata_is_checked_whole() {
    const MOST_DISTINCT: usize = 74_307;
    let largest = metadata_of_short_keys(MOST_DISTINCT);
    assert!(largest.buffer.len() <= METADATA_MAX_SIZE);
    assert!(
        largest.buffer.len() + Metadata::ITEM_SIZE + short_key(MOST_DISTINCT).len()
            > METADATA_MAX_SIZE,
        "no further entry of a distinct key fits"
    );
    largest
        .check_unique_keys()
        .expect("distinct keys up to the size limit must pass");

    let mut doubled = metadata_of_short_keys(MOST_DISTINCT - 1);
    doubled.append_raw_entry(b"", b"\0\0\0", MetadataType::String as u32);
    assert_eq!(doubled.buffer.len(), largest.buffer.len());
    assert!(
        doubled
            .check_unique_keys()
            .is_err_and(|err| err.is_invalid_arguments()),
        "the first key held again as the last must be refused"
    );

    let mut oversized = largest;
    oversized.append_raw_entry(&short_key(MOST_DISTINCT), b"", MetadataType::String as u32);
    assert!(
        oversized
            .check_unique_keys()
            .is_err_and(|err| err.is_oversized()),
        "metadata over the size limit must be refused"
    );
}

/// A stored blob that holds a key twice reads, and a lookup of the key takes its first entry.
#[tokio::test]
async fn a_stored_key_held_twice_reads_as_its_first_entry() {
    let (immutable, mutable, execution) = crate::helper::test_store_create()
        .await
        .expect("creating the stores");
    let repository = std::sync::Arc::new(
        lore_revision::repository::RepositoryContext::new_server_context(
            immutable,
            mutable,
            Context::from(uuid::Uuid::now_v7()).into(),
            lore_revision::state::no_link_traversal(),
        ),
    );
    Box::pin(
        lore_base::runtime::LORE_CONTEXT.scope(execution, async move {
            let mut doubled = metadata_of(&[("name", "first"), ("other", "value")]);
            doubled.append_raw_entry(b"name", b"second", MetadataType::String as u32);
            let hash = doubled
                .serialize(repository.clone())
                .await
                .expect("storing the metadata");
            let read = Metadata::deserialize(repository.clone(), hash)
                .await
                .expect("a key held twice reads");
            assert_eq!(read.buffer.as_ref(), doubled.buffer.as_ref());
            assert_eq!(read.get_string("name").expect("reads the key"), "first");
        }),
    )
    .await;
}

/// An entry bigger than the whole metadata buffer may hold can never be
/// committed, so it is refused where it is written rather than recorded and
/// failed later. It also cannot be stored honestly: the per-entry header
/// records lengths as `u32`, so an entry past that would read back short and
/// throw off every entry after it.
///
/// The bound is exact at the byte, because the band either side of it is
/// where a guard that forgot the buffer's own header would accept a pair no
/// revision could ever serialize.
#[test]
fn set_refuses_an_entry_larger_than_the_whole_cap() {
    let key = "blob";
    let framing = METADATA_MAX_SIZE - Metadata::stored_size(key.len(), 0);
    let largest = vec![0u8; framing];

    let mut metadata = Metadata::new();
    assert!(
        metadata.set_binary(key, &largest).is_ok(),
        "the largest pair that fits must be accepted"
    );

    let mut metadata = Metadata::new();
    assert!(
        metadata
            .set_binary(key, &[largest.as_slice(), &[0u8]].concat())
            .is_err(),
        "one byte more than fits must be refused"
    );
    assert!(
        metadata.is_empty(),
        "a refused entry must leave the buffer untouched"
    );
}

/// The limit is on the whole buffer, exact at the byte: metadata of exactly the limit passes, and
/// one entry more fails.
#[test]
fn check_size_refuses_metadata_over_one_mebibyte() {
    let key = "blob";
    let mut metadata = Metadata::new();
    metadata
        .set_binary(
            key,
            &vec![0u8; METADATA_MAX_SIZE - Metadata::stored_size(key.len(), 0)],
        )
        .expect("the largest pair that fits is accepted");
    assert_eq!(metadata.buffer.len(), METADATA_MAX_SIZE);
    metadata
        .check_size()
        .expect("metadata of exactly the limit passes");

    metadata.set_binary("more", &[]).expect("sets the entry");
    let checked = metadata.check_size();

    assert!(
        checked.as_ref().is_err_and(|err| err.is_oversized()),
        "got {checked:?}"
    );
}

/// An entry this build cannot type must not cost the caller the entries
/// around it: a walk that stopped there would hand back a prefix, and every
/// caller that ignores the outcome would read it as the whole buffer.
#[test]
fn walk_passes_over_an_entry_it_cannot_type() {
    let entries = [("first", "one"), ("second", "two"), ("third", "three")];
    let mut metadata = metadata_of(&entries);
    plant_unknown_tag(&mut metadata, &entries, 1);

    let mut keys: Vec<Vec<u8>> = Vec::new();
    metadata.walk(|key, _, _| keys.push(key.to_vec()));
    assert_eq!(
        keys,
        vec![b"first".to_vec(), b"third".to_vec()],
        "the entries either side of an unreadable one must still be visited"
    );
}

/// `entries` yields every entry with the tag it's stored under, so a caller
/// can count the entries `walk` passes over.
#[test]
fn entries_yield_unknown_tags_that_walk_passes_over() {
    let entries = [("first", "one"), ("second", "two"), ("third", "three")];
    let mut metadata = metadata_of(&entries);
    plant_unknown_tag(&mut metadata, &entries, 1);

    let walked: Vec<(Vec<u8>, Vec<u8>, u32)> = metadata
        .entries()
        .map(|(key, value, tag)| (key.to_vec(), value.to_vec(), tag))
        .collect();

    let string = MetadataType::String as u32;
    assert_eq!(
        walked,
        vec![
            (b"first".to_vec(), b"one".to_vec(), string),
            (b"second".to_vec(), b"two".to_vec(), 99),
            (b"third".to_vec(), b"three".to_vec(), string),
        ]
    );
}

/// A caller has to be able to tell a key that is not stored from a key stored
/// under a kind this build does not know: the first means the key is simply
/// not there, the second that the metadata was written by something this build
/// disagrees with. `get_typed` fails the first with `FileNotFound` and
/// `find_typed` answers `None`, and both fail the second otherwise.
#[test]
fn an_unknown_tag_fails_differently_from_a_missing_key() {
    let entries = [("key", "value")];
    let mut metadata = metadata_of(&entries);

    assert!(
        matches!(
            metadata.get_typed("absent"),
            Err(MetadataError::FileNotFound(_))
        ),
        "a key that was never stored is not found"
    );
    assert!(
        matches!(metadata.find_typed("absent"), Ok(None)),
        "a key that was never stored has no value"
    );
    assert!(
        matches!(Metadata::new().find_typed("absent"), Ok(None)),
        "empty metadata has no value"
    );

    plant_unknown_tag(&mut metadata, &entries, 0);

    let error = metadata
        .get_typed("key")
        .expect_err("a tag this build does not know must not decode");
    assert!(
        !matches!(error, MetadataError::FileNotFound(_)),
        "an unreadable kind must not be reported as a key that is not there"
    );
    assert!(
        metadata.find_typed("key").is_err(),
        "a tag this build does not know must not decode"
    );
}

/// A value the same length as the one it replaces is written in place
/// rather than erased and re-appended, and that path has to carry the tag
/// too — every type has a length it shares with a binary value of the same
/// size, so a tag left behind reads the new bytes as the old type.
#[test]
fn set_typed_retypes_a_key_whose_value_is_the_same_length() {
    let mut metadata = Metadata::new();
    metadata
        .set_typed("key", b"hello", MetadataType::String)
        .unwrap();
    metadata
        .set_typed("key", &[0xffu8; 5], MetadataType::Binary)
        .unwrap();

    let (value, value_type) = metadata.get_typed("key").unwrap();
    assert_eq!(value, &[0xffu8; 5]);
    assert_eq!(value_type, MetadataType::Binary);
}

/// Re-setting a key replaces the value and its tag, which is what makes a
/// batch of sets a compressed sequence rather than an error.
#[test]
fn set_typed_overwrites_a_key_and_its_type() {
    let mut metadata = Metadata::new();
    metadata
        .set_typed("key", b"first", MetadataType::String)
        .unwrap();
    metadata
        .set_typed("key", &7u64.to_le_bytes(), MetadataType::Numeric)
        .unwrap();

    let (value, value_type) = metadata.get_typed("key").unwrap();
    assert_eq!(Metadata::to_u64(value).unwrap(), 7);
    assert_eq!(value_type, MetadataType::Numeric);

    let mut keys = 0;
    metadata.walk(|_, _, _| keys += 1);
    assert_eq!(keys, 1, "an overwrite must not leave the old entry behind");
}

/// A set of the value and type a key holds answers false and leaves the buffer byte-identical; a
/// new value, a new type of the same length and a new key answer true.
#[test]
fn set_typed_answers_whether_it_changed_the_buffer() {
    let mut metadata = metadata_of(&[("key", "value"), ("other", "text")]);
    let before = metadata.buffer.clone();

    let held = metadata
        .set_typed("key", b"value", MetadataType::String)
        .expect("sets the value the key holds");
    assert!(!held, "the value and type the key holds change nothing");
    assert_eq!(metadata.buffer, before);

    for (key, value, value_type) in [
        ("key", &b"VALUE"[..], MetadataType::String),
        ("key", &b"VALUE"[..], MetadataType::Binary),
        ("new", &b"x"[..], MetadataType::String),
    ] {
        let changed = metadata
            .set_typed(key, value, value_type)
            .expect("sets the entry");
        assert!(
            changed,
            "{key} as {value:?} {value_type:?} changes the buffer"
        );
    }
}

#[test]
fn to_string_rejects_truncated_utf8() {
    // \xe4\xb8 is a truncated 3-byte UTF-8 sequence (missing final byte)
    let bad_utf8: &[u8] = b"hello \xe4\xb8";
    let result = Metadata::to_string(bad_utf8);
    assert!(result.is_err());
}

#[test]
fn walk_with_invalid_utf8_key() {
    let mut metadata = Metadata::new();
    // Store a value with an invalid UTF-8 key using the private `set` method
    metadata
        .set(b"\xe4\xb8", b"value", MetadataType::String)
        .unwrap();

    let mut entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    metadata.walk(|key, value, _value_type| {
        entries.push((key.to_vec(), value.to_vec()));
    });

    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, b"\xe4\xb8");
    assert_eq!(entries[0].1, b"value");
}

#[test]
fn get_with_invalid_utf8_key() {
    let mut metadata = Metadata::new();
    metadata
        .set(b"\xe4\xb8", b"value", MetadataType::String)
        .unwrap();

    // get() works on raw &[u8] keys, so it should find the value
    let result = metadata.get(b"\xe4\xb8").unwrap();
    assert_eq!(result, b"value");
}

/// Keys and values of differing lengths, empty ones included, so no two
/// entries shift by the same offset.
const COMPACTION_ENTRIES: [(&str, &[u8]); 5] = [
    ("first", b"1"),
    ("k", b""),
    ("third-key-longer", b"three three three"),
    ("", b"no-key"),
    ("fifth", &[0xff, 0x00, 0xfe]),
];

fn compaction_subject(entries: &[(&str, &[u8])]) -> Metadata {
    let mut metadata = Metadata::new();
    for (key, value) in entries {
        metadata.set_binary(key, value).unwrap();
    }
    metadata
}

/// Every subset, compared byte for byte against a buffer written with only
/// the retained entries.
#[test]
fn retain_entries_leaves_what_writing_the_retained_entries_would() {
    let count = COMPACTION_ENTRIES.len();
    for mask in 0..(1u32 << count) {
        let kept: Vec<(&str, &[u8])> = COMPACTION_ENTRIES
            .iter()
            .enumerate()
            .filter(|(index, _)| mask & (1 << index) != 0)
            .map(|(_, entry)| *entry)
            .collect();

        let mut subject = compaction_subject(&COMPACTION_ENTRIES);
        let dropped = subject
            .retain_entries(|key| kept.iter().any(|(kept_key, _)| kept_key.as_bytes() == key));

        assert_eq!(
            dropped,
            count - kept.len(),
            "mask {mask:#07b} must report every entry it dropped"
        );

        if kept.is_empty() {
            assert_eq!(
                subject.buffer.len(),
                Metadata::HEADER_SIZE,
                "mask {mask:#07b} must leave the header and nothing else"
            );
        } else {
            let expected = compaction_subject(&kept);
            assert_eq!(
                subject.buffer.as_ref(),
                expected.buffer.as_ref(),
                "mask {mask:#07b} must match a buffer written with only those entries"
            );
        }

        for (key, value) in &kept {
            assert_eq!(
                subject.get(key.as_bytes()).unwrap(),
                *value,
                "mask {mask:#07b} must preserve the value of {key}"
            );
        }
        let mut walked = 0;
        subject.walk(|_, _, _| walked += 1);
        assert_eq!(walked, kept.len(), "mask {mask:#07b} entry count");
    }
}

/// Nothing to walk, so nothing to drop and nothing to truncate.
#[test]
fn retain_entries_on_a_buffer_with_no_entries() {
    let mut empty = Metadata::new();
    assert_eq!(empty.retain_entries(|_| false), 0);
    assert!(empty.is_empty());

    let mut header_only = compaction_subject(&COMPACTION_ENTRIES[..1]);
    header_only.retain_entries(|_| false);
    assert_eq!(header_only.buffer.len(), Metadata::HEADER_SIZE);
    assert_eq!(header_only.retain_entries(|_| true), 0);
    assert_eq!(header_only.buffer.len(), Metadata::HEADER_SIZE);
}

/// The predicate sees raw key bytes, so a key that is not text is decided on
/// like any other rather than ending the walk.
#[test]
fn retain_entries_judges_a_key_that_is_not_text() {
    let mut metadata = Metadata::new();
    metadata
        .set(b"\xe4\xb8", b"binary key", MetadataType::String)
        .unwrap();
    metadata.set_string("text", "kept").unwrap();

    assert_eq!(metadata.retain_entries(|key| key != b"\xe4\xb8"), 1);
    assert_eq!(metadata.get_string("text").unwrap(), "kept");
    assert!(metadata.get(b"\xe4\xb8").is_err());
}

/// A length reaching past the buffer ends the walk and the unreadable tail
/// is discarded. Only a blob that failed [`Metadata::check_buffer`] gets here.
#[test]
fn retain_entries_stops_at_an_entry_that_leaves_the_buffer() {
    let mut metadata = compaction_subject(&COMPACTION_ENTRIES[..2]);
    let first_block = Metadata::ITEM_SIZE + "first".len() + 1;
    let forged = Metadata::HEADER_SIZE + first_block + std::mem::size_of::<u32>();
    metadata.buffer[forged..forged + std::mem::size_of::<u32>()]
        .copy_from_slice(&u32::MAX.to_ne_bytes());

    assert_eq!(metadata.retain_entries(|_| true), 0);
    assert_eq!(metadata.get_binary("first").unwrap(), b"1");
    assert!(metadata.get_binary("k").is_err());
}

/// A compacted buffer is still in the state [`Metadata::set`] appends against.
#[test]
fn retain_entries_leaves_the_buffer_appendable() {
    let mut metadata = compaction_subject(&COMPACTION_ENTRIES);
    metadata.retain_entries(|key| key == b"third-key-longer");
    metadata.set_string("added", "after").unwrap();

    metadata
        .check_buffer()
        .expect("a compacted buffer must still be well formed");
    assert_eq!(
        metadata.get_binary("third-key-longer").unwrap(),
        b"three three three"
    );
    assert_eq!(metadata.get_string("added").unwrap(), "after");

    let expected = {
        let mut expected = Metadata::new();
        expected
            .set_binary("third-key-longer", b"three three three")
            .unwrap();
        expected.set_string("added", "after").unwrap();
        expected
    };
    assert_eq!(metadata.buffer.as_ref(), expected.buffer.as_ref());
}

/// The reserved sets bound every list, including the sentinel.
#[test]
fn no_inherit_list_can_carry_a_reserved_key() {
    let reserved: Vec<&str> = RESERVED_STAMP
        .iter()
        .chain(RESERVED_ERASE.iter())
        .copied()
        .collect();

    for key in &reserved {
        for inherit in [
            MetadataInherit::All,
            MetadataInherit::from_keys([*key]),
            MetadataInherit::from_keys([MetadataInherit::ALL]),
        ] {
            assert!(
                !inherit.permits(key),
                "{key} is reserved and must not be inheritable via {inherit:?}"
            );
        }
    }
}

/// Naming a key is what carries it, so the default carries nothing.
#[test]
fn the_default_inherit_list_carries_nothing() {
    let inherit = MetadataInherit::default();
    assert!(inherit.is_empty());
    for key in [
        CHANGE_REQUEST,
        REVIEWED_BY,
        CREATED_BY,
        "crowd-status-checks",
    ] {
        assert!(!inherit.permits(key), "{key} must not survive by default");
    }
}

/// Keys lore does not know are governed by the same list as its own.
#[test]
fn only_the_named_keys_are_carried() {
    let inherit = MetadataInherit::from_keys([CHANGE_REQUEST, "crowd-status-checks"]);

    assert!(inherit.permits(CHANGE_REQUEST));
    assert!(inherit.permits("crowd-status-checks"));
    assert!(!inherit.permits(REVIEWED_BY));
    assert!(!inherit.permits(CREATED_BY));
    assert!(!inherit.permits("crowd-review-state"));
}

/// The sentinel selects everything wherever it appears in the list.
#[test]
fn the_sentinel_selects_all_wherever_it_appears() {
    for keys in [
        vec![MetadataInherit::ALL],
        vec![CHANGE_REQUEST, MetadataInherit::ALL],
        vec![MetadataInherit::ALL, CHANGE_REQUEST],
    ] {
        let inherit = MetadataInherit::from_keys(keys.clone());
        assert!(
            matches!(inherit, MetadataInherit::All),
            "{keys:?} must resolve to All"
        );
        assert!(inherit.permits("anything-at-all"));
        assert!(!inherit.permits(MERGED_BY), "All is still bounded");
    }
}

/// Only permitted keys survive; the values of those that do are unchanged.
#[test]
fn retain_inherited_drops_everything_not_named() {
    let mut metadata = Metadata::new();
    metadata.set_string(MESSAGE, "source message").unwrap();
    metadata.set_string(COMMITTED_BY, "source.user").unwrap();
    metadata.set_string(MERGED_BY, "source.merger").unwrap();
    metadata.set_string(CHANGE_REQUEST, "CR-1234").unwrap();
    metadata.set_string(REVIEWED_BY, "source.reviewer").unwrap();
    metadata.set_string("crowd-status-checks", "green").unwrap();
    metadata.set_u64(FAST_FORWARD_MERGE, 1).unwrap();

    metadata.retain_inherited(&MetadataInherit::from_keys([CHANGE_REQUEST]));

    assert_eq!(metadata.get_string(CHANGE_REQUEST).unwrap(), "CR-1234");
    for dropped in [
        MESSAGE,
        COMMITTED_BY,
        MERGED_BY,
        REVIEWED_BY,
        "crowd-status-checks",
        FAST_FORWARD_MERGE,
    ] {
        assert!(
            metadata.get_typed(dropped).is_err(),
            "{dropped} must not survive an inherit list that does not name it"
        );
    }
}

/// Carrying nothing empties the buffer, which is what serializes to the
/// zero hash a revision without metadata holds.
#[test]
fn retain_inherited_can_empty_the_buffer() {
    let mut metadata = Metadata::new();
    metadata.set_string(MESSAGE, "source message").unwrap();
    metadata.set_string(CHANGE_REQUEST, "CR-1234").unwrap();

    metadata.retain_inherited(&MetadataInherit::default());

    assert!(metadata.is_empty(), "carrying nothing must leave nothing");
}

/// A key that is not text cannot be named in an inherit list, so it is
/// never permitted, not even by the sentinel.
#[test]
fn a_key_that_is_not_text_is_never_inherited() {
    let mut metadata = Metadata::new();
    metadata
        .set(b"\xe4\xb8", b"value", MetadataType::String)
        .unwrap();
    metadata.set_string(CHANGE_REQUEST, "CR-1234").unwrap();

    metadata.retain_inherited(&MetadataInherit::All);

    assert_eq!(metadata.get_string(CHANGE_REQUEST).unwrap(), "CR-1234");
    assert!(
        metadata.get(b"\xe4\xb8").is_err(),
        "a key that cannot be named cannot be inherited"
    );
}

#[test]
fn decode_to_value_numeric() {
    let result = Metadata::decode_to_value("42", &MetadataType::Numeric).unwrap();
    assert_eq!(result, 42u64.to_le_bytes().to_vec());
}

#[test]
fn decode_to_value_numeric_zero() {
    let result = Metadata::decode_to_value("0", &MetadataType::Numeric).unwrap();
    assert_eq!(result, 0u64.to_le_bytes().to_vec());
}

#[test]
fn decode_to_value_numeric_max() {
    let max = u64::MAX.to_string();
    let result = Metadata::decode_to_value(&max, &MetadataType::Numeric).unwrap();
    assert_eq!(result, u64::MAX.to_le_bytes().to_vec());
}

#[test]
fn decode_to_value_numeric_invalid() {
    let result = Metadata::decode_to_value("not_a_number", &MetadataType::Numeric);
    assert!(result.is_err());
}

#[test]
fn decode_to_value_numeric_negative() {
    let result = Metadata::decode_to_value("-1", &MetadataType::Numeric);
    assert!(result.is_err());
}

#[test]
fn decode_to_value_numeric_overflow() {
    let overflow = format!("{}0", u64::MAX);
    let result = Metadata::decode_to_value(&overflow, &MetadataType::Numeric);
    assert!(result.is_err());
}

#[test]
fn decode_to_value_string() {
    let result = Metadata::decode_to_value("hello", &MetadataType::String).unwrap();
    assert_eq!(result, b"hello");
}

#[test]
fn decode_to_value_binary() {
    let result = Metadata::decode_to_value("raw data", &MetadataType::Binary).unwrap();
    assert_eq!(result, b"raw data");
}

fn address(byte: u8) -> Address {
    Address {
        hash: Hash::from([byte; 32]),
        context: Context::from([byte; 16]),
    }
}

fn globals() -> LoreGlobalArgs {
    LoreGlobalArgs {
        correlation_id: "branch-metadata-addresses".into(),
        ..LoreGlobalArgs::default()
    }
}

/// Only address values name blobs, and an address with a zero hash names empty content, which no
/// store holds a blob for.
#[test]
fn address_values_skip_zero_hashes() {
    let named = address(0x62);
    let mut metadata = Metadata::new();
    metadata
        .set_address("named", named)
        .expect("sets the entry");
    metadata
        .set_address(
            "empty",
            Address {
                hash: Hash::default(),
                context: Context::from([0x63; 16]),
            },
        )
        .expect("sets the entry");
    metadata
        .set_hash("hash", Hash::from([0x64; 32]))
        .expect("sets the entry");
    metadata
        .set_string("text", "no address")
        .expect("sets the entry");

    assert_eq!(metadata.address_values(), vec![named]);
}

/// No address needs no query, and the remote is asked about any number of addresses in one.
#[tokio::test]
async fn first_missing_remote_makes_no_query_for_no_addresses() {
    let peer = MemoryPeer::new();
    let repository = context_with_state(RemoteState::Connected(Connection::detached(vec![
        peer.clone(),
    ])))
    .await;
    let held = address(0x68);
    peer.session(repository.id)
        .put(held, Fragment::default(), None)
        .await
        .expect("the peer takes the put");
    let addresses = [held, address(0x69), address(0x6a)];

    let none = under_globals(globals(), || branch::first_missing_remote(&repository, &[]))
        .await
        .expect("no address needs no answer");
    assert_eq!(none, None);
    assert_eq!(peer.queries(), 0);

    let first = under_globals(globals(), || {
        branch::first_missing_remote(&repository, &addresses)
    })
    .await
    .expect("the peer answers the query");
    assert_eq!(first, Some(addresses[1]));
    assert_eq!(peer.queries(), 1);
}

#[tokio::test]
async fn first_missing_remote_without_a_remote_fails_no_remote() {
    let repository = context_with_state(RemoteState::Offline).await;
    let addresses = [address(0x6b)];

    let first = under_globals(globals(), || {
        branch::first_missing_remote(&repository, &addresses)
    })
    .await;

    assert!(
        first.as_ref().is_err_and(|err| err.is_no_remote()),
        "got {first:?}"
    );
}

/// Content of `size` bytes that the chunker splits into many fragments.
fn varied_content(size: u32) -> Vec<u8> {
    (0..size)
        .map(|index| (index.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect()
}

/// Uploads `metadata`, stored at `metadata_hash` in `repository`, to a remote, stores what the
/// remote received in a second store, and checks with `check_held` that it holds `content` whole.
async fn upload_and_check_held(
    repository: &std::sync::Arc<lore_revision::repository::RepositoryContext>,
    metadata: &Metadata,
    metadata_hash: Hash,
    content: Address,
) -> Result<(), lore_storage::StorageError> {
    let peer = MemoryPeer::new();
    let server = context_with_state(RemoteState::Offline).await;
    upload_metadata_fragments::<branch::BranchMetadataError>(
        repository,
        std::sync::Arc::new(peer.session(repository.id)),
        None,
        metadata,
        metadata_hash,
    )
    .await
    .expect("the metadata is uploaded");

    assert!(peer.addresses().len() > 2, "the content is a fragment list");
    for address in peer.addresses() {
        let (fragment, payload) = peer.held(&address).expect("the peer holds the fragment");
        server
            .immutable_store()
            .put(server.id, address, fragment, payload, false)
            .await
            .expect("the server store takes the fragment");
    }
    lore_storage::defragment::check_held(
        server.immutable_store_ref(),
        server.id,
        content,
        lore_revision::immutable::read_options_from_repository(&server),
        &mut lore_storage::defragment::HeldCheck::default(),
    )
    .await
}

/// Every fragment of a binary value larger than one fragment is uploaded with the metadata naming
/// it, so a store holding what the remote received holds the value whole, as the server checks it
/// before it takes the metadata.
#[tokio::test]
async fn a_binary_value_larger_than_a_fragment_is_uploaded_whole() {
    let repository = context_with_state(RemoteState::Offline).await;
    under_globals(globals(), || async {
        let value = lore_revision::immutable::write(
            repository.clone(),
            Context::default(),
            bytes::Bytes::from(varied_content(4 << 20)),
            lore_revision::immutable::write_options_from_repository(repository.clone()),
        )
        .await
        .expect("the value is stored");
        let mut metadata = Metadata::new();
        metadata
            .set_address("payload", value)
            .expect("sets the value");
        let metadata_hash = metadata
            .serialize(repository.clone())
            .await
            .expect("the metadata is stored");

        upload_and_check_held(&repository, &metadata, metadata_hash, value)
            .await
            .expect("the server holds the value whole");
    })
    .await;
}

/// Metadata serialized to more than one fragment is uploaded whole.
#[tokio::test]
async fn metadata_larger_than_a_fragment_is_uploaded_whole() {
    let repository = context_with_state(RemoteState::Offline).await;
    under_globals(globals(), || async {
        let text: String = varied_content(512 << 10)
            .into_iter()
            .map(|byte| char::from(b'a' + byte % 26))
            .collect();
        let mut metadata = Metadata::new();
        metadata.set_string("text", &text).expect("sets the value");
        let metadata_hash = metadata
            .serialize(repository.clone())
            .await
            .expect("the metadata is stored");

        upload_and_check_held(
            &repository,
            &metadata,
            metadata_hash,
            Address::zero_context_hash(metadata_hash),
        )
        .await
        .expect("the server holds the metadata whole");
    })
    .await;
}

/// Metadata entries of `keys` keys and `values` values, with `formats` as their formats.
fn entries_of(
    keys: usize,
    values: usize,
    formats: &[MetadataType],
) -> Result<MetadataEntries, lore_base::error::InvalidArguments> {
    let strings = |count| {
        lore_revision::interface::LoreArray::from_vec(
            (0..count)
                .map(|index: usize| lore_revision::interface::LoreString::from(index.to_string()))
                .collect(),
        )
    };
    MetadataEntries::new(
        strings(keys),
        strings(values),
        lore_revision::interface::LoreArray::from_vec(formats.to_vec()),
    )
}

/// Entries whose keys, values and formats differ in number are refused, whichever array is short.
#[test]
fn metadata_entries_of_different_lengths_are_refused() {
    let string = MetadataType::String;
    for (keys, values, formats) in [
        (2, 1, vec![string; 2]),
        (1, 2, vec![string; 2]),
        (2, 2, vec![string; 1]),
        (0, 1, vec![]),
    ] {
        assert!(
            entries_of(keys, values, &formats).is_err(),
            "{keys} keys, {values} values and {} formats",
            formats.len()
        );
    }
    assert!(entries_of(0, 0, &[]).is_ok_and(|entries| entries.is_empty()));
}

/// A binary entry is refused: no commit or merge reads the file it names.
#[test]
fn a_binary_metadata_entry_is_refused() {
    assert!(entries_of(2, 2, &[MetadataType::String, MetadataType::Binary]).is_err());
}

/// An entry for the key a revision records its branch under is refused as `InvalidArguments`, in
/// any format, and an entry for another key is not.
#[test]
fn a_branch_metadata_entry_is_refused() {
    let branch = Context::from([1; 16]).to_string();
    for (key, value, format, refused) in [
        (BRANCH, "main", MetadataType::String, true),
        (BRANCH, branch.as_str(), MetadataType::Context, true),
        ("change-request", "main", MetadataType::String, false),
    ] {
        assert_eq!(
            entry(key, value, format).is_err(),
            refused,
            "{key} as {format:?}"
        );
    }
}

/// One entry under `key`, holding `value` as `format`.
fn entry(
    key: &str,
    value: &str,
    format: MetadataType,
) -> Result<MetadataEntries, lore_base::error::InvalidArguments> {
    MetadataEntries::new(
        lore_revision::interface::LoreArray::from_vec(vec![key.into()]),
        lore_revision::interface::LoreArray::from_vec(vec![value.into()]),
        lore_revision::interface::LoreArray::from_vec(vec![format]),
    )
}

/// An entry whose value does not parse as its format is refused before anything is written, and
/// one that parses is written as its format.
#[test]
fn a_metadata_entry_that_does_not_parse_is_refused() {
    for format in [
        MetadataType::Numeric,
        MetadataType::Boolean,
        MetadataType::Address,
        MetadataType::Context,
        MetadataType::Hash,
    ] {
        let entries = entry("key", "not a value", format);
        assert!(entries.is_err(), "{format:?}: {entries:?}");
    }

    let mut metadata = Metadata::new();
    entry("key", "42", MetadataType::Numeric)
        .expect("a numeric value parses")
        .write(&mut metadata)
        .expect("the entry is written");
    assert_eq!(metadata.get_u64("key").ok(), Some(42));
}

/// A Boolean entry parses as `lore revision metadata set` parses it: it refuses what that refuses
/// and writes the value that writes.
#[test]
fn a_boolean_metadata_entry_parses_as_metadata_set_parses_it() {
    for (value, expected) in [
        ("true", Some(true)),
        ("1", Some(true)),
        ("Yes", Some(true)),
        ("ON", Some(true)),
        ("false", Some(false)),
        ("0", Some(false)),
        ("no", Some(false)),
        ("Off", Some(false)),
        ("maybe", None),
        ("2", None),
        ("", None),
    ] {
        let decoded = Metadata::decode_to_value(value, &MetadataType::Boolean)
            .ok()
            .map(|bytes| Metadata::to_bool(&bytes).expect("a Boolean value is one byte"));
        assert_eq!(decoded, expected, "decoding {value:?}");

        let mut metadata = Metadata::new();
        let written = entry("key", value, MetadataType::Boolean)
            .ok()
            .map(|entries| {
                entries.write(&mut metadata).expect("the entry is written");
                metadata.get_bool("key").expect("the entry holds a Boolean")
            });
        assert_eq!(written, expected, "writing {value:?}");
    }
}

/// A value of each type, with its key, as a metadata buffer stores it.
fn one_value_of_each_type() -> [(&'static str, Vec<u8>, MetadataType); 7] {
    let address = Address {
        hash: Hash::from([3; 32]),
        context: Context::from([4; 16]),
    };
    [
        (
            "address",
            zerocopy::IntoBytes::as_bytes(&address).to_vec(),
            MetadataType::Address,
        ),
        ("flag", vec![1], MetadataType::Boolean),
        ("context", vec![5; 16], MetadataType::Context),
        ("hash", vec![6; 32], MetadataType::Hash),
        ("count", 25u64.to_le_bytes().to_vec(), MetadataType::Numeric),
        ("text", b"25".to_vec(), MetadataType::String),
        ("blob", vec![0xde, 0xad], MetadataType::Binary),
    ]
}

/// Metadata holding each of `values`.
fn metadata_holding(values: &[(&str, Vec<u8>, MetadataType)]) -> Metadata {
    let mut metadata = Metadata::new();
    for (key, value, value_type) in values {
        metadata.set_typed(key, value, *value_type).unwrap();
    }
    metadata
}

/// Metadata holds a key whatever the type of its value, a type this build doesn't know included,
/// and no key it doesn't store.
#[test]
fn holds_key_answers_for_a_value_of_any_type() {
    let values = one_value_of_each_type();
    let metadata = metadata_holding(&values);

    for (key, _, value_type) in &values {
        assert!(
            metadata.holds_key(key),
            "{key} holds a {value_type:?} value"
        );
    }
    assert!(!metadata.holds_key("absent"));
    assert!(!Metadata::new().holds_key("text"));

    let entries = [("first", "a"), ("key", "value")];
    let mut unknown = metadata_of(&entries);
    plant_unknown_tag(&mut unknown, &entries, 1);
    assert!(unknown.holds_key("key"), "a type this build doesn't know");
    assert!(unknown.holds_key("first"));
    assert!(!unknown.holds_key("absent"));
}

/// Metadata holds a value where the stored type and bytes both equal the value's, for each type:
/// text `25` is not the number 25, a value of another type with the same bytes is not the value,
/// and neither is another value of the same type, or the value under another key.
#[test]
fn holds_value_matches_the_type_and_the_value() {
    let values = one_value_of_each_type();
    let metadata = metadata_holding(&values);

    for (key, value, value_type) in &values {
        assert!(
            metadata.holds_value(key, value, *value_type),
            "{key} holds its {value_type:?} value"
        );
        if *value_type != MetadataType::Boolean {
            let mut other = value.clone();
            other[0] ^= 0x80;
            assert!(
                !metadata.holds_value(key, &other, *value_type),
                "{key} holds another {value_type:?} value"
            );
        }
        if *value_type != MetadataType::Binary {
            assert!(
                !metadata.holds_value(key, value, MetadataType::Binary),
                "{key} holds its bytes as a binary value"
            );
        }
        assert!(!metadata.holds_value("absent", value, *value_type));
    }
    assert!(!metadata.holds_value("text", &25u64.to_le_bytes(), MetadataType::Numeric));
    assert!(!metadata.holds_value("count", b"25", MetadataType::String));
    assert!(!metadata.holds_value("count", &25u64.to_le_bytes(), MetadataType::Binary));
}

/// A Boolean value is true where its stored byte is not zero: any two true values are equal, and
/// a false value equals only a false one.
#[test]
fn holds_value_reads_any_non_zero_boolean_byte_as_true() {
    let metadata = metadata_holding(&[
        ("two", vec![2], MetadataType::Boolean),
        ("off", vec![0], MetadataType::Boolean),
    ]);

    for truth in [[1u8], [2], [0xff]] {
        assert!(
            metadata.holds_value("two", &truth, MetadataType::Boolean),
            "{truth:?}"
        );
        assert!(
            !metadata.holds_value("off", &truth, MetadataType::Boolean),
            "{truth:?}"
        );
    }
    assert!(metadata.holds_value("off", &[0], MetadataType::Boolean));
    assert!(!metadata.holds_value("two", &[0], MetadataType::Boolean));
    assert!(!metadata.holds_value("two", &[2], MetadataType::Numeric));
}

/// A key stored under a type this build doesn't know holds no value, whatever the value's bytes.
#[test]
fn holds_value_refuses_a_type_this_build_does_not_know() {
    let entries = [("key", "value")];
    let mut metadata = metadata_of(&entries);
    plant_unknown_tag(&mut metadata, &entries, 0);

    for value_type in [MetadataType::String, MetadataType::Binary] {
        assert!(
            !metadata.holds_value("key", b"value", value_type),
            "{value_type:?}"
        );
    }
}

/// A key asked for twice is found in each of its slots, from the one scan of the entries.
#[test]
fn a_key_asked_for_twice_is_found_in_both_slots() {
    let metadata = metadata_of(&[("a", "1"), ("b", "2")]);
    let [first, missing, second] = metadata.first_entries(&["b", "c", "b"]);
    assert_eq!(first.map(|(value, _)| value), Some(&b"2"[..]));
    assert_eq!(missing, None);
    assert_eq!(second.map(|(value, _)| value), Some(&b"2"[..]));
    let [first, second] = metadata.find_typed_each(&["a", "a"]);
    assert_eq!(
        first.expect("a known tag").map(|(value, _)| value),
        Some(&b"1"[..])
    );
    assert_eq!(
        second.expect("a known tag").map(|(value, _)| value),
        Some(&b"1"[..])
    );
}
