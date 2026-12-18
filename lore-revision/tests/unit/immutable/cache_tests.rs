// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use lore_base::error::Disconnected;
use lore_base::error::NoRemote;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Fragment;
use lore_base::types::FragmentFlags;
use lore_base::types::FragmentReference;
use lore_base::types::Hash;
use lore_base::types::TypedBytes;
use lore_revision::immutable::*;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::repository::RemoteState;
use lore_revision::repository::RepositoryContext;
use lore_revision::test_util::context_built;
use lore_revision::test_util::context_with_state;
use lore_storage::options::ReadOptions;
use lore_storage::options::WriteOptions;
use lore_transport::Connection;
use lore_transport::ProtocolError;

use super::serving::Serving;
use super::serving::counted_connect;
use super::serving::remote_copy;
use super::serving::serving_remote;
use super::serving::serving_session;
use super::serving::until;
use super::session_tests::under_execution_context;
use super::session_tests::under_globals;
use crate::paged_remote::CountingStore;
use crate::paged_remote::Request;
use crate::paged_remote::Requests;

/// A repository holding 1 MiB of content, unique to `seed`, stored as a fragment list, and that
/// list's address. Read flights join on content across tests, so each test writes its own.
async fn written_list(seed: u8) -> (Arc<RepositoryContext>, Address) {
    let written = context_with_state(RemoteState::Offline).await;
    let content: Vec<u8> = (0..1usize << 20)
        .map(|index| (index.wrapping_mul(2_654_435_761) >> 13) as u8 ^ seed)
        .collect();
    // Boxed: the write pipeline's future sits at the crate's `future-size-threshold`.
    let root = under_execution_context(|| {
        Box::pin(write(
            written.clone(),
            Context::from([0x5au8; 16]),
            Bytes::from(content),
            WriteOptions::default(),
        ))
    })
    .await
    .expect("the content stores locally");
    (written, root)
}

/// The addresses of the fragments the list `written` holds at `root` references.
async fn subfragments(written: &Arc<RepositoryContext>, root: Address) -> BTreeSet<Address> {
    let list = written
        .immutable_store()
        .get(written.id, root)
        .await
        .expect("the list is stored");
    assert!(
        list.fragment.flags & FragmentFlags::PayloadFragmented != 0,
        "the content is fragmented"
    );
    let (_, references) =
        lore_storage::expand_payload(list.fragment, list.payload.expect("the list payload"))
            .expect("the list expands");
    references
        .to_aligned::<FragmentReference>()
        .as_type_slice::<FragmentReference>()
        .iter()
        .map(|reference| Address {
            context: root.context,
            hash: reference.hash,
        })
        .collect()
}

/// Whether `context`'s local store holds a payload for every one of `addresses`.
async fn held(context: &Arc<RepositoryContext>, addresses: &BTreeSet<Address>) -> bool {
    for address in addresses {
        if !is_stored_local(context.clone(), *address).await {
            return false;
        }
    }
    true
}

/// [`cache_through`] fetching through `session` with `permits`, which it never fails to take.
async fn cache_via(
    context: Arc<RepositoryContext>,
    session: Arc<lore_transport::StorageSession>,
    permits: Option<Arc<tokio::sync::Semaphore>>,
    addresses: Vec<Address>,
    cache_fragmented: bool,
) -> Cached {
    cache_through(
        context,
        Some((session, permits)),
        addresses,
        cache_fragmented,
    )
    .await
    .expect("a cache given its session takes none")
}

/// A cache of a fragment list the local store holds without its subfragments asks the remote
/// for exactly those, and stores them; without `cache_fragmented` it asks for nothing.
#[tokio::test]
async fn caching_a_local_list_asks_the_remote_for_its_missing_subfragments() {
    let (written, root) = written_list(0x51).await;
    let leaves = subfragments(&written, root).await;
    let list = written
        .immutable_store()
        .get(written.id, root)
        .await
        .expect("the list is stored");
    let cached = context_with_state(RemoteState::Offline).await;
    cached
        .immutable_store()
        .put(cached.id, root, list.fragment, list.payload, false)
        .await
        .expect("the list alone is stored");

    for cache_fragmented in [false, true] {
        let (session, remote) = serving_session(&written, Serving::default()).await;
        let fetched = under_execution_context(|| {
            cache_via(cached.clone(), session, None, vec![root], cache_fragmented)
        })
        .await
        .into_result()
        .expect("the cache fetches what it lacks");
        if cache_fragmented {
            assert_eq!(fetched, leaves.len());
            assert_eq!(
                remote.asked(),
                leaves,
                "the remote was asked for the subfragments"
            );
            assert!(held(&cached, &leaves).await, "the subfragments are stored");
        } else {
            assert_eq!(fetched, 0);
            assert!(
                remote.asked().is_empty(),
                "the remote was asked for nothing"
            );
        }
    }
}

/// A cache of a fragment list the local store lacks fetches it, then the subfragments the
/// fetched list references, and counts the payload bytes it fetched.
#[tokio::test]
async fn caching_a_remote_list_fetches_its_subfragments() {
    let (written, root) = written_list(0x52).await;
    let mut wanted = subfragments(&written, root).await;
    wanted.insert(root);
    let cached = context_with_state(RemoteState::Offline).await;
    let (session, remote) = serving_session(&written, Serving::default()).await;
    let before = lore_storage::remote_fetch_bytes();

    let fetched =
        under_execution_context(|| cache_via(cached.clone(), session, None, vec![root], true))
            .await
            .into_result()
            .expect("the cache fetches what it lacks");

    assert_eq!(fetched, wanted.len());
    assert_eq!(remote.asked(), wanted);
    assert!(
        held(&cached, &wanted).await,
        "the list and its subfragments are stored"
    );
    assert!(
        lore_storage::remote_fetch_bytes() > before,
        "the fetched bytes are counted"
    );
}

/// A cache whose command trusts the remote walks a fragment list it fetched and stores the
/// subfragments the list references, hashing none of them.
#[tokio::test]
async fn a_cache_trusting_the_remote_walks_a_fetched_list_unhashed() {
    let (written, root) = written_list(0x56).await;
    let mut wanted = subfragments(&written, root).await;
    wanted.insert(root);
    let cached = context_with_state(RemoteState::Offline).await;
    let (session, remote) = serving_session(&written, Serving::default()).await;
    lore_storage::test_util::reset_counts();

    let trusting = LoreGlobalArgs {
        trust_remote: 1,
        ..LoreGlobalArgs::default()
    };
    let fetched = under_globals(trusting, || {
        cache_via(cached.clone(), session, None, vec![root], true)
    })
    .await
    .into_result()
    .expect("the cache fetches what it lacks");

    assert_eq!(fetched, wanted.len());
    assert_eq!(remote.asked(), wanted);
    assert!(
        held(&cached, &wanted).await,
        "the list and its subfragments are stored"
    );
    let (_, decodes, hashes) = lore_storage::test_util::counts();
    assert_eq!((decodes, hashes), (0, 0), "nothing is decoded or hashed");
}

/// A repository holding a fragment list with a hole between two leaves unique to `seed`, the
/// list's address, and the addresses of its leaves. A hole names no fragment, so the repository
/// holds nothing for it.
async fn written_list_with_a_hole(
    seed: u8,
) -> (Arc<RepositoryContext>, Address, BTreeSet<Address>) {
    let written = context_with_state(RemoteState::Offline).await;
    let context = Context::from([0x5au8; 16]);
    let mut leaves = BTreeSet::new();
    let mut references = Vec::new();
    for (index, offset) in [0u64, 8192].into_iter().enumerate() {
        let payload: Bytes = (0..4096u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 11) as u8 ^ seed ^ (0x55 * index as u8))
            .collect();
        let address = Address {
            hash: lore_storage::hash::hash_slice(&payload),
            context,
        };
        let fragment = Fragment {
            flags: 0,
            size_payload: payload.len() as u32,
            size_content: payload.len() as u64,
        };
        written
            .immutable_store()
            .put(written.id, address, fragment, Some(payload), false)
            .await
            .expect("the leaf is stored");
        leaves.insert(address);
        references.push(FragmentReference {
            hash: address.hash,
            offset_content: offset,
        });
    }
    references.insert(
        1,
        FragmentReference {
            hash: Hash::default(),
            offset_content: 4096,
        },
    );
    let list = Bytes::copy_from_slice(zerocopy::IntoBytes::as_bytes(references.as_slice()));
    let root = Address {
        hash: lore_storage::hash::hash_slice(&list),
        context,
    };
    let fragment = Fragment {
        flags: FragmentFlags::PayloadFragmented.bits(),
        size_payload: list.len() as u32,
        size_content: 3 * 4096,
    };
    written
        .immutable_store()
        .put(written.id, root, fragment, Some(list), false)
        .await
        .expect("the list is stored");
    (written, root, leaves)
}

/// A cache walks past the hole of a fragment list, which names no fragment, whether it fetched
/// the list or holds it: the remote is asked for the list where it is lacking and for the leaves,
/// never for a hole.
#[tokio::test]
async fn caching_a_list_with_a_hole_asks_for_its_leaves_alone() {
    for list_held in [false, true] {
        let (written, root, leaves) = written_list_with_a_hole(0x7d + u8::from(list_held)).await;
        let cached = context_with_state(RemoteState::Offline).await;
        let mut wanted = leaves.clone();
        if list_held {
            let list = written
                .immutable_store()
                .get(written.id, root)
                .await
                .expect("the list is stored");
            cached
                .immutable_store()
                .put(cached.id, root, list.fragment, list.payload, false)
                .await
                .expect("the list alone is stored");
        } else {
            wanted.insert(root);
        }
        let (session, remote) = serving_session(&written, Serving::default()).await;

        let fetched =
            under_execution_context(|| cache_via(cached.clone(), session, None, vec![root], true))
                .await
                .into_result()
                .expect("the cache fetches what it lacks");

        assert_eq!(fetched, wanted.len(), "list held: {list_held}");
        assert_eq!(remote.asked(), wanted, "list held: {list_held}");
        assert!(held(&cached, &leaves).await, "the leaves are stored");
    }
}

/// `LORE_CACHE_GETS` takes a count; zero turns the cap off, and a value that is not a count
/// leaves the default.
#[test]
fn the_cache_get_cap_parses_and_defaults() {
    let cap = |value: &str| cache_gets_from(Some(value.to_string()));
    assert_eq!(cache_gets_from(None), 512, "the measured default");
    assert_eq!(cap(" 128 "), 128);
    assert_eq!(cap("0"), 0);
    assert_eq!(cap("lots"), CACHE_GETS);
    assert_eq!(cap(&usize::MAX.to_string()), usize::MAX);
}

/// A local list naming its own address is trusted as stored, and walked no deeper than any
/// fragment tree is: the cache ends without asking the remote for anything, and fails.
#[tokio::test]
async fn caching_a_local_list_naming_itself_ends() {
    let context = context_with_state(RemoteState::Offline).await;
    let root = Address {
        hash: Hash::from([0x3cu8; 32]),
        context: Context::from([0x5au8; 16]),
    };
    let reference = FragmentReference {
        hash: root.hash,
        offset_content: 0,
    };
    let list = Bytes::copy_from_slice(zerocopy::IntoBytes::as_bytes(&reference));
    let fragment = Fragment {
        flags: FragmentFlags::PayloadFragmented.bits(),
        size_payload: list.len() as u32,
        size_content: 2 * lore_base::types::FRAGMENT_SIZE_THRESHOLD as u64,
    };
    context
        .immutable_store()
        .put(context.id, root, fragment, Some(list), false)
        .await
        .expect("the corrupt list is stored");

    let empty = context_with_state(RemoteState::Offline).await;
    let (session, remote) = serving_session(&empty, Serving::default()).await;
    let cached = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        under_execution_context(|| cache_via(context.clone(), session, None, vec![root], true)),
    )
    .await
    .expect("the cache of a list naming itself ends");
    assert!(
        cached.into_result().is_err(),
        "a list naming itself fails the cache"
    );
    assert!(
        remote.asked().is_empty(),
        "the remote was asked for nothing"
    );
}

/// A local fragment list that does not expand is fetched again, as a read replaces a corrupt
/// fragment: the intact copy overwrites it, and the subfragments it references are fetched.
#[tokio::test]
async fn caching_a_local_list_that_does_not_expand_fetches_and_overwrites_it() {
    let (written, root) = written_list(0x53).await;
    let mut wanted = subfragments(&written, root).await;
    wanted.insert(root);
    let list = written
        .immutable_store()
        .get(written.id, root)
        .await
        .expect("the list is stored");
    let undecodable = Fragment {
        flags: list.fragment.flags | FragmentFlags::PayloadCompressedZstd.bits(),
        ..list.fragment
    };
    let cached = context_with_state(RemoteState::Offline).await;
    lore_storage::test_util::accepting_unvalidated_puts(cached.immutable_store().put(
        cached.id,
        root,
        undecodable,
        list.payload,
        false,
    ))
    .await
    .expect("the list is stored in a form that does not expand");
    let (session, remote) = serving_session(&written, Serving::default()).await;

    let fetched =
        under_execution_context(|| cache_via(cached.clone(), session, None, vec![root], true))
            .await
            .into_result()
            .expect("the cache fetches what it lacks");

    assert_eq!(fetched, wanted.len());
    assert_eq!(
        remote.asked(),
        wanted,
        "the remote was asked for the list and its subfragments"
    );
    let stored = cached
        .immutable_store()
        .get(cached.id, root)
        .await
        .expect("the list is stored");
    lore_storage::read::verify_receipt(
        stored.fragment,
        stored.payload.expect("the list payload"),
        root,
    )
    .expect("the intact list replaced the corrupt one");
    assert!(held(&cached, &wanted).await, "the subfragments are stored");
}

/// A fragment tree as deep as a read walks, a chain of lists [`MAX_FRAGMENT_TREE_DEPTH`] deep below
/// the root down to one leaf, is cached in full within the walk's bound on rounds.
///
/// [`MAX_FRAGMENT_TREE_DEPTH`]: lore_storage::defragment::MAX_FRAGMENT_TREE_DEPTH
#[tokio::test]
async fn caching_a_tree_as_deep_as_a_read_walks_caches_every_level() {
    let source = context_with_state(RemoteState::Offline).await;
    let context = Context::from([0x68; 16]);
    let leaf = b"the leaf at the bottom of the deepest tree a read walks";
    let mut address = Address {
        hash: lore_storage::hash::hash_slice(leaf),
        context,
    };
    let plain = Fragment {
        flags: 0,
        size_payload: leaf.len() as u32,
        size_content: leaf.len() as u64,
    };
    source
        .immutable_store()
        .put(
            source.id,
            address,
            plain,
            Some(Bytes::from_static(leaf)),
            false,
        )
        .await
        .expect("the leaf is stored");
    let mut wanted = BTreeSet::from([address]);
    for _ in 0..=lore_storage::defragment::MAX_FRAGMENT_TREE_DEPTH {
        let reference = FragmentReference {
            hash: address.hash,
            offset_content: 0,
        };
        let list = Bytes::copy_from_slice(zerocopy::IntoBytes::as_bytes(&reference));
        address = Address {
            hash: lore_storage::hash::hash_slice(&list),
            context,
        };
        let fragmented = Fragment {
            flags: FragmentFlags::PayloadFragmented.bits(),
            size_payload: list.len() as u32,
            size_content: leaf.len() as u64,
        };
        source
            .immutable_store()
            .put(source.id, address, fragmented, Some(list), false)
            .await
            .expect("the list is stored");
        wanted.insert(address);
    }
    let cached = context_with_state(RemoteState::Offline).await;
    let (session, _) = serving_session(&source, Serving::default()).await;

    let fetched =
        under_execution_context(|| cache_via(cached.clone(), session, None, vec![address], true))
            .await
            .into_result()
            .expect("the deepest tree a read walks is cached");

    assert_eq!(fetched, wanted.len());
    assert!(held(&cached, &wanted).await, "every level is stored");
}

/// An index entry without its payload, as eviction leaves one, holds nothing to serve, so the
/// cache fetches it as a miss and stores the payload.
#[tokio::test]
async fn caching_an_entry_without_its_payload_fetches_it() {
    let (source, address, fragment) =
        remote_copy(b"content whose payload the store does not hold", 0x5a, 0).await;
    let context = context_with_state(RemoteState::Offline).await;
    context
        .immutable_store()
        .put(context.id, address, fragment, None, false)
        .await
        .expect("the entry is stored without its payload");
    let (session, remote) = serving_session(&source, Serving::default()).await;

    let fetched =
        under_execution_context(|| cache_via(context.clone(), session, None, vec![address], false))
            .await
            .into_result()
            .expect("the cache fetches what it lacks");

    assert_eq!(fetched, 1);
    assert_eq!(remote.asked(), BTreeSet::from([address]));
    assert!(
        is_stored_local(context.clone(), address).await,
        "the payload is stored"
    );
}

/// A cache goes through the repository's lazy session, so a session the remote no longer knows is
/// started again once the fetch invalidates it, and the fetch succeeds.
#[tokio::test]
async fn a_cache_starts_again_a_session_the_remote_forgot() {
    let (source, address, _) =
        remote_copy(b"content a remote serves once it forgot a session", 0x5e, 0).await;
    let remote = serving_remote(
        &source,
        Serving {
            forgets_first_session: true,
            ..Serving::default()
        },
    );
    let connection = lore_transport::Connection::detached(vec![remote.clone()]);
    let context = context_with_state(RemoteState::Connected(connection)).await;

    let cached = under_execution_context(|| cache_counted(context.clone(), vec![address], false))
        .await
        .expect("the remote is connected");

    assert!(cached.failure.is_none(), "{:?}", cached.failure);
    assert_eq!((cached.fragments, remote.starts()), (1, 2));
    assert!(
        is_stored_local(context.clone(), address).await,
        "the payload is stored"
    );
}

/// A context reading from the remote alone stores nothing locally, so its cache fails
/// `NotSupported` before the remote is asked for anything, and leaves the fragment uncached.
#[tokio::test]
async fn a_cache_on_a_remote_only_context_is_refused() {
    let (source, address, _) =
        remote_copy(b"content a remote-only context never caches", 0x69, 0).await;
    let remote = serving_remote(&source, Serving::default());
    let connection = lore_transport::Connection::detached(vec![remote.clone()]);
    let context = context_built(
        RemoteState::Connected(connection),
        RepositoryContext::reading_remote_only,
    )
    .await;

    let cached = under_execution_context(|| cache(context.clone(), vec![address], false)).await;

    assert!(
        cached.as_ref().is_err_and(|err| err.is_not_supported()),
        "got {cached:?}"
    );
    assert_eq!(remote.starts(), 0, "a session was started on the remote");
    assert!(
        remote.asked().is_empty(),
        "the remote was asked for a fragment"
    );
    assert!(
        !is_stored_local(context.clone(), address).await,
        "the fragment is stored"
    );
}

/// A cache whose command trusts the remote stores what it fetches as fetched: nothing decodes or
/// hashes it, so even a payload altered on the way is stored.
#[tokio::test]
async fn a_cache_trusting_the_remote_stores_its_payload_unchecked() {
    let content = b"content the remote serves altered to a trusting cache";
    let (source, address, _) = remote_copy(content, 0x5c, 0).await;
    let cached = context_with_state(RemoteState::Offline).await;
    let (session, _) = serving_session(
        &source,
        Serving {
            tampered: Some(address),
            ..Serving::default()
        },
    )
    .await;
    lore_storage::test_util::reset_counts();

    let trusting = LoreGlobalArgs {
        trust_remote: 1,
        ..LoreGlobalArgs::default()
    };
    let fetched = under_globals(trusting, || {
        cache_via(cached.clone(), session, None, vec![address], false)
    })
    .await
    .into_result()
    .expect("the payload is cached");

    assert_eq!(fetched, 1);
    let (_, decodes, hashes) = lore_storage::test_util::counts();
    assert_eq!((decodes, hashes), (0, 0), "nothing is decoded or hashed");
    let mut altered = content.to_vec();
    altered[0] ^= 0xff;
    let stored = cached
        .immutable_store()
        .get(cached.id, address)
        .await
        .expect("the fragment is stored");
    assert_eq!(
        stored.payload.as_deref(),
        Some(&altered[..]),
        "the payload is stored as fetched"
    );
}

/// A cache trusting the remote still checks the sizes of what it fetches: a payload claiming more
/// content than it holds is neither counted as fetched bytes nor stored, and the cache answers the
/// failure.
#[tokio::test]
async fn a_cache_trusting_the_remote_stores_no_payload_whose_sizes_disagree() {
    let content = b"content the remote holds under sizes that disagree";
    let source = context_with_state(RemoteState::Offline).await;
    let address = Address {
        hash: lore_storage::hash::hash_slice(content),
        context: Context::from([0x67; 16]),
    };
    let claims_more = Fragment {
        flags: 0,
        size_payload: content.len() as u32,
        size_content: content.len() as u64 + 1,
    };
    lore_storage::test_util::accepting_unvalidated_puts(source.immutable_store().put(
        source.id,
        address,
        claims_more,
        Some(Bytes::from_static(content)),
        false,
    ))
    .await
    .expect("the remote's copy is stored");
    let cached = context_with_state(RemoteState::Offline).await;
    let (session, _) = serving_session(&source, Serving::default()).await;

    let trusting = LoreGlobalArgs {
        trust_remote: 1,
        ..LoreGlobalArgs::default()
    };
    let outcome = under_globals(trusting, || {
        cache_via(cached.clone(), session, None, vec![address], false)
    })
    .await;

    assert_eq!((outcome.fragments, outcome.bytes), (1, 0));
    assert!(
        outcome.failure.is_some(),
        "the cache answers the failed check"
    );
    assert!(
        !is_stored_local(cached.clone(), address).await,
        "the payload is not stored"
    );
}

/// A cache checks every payload on receipt: one the remote serves altered, and still serves altered
/// after the heal the check asks for, is gone to the remote for but neither counted as fetched
/// bytes nor stored, and the cache answers the failure.
#[tokio::test]
async fn a_cache_stores_no_payload_that_fails_its_check() {
    let content = b"content the remote serves altered to a cache";
    let (source, address, _) = remote_copy(content, 0x5e, 0).await;
    let cached = context_with_state(RemoteState::Offline).await;
    let (session, _) = serving_session(
        &source,
        Serving {
            tampered: Some(address),
            ..Serving::default()
        },
    )
    .await;

    let outcome =
        under_execution_context(|| cache_via(cached.clone(), session, None, vec![address], false))
            .await;

    assert_eq!((outcome.fragments, outcome.bytes), (1, 0));
    assert!(
        outcome.failure.is_some(),
        "the cache answers the failed check"
    );
    assert!(
        !is_stored_local(cached.clone(), address).await,
        "the altered payload is not stored"
    );
}

/// A cache answers what it came to, trusting the remote or not: the fragments it went to the
/// remote for, the payload bytes it fetched of those, and none found local while it waited. It
/// stores what it fetched.
#[tokio::test]
async fn a_cache_counts_the_fragments_and_payload_bytes_it_fetches() {
    for (content, seed, trust_remote) in [
        (
            &b"content whose payload bytes the cache counts"[..],
            0x5f,
            0,
        ),
        (
            &b"content whose payload bytes a trusting cache counts"[..],
            0x6a,
            1,
        ),
    ] {
        let (source, address, fragment) = remote_copy(content, seed, 0).await;
        let cached = context_with_state(RemoteState::Offline).await;
        let (session, _) = serving_session(&source, Serving::default()).await;
        let globals = LoreGlobalArgs {
            trust_remote,
            ..LoreGlobalArgs::default()
        };

        let outcome = under_globals(globals, || {
            cache_via(cached.clone(), session, None, vec![address], false)
        })
        .await;

        assert!(outcome.failure.is_none(), "{:?}", outcome.failure);
        assert_eq!(
            (outcome.fragments, outcome.bytes, outcome.already_local),
            (1, u64::from(fragment.size_payload), 0),
            "trust_remote {trust_remote}"
        );
        assert!(
            is_stored_local(cached.clone(), address).await,
            "trust_remote {trust_remote}"
        );
    }
}

/// Cache get permits bound the gets a cache holds at the remote at once: with two of them, and
/// each get held until a second one is in, the remote holds two at once and never more.
#[tokio::test]
async fn cache_get_permits_bound_the_gets_in_flight() {
    let source = context_with_state(RemoteState::Offline).await;
    let mut addresses = Vec::new();
    for seed in 0..8u8 {
        let content = Bytes::from(vec![seed; 64 + usize::from(seed)]);
        let address = Address {
            hash: lore_storage::hash::hash_slice(&content),
            context: Context::from([0x60u8; 16]),
        };
        let fragment = Fragment {
            flags: 0,
            size_payload: content.len() as u32,
            size_content: content.len() as u64,
        };
        source
            .immutable_store()
            .put(source.id, address, fragment, Some(content), false)
            .await
            .expect("the remote's copy is stored");
        addresses.push(address);
    }
    let cached = context_with_state(RemoteState::Offline).await;
    let gate = Arc::new(tokio::sync::Barrier::new(2));
    let (session, remote) = serving_session(
        &source,
        Serving {
            gate: Some(gate),
            ..Serving::default()
        },
    )
    .await;
    let permits = Some(Arc::new(tokio::sync::Semaphore::new(2)));

    let fetched = tokio::time::timeout(
        Duration::from_secs(10),
        under_execution_context(|| {
            cache_via(cached.clone(), session, permits, addresses.clone(), false)
        }),
    )
    .await
    .expect("the gets end in pairs")
    .into_result()
    .expect("the cache fetches what it lacks");

    assert_eq!(fetched, addresses.len());
    assert_eq!(remote.peak(), 2, "two gets at once, and never more");
}

/// A get that had to wait for its permit asks the local store first, and skips a fragment a demand
/// read stored meanwhile without asking the remote. One that is to replace a corrupt local copy,
/// which the store holds, asks the remote all the same.
#[tokio::test]
async fn a_get_that_waited_for_its_permit_skips_a_fragment_stored_meanwhile() {
    let (source, address, fragment) =
        remote_copy(b"content a demand read stores meanwhile", 0x5d, 0).await;
    let payload = source
        .immutable_store()
        .get(source.id, address)
        .await
        .expect("the remote's copy")
        .payload;
    for replace in [false, true] {
        let cached = context_with_state(RemoteState::Offline).await;
        let (session, remote) = serving_session(&source, Serving::default()).await;
        let permits = Arc::new(tokio::sync::Semaphore::new(0));
        let mut fetch = Box::pin(under_execution_context(|| {
            fetch_to_cache(
                cached.clone(),
                session,
                Some(permits.clone()),
                address,
                replace,
            )
        }));
        assert!(
            std::future::poll_fn(|cx| Poll::Ready(fetch.as_mut().poll(cx)))
                .await
                .is_pending(),
            "the get waits for a permit"
        );

        cached
            .immutable_store()
            .put(cached.id, address, fragment, payload.clone(), false)
            .await
            .expect("the demand read stores the fragment");
        permits.add_permits(1);

        let fetched = fetch.await;
        if replace {
            assert!(matches!(fetched, Fetch::Fetched { replace: true, .. }));
            assert_eq!(remote.asked(), BTreeSet::from([address]));
        } else {
            assert!(matches!(fetched, Fetch::Local(local) if local == address));
            assert!(
                remote.asked().is_empty(),
                "the remote was asked for nothing"
            );
        }
    }
}

/// A list root a demand read stores alone while the cache's get for it waits for its permit is
/// found local and walked in the next round: the cache fetches the root's subfragments, never the
/// root. The clock is paused, so the demand read's sleep ends only once every other task waits.
#[tokio::test(start_paused = true)]
async fn a_root_stored_while_its_get_waits_is_walked_in_the_next_round() {
    let (written, root) = written_list(0x55).await;
    let leaves = subfragments(&written, root).await;
    let list = written
        .immutable_store()
        .get(written.id, root)
        .await
        .expect("the list is stored");
    let cached = context_with_state(RemoteState::Offline).await;
    let (session, remote) = serving_session(&written, Serving::default()).await;
    let permits = Arc::new(tokio::sync::Semaphore::new(1));
    let taken = permits
        .clone()
        .try_acquire_owned()
        .expect("the test holds the only permit");

    let cache = under_execution_context(|| {
        cache_via(
            cached.clone(),
            session,
            Some(permits.clone()),
            vec![root],
            true,
        )
    });
    let demand_read = async {
        tokio::time::sleep(Duration::from_millis(1)).await;
        cached
            .immutable_store()
            .put(cached.id, root, list.fragment, list.payload.clone(), false)
            .await
            .expect("the demand read stores the root");
        drop(taken);
    };
    let (fetched, ()) = tokio::join!(cache, demand_read);

    assert_eq!(
        fetched
            .into_result()
            .expect("the cache fetches what it lacks"),
        leaves.len()
    );
    assert_eq!(remote.asked(), leaves, "the root is not asked for");
    assert!(held(&cached, &leaves).await, "the subfragments are stored");
}

/// A cached fragment is stored durable, as the remote holds it, whether or not the remote marks it
/// so, which leaves it for the client store to evict.
#[tokio::test]
async fn a_cached_fragment_is_stored_durable() {
    let (source, address, _) = remote_copy(b"content the remote serves unmarked", 0x5e, 0).await;
    let cached = context_with_state(RemoteState::Offline).await;
    let (session, _) = serving_session(&source, Serving::default()).await;

    under_execution_context(|| cache_via(cached.clone(), session, None, vec![address], false))
        .await
        .into_result()
        .expect("the cache fetches what it lacks");

    let stored = cached
        .immutable_store()
        .get_metadata(cached.id, address)
        .await
        .expect("the fragment is stored");
    assert_ne!(
        stored.fragment.flags & FragmentFlags::PayloadStoredDurable,
        0,
        "the cached fragment is durable"
    );
}

/// A fetched fragment list is checked on receipt, as walking it expands it: one that fails is
/// healed by the remote and fetched once more, as a read's fetch is, and the cache stores it intact
/// and walks it.
#[tokio::test]
async fn a_fetched_list_failing_its_check_is_healed_and_stored() {
    let (written, root) = written_list(0x54).await;
    let leaves = subfragments(&written, root).await;
    let cached = context_with_state(RemoteState::Offline).await;
    let (session, remote) = serving_session(
        &written,
        Serving {
            tampered: Some(root),
            heals: true,
            ..Serving::default()
        },
    )
    .await;

    let fetched =
        under_execution_context(|| cache_via(cached.clone(), session, None, vec![root], true))
            .await
            .into_result()
            .expect("the healed list is cached");

    assert_eq!(fetched, leaves.len() + 1);
    let stored = cached
        .immutable_store()
        .get(cached.id, root)
        .await
        .expect("the list is stored");
    lore_storage::read::verify_receipt(
        stored.fragment,
        stored.payload.expect("the list payload"),
        root,
    )
    .expect("the list is stored intact");
    assert!(held(&cached, &leaves).await, "its subfragments are stored");
    assert_eq!(
        remote.gets_of(root),
        2,
        "the list is fetched, healed and fetched once more"
    );
}

/// A cache get the remote answers `SlowDown` is retried, and the cache stores what the retry
/// fetches.
#[tokio::test]
async fn a_cache_get_answered_slow_down_is_retried() {
    let (source, address, _) = remote_copy(b"content the remote slows down once", 0x60, 0).await;
    let cached = context_with_state(RemoteState::Offline).await;
    let (session, remote) = serving_session(
        &source,
        Serving {
            slow_down: Some(address),
            ..Serving::default()
        },
    )
    .await;

    let fetched =
        under_execution_context(|| cache_via(cached.clone(), session, None, vec![address], false))
            .await
            .into_result()
            .expect("the retried get is cached");

    assert_eq!(fetched, 1);
    assert_eq!(remote.gets(), 2, "asked twice");
    assert!(
        is_stored_local(cached.clone(), address).await,
        "the fragment is stored"
    );
}

/// Identical content under two contexts, cached at once, takes one remote get: the second fetch
/// follows the first's read flight, keyed by the content hash, and both are stored.
#[tokio::test]
async fn identical_content_under_two_contexts_is_fetched_once() {
    let (source, address, fragment) = remote_copy(b"content two files hold alike", 0x61, 0).await;
    let twin = Address {
        hash: address.hash,
        context: Context::from([0x62u8; 16]),
    };
    let payload = source
        .immutable_store()
        .get(source.id, address)
        .await
        .expect("the remote's copy")
        .payload;
    source
        .immutable_store()
        .put(source.id, twin, fragment, payload, false)
        .await
        .expect("the remote's twin is stored");
    let cached = context_with_state(RemoteState::Offline).await;
    let gate = Arc::new(tokio::sync::Barrier::new(2));
    let (session, remote) = serving_session(
        &source,
        Serving {
            gate: Some(gate.clone()),
            ..Serving::default()
        },
    )
    .await;

    let followers = lore_storage::test_util::followers();

    let cache = under_execution_context(|| {
        cache_via(cached.clone(), session, None, vec![address, twin], false)
    });
    let release = async {
        until(|| lore_storage::test_util::followers() > followers).await;
        gate.wait().await;
    };
    let (fetched, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(cache, release)
    })
    .await
    .expect("the fetches share one get");

    assert_eq!(
        fetched
            .into_result()
            .expect("the cache fetches what it lacks"),
        2
    );
    assert_eq!(remote.gets(), 1, "one get serves both");
    assert!(
        held(&cached, &BTreeSet::from([address, twin])).await,
        "both are stored"
    );
}

/// A cache fetch and a demand read of the same content share one remote get, whichever starts it:
/// the other follows its read flight, and the cache stores the content either way.
#[tokio::test]
async fn a_cache_fetch_and_a_read_of_the_same_content_share_one_get() {
    for (content, seed, cache_leads) in [
        (&b"content a cache fetch leads"[..], 0x63, true),
        (&b"content a demand read leads"[..], 0x64, false),
    ] {
        let source = context_with_state(RemoteState::Offline).await;
        let address = Address {
            hash: lore_storage::hash::hash_slice(content),
            context: Context::from([seed; 16]),
        };
        let fragment = Fragment {
            flags: 0,
            size_payload: content.len() as u32,
            size_content: content.len() as u64,
        };
        source
            .immutable_store()
            .put(
                source.id,
                address,
                fragment,
                Some(Bytes::copy_from_slice(content)),
                false,
            )
            .await
            .expect("the remote's copy is stored");
        let cached = context_with_state(RemoteState::Offline).await;
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        let (session, remote) = serving_session(
            &source,
            Serving {
                gate: Some(gate.clone()),
                ..Serving::default()
            },
        )
        .await;
        let followers = lore_storage::test_util::followers();

        let cache = async {
            if !cache_leads {
                until(|| remote.gets() == 1).await;
            }
            under_execution_context(|| {
                cache_via(cached.clone(), session.clone(), None, vec![address], false)
            })
            .await
        };
        let read = async {
            if cache_leads {
                until(|| remote.gets() == 1).await;
            }
            under_execution_context(|| {
                lore_storage::read::load_fragment(
                    cached.immutable_store(),
                    cached.id,
                    address,
                    ReadOptions::default(),
                    Some(session.clone()),
                )
            })
            .await
        };
        let release = async {
            until(|| lore_storage::test_util::followers() > followers).await;
            gate.wait().await;
        };
        let (fetched, read, ()) = Box::pin(tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(cache, read, release)
        }))
        .await
        .expect("the cache fetch and the read share one get");

        assert_eq!(
            fetched
                .into_result()
                .expect("the cache fetches what it lacks"),
            1
        );
        assert_eq!(read.expect("the read is served").1.as_ref(), content);
        assert_eq!(remote.gets(), 1, "one get serves both");
        assert!(
            is_stored_local(cached.clone(), address).await,
            "the cache stores the content"
        );
    }
}

/// A cache fetch leading a flight that a caching demand read follows in the same store answers that
/// its flight stored the fragment, which leaves the cache no put of its own, unless the fetch is to
/// replace the local copy; with a demand read that does not cache, the flight stores nothing.
#[tokio::test]
async fn a_cache_fetch_a_caching_read_follows_answers_that_its_flight_stored_the_fragment() {
    for (content, seed, read_caches, replace, stored) in [
        (
            &b"content a caching read follows"[..],
            0x66,
            true,
            false,
            true,
        ),
        (
            &b"content a caching read follows to replace"[..],
            0x67,
            true,
            true,
            false,
        ),
        (
            &b"content a read that does not cache follows"[..],
            0x68,
            false,
            false,
            false,
        ),
    ] {
        let (source, address, _) = remote_copy(content, seed, 0).await;
        let cached = context_with_state(RemoteState::Offline).await;
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        let (session, remote) = serving_session(
            &source,
            Serving {
                gate: Some(gate.clone()),
                ..Serving::default()
            },
        )
        .await;
        let followers = lore_storage::test_util::followers();

        let cache = under_execution_context(|| {
            fetch_to_cache(cached.clone(), session.clone(), None, address, replace)
        });
        let read = async {
            until(|| remote.gets() == 1).await;
            under_execution_context(|| {
                lore_storage::read::load_fragment(
                    cached.immutable_store(),
                    cached.id,
                    address,
                    ReadOptions::default().optional_cache(read_caches),
                    Some(session.clone()),
                )
            })
            .await
        };
        let release = async {
            until(|| lore_storage::test_util::followers() > followers).await;
            gate.wait().await;
        };
        let (fetched, read, ()) = Box::pin(tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(cache, read, release)
        }))
        .await
        .expect("the read follows the cache fetch");

        assert_eq!(read.expect("the read is served").1.as_ref(), content);
        assert!(
            matches!(fetched, Fetch::Fetched { stored: answer, .. } if answer == stored),
            "seed {seed:#x}"
        );
    }
}

/// A cache of a fragment list whose fetch a caching demand read follows in the same store, so that
/// its flight stores the list, still caches the list's subfragments.
#[tokio::test]
async fn a_cached_list_its_flight_stored_has_its_subfragments_cached() {
    let (written, root) = written_list(0x69).await;
    let leaves = subfragments(&written, root).await;
    let cached = context_with_state(RemoteState::Offline).await;
    let released = Arc::new(tokio::sync::Notify::new());
    let (session, remote) = serving_session(
        &written,
        Serving {
            hold: Some((root.hash, released.clone())),
            ..Serving::default()
        },
    )
    .await;
    let followers = lore_storage::test_util::followers();

    let cache = under_execution_context(|| {
        cache_via(cached.clone(), session.clone(), None, vec![root], true)
    });
    let read = async {
        until(|| remote.asked().contains(&root)).await;
        under_execution_context(|| {
            lore_storage::read::load_fragment(
                cached.immutable_store(),
                cached.id,
                root,
                ReadOptions::default().with_cache().no_decompress(),
                Some(session.clone()),
            )
        })
        .await
    };
    let release = async {
        until(|| lore_storage::test_util::followers() > followers).await;
        released.notify_one();
    };
    let (cached_list, read, ()) = Box::pin(tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(cache, read, release)
    }))
    .await
    .expect("the read follows the cache of the list");

    read.expect("the read is served");
    cached_list.into_result().expect("the cache fetches");
    assert!(
        is_stored_local(cached.clone(), root).await,
        "the list is stored"
    );
    assert!(
        held(&cached, &leaves).await,
        "the list's subfragments are cached"
    );
}

/// A payload a cache fetch finds altered is healed before the read that joined the fetch is served:
/// the remote heals it, the cache stores the intact copy, and the read is served it.
#[tokio::test]
async fn a_payload_a_cache_fetch_finds_altered_is_healed_for_the_read_that_joined_it() {
    let content = b"content a joining read finds altered";
    let (source, address, _) = remote_copy(content, 0x65, 0).await;
    let cached = context_with_state(RemoteState::Offline).await;
    let hold = Arc::new(tokio::sync::Notify::new());
    let (session, remote) = serving_session(
        &source,
        Serving {
            tampered: Some(address),
            heals: true,
            hold: Some((address.hash, hold.clone())),
            ..Serving::default()
        },
    )
    .await;
    let followers = lore_storage::test_util::followers();

    let cache = under_execution_context(|| {
        cache_via(cached.clone(), session.clone(), None, vec![address], false)
    });
    let read = async {
        until(|| remote.gets() == 1).await;
        under_execution_context(|| {
            lore_storage::read::load_fragment(
                cached.immutable_store(),
                cached.id,
                address,
                ReadOptions::default(),
                Some(session.clone()),
            )
        })
        .await
    };
    let release = async {
        until(|| lore_storage::test_util::followers() > followers).await;
        hold.notify_one();
    };
    let (fetched, read, ()) = Box::pin(tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(cache, read, release)
    }))
    .await
    .expect("the cache and the read end");

    assert_eq!(
        fetched.into_result().expect("the healed payload is cached"),
        1
    );
    assert_eq!(remote.gets(), 2, "the read makes no get of its own");
    assert_eq!(read.expect("the read is served").1.as_ref(), content);
    let stored = cached
        .immutable_store()
        .get(cached.id, address)
        .await
        .expect("the fragment is stored");
    assert_eq!(
        stored.payload.as_deref(),
        Some(&content[..]),
        "the intact copy is stored"
    );
}

/// A cache fetch that joins another's flight gives its permit back, as it makes no get of its own:
/// with two permits, the leader's get held and a follower joined, a third fetch takes the
/// follower's permit and its get reaches the remote while the leader's is still held.
#[tokio::test]
async fn a_cache_fetch_joining_another_gives_its_permit_back() {
    let (source, address, fragment) =
        remote_copy(b"content two files share, fetched once", 0x66, 0).await;
    let twin = Address {
        hash: address.hash,
        context: Context::from([0x67u8; 16]),
    };
    let payload = source
        .immutable_store()
        .get(source.id, address)
        .await
        .expect("the remote's copy")
        .payload;
    source
        .immutable_store()
        .put(source.id, twin, fragment, payload, false)
        .await
        .expect("the remote's twin is stored");
    let (other, content) = (0u32..)
        .map(|index| {
            let content = format!("content fetched alongside, {index}").into_bytes();
            let other = Address {
                hash: lore_storage::hash::hash_slice(&content),
                context: Context::from([0x68u8; 16]),
            };
            (other, content)
        })
        .find(|(other, _)| *other > address.max(twin))
        .expect("content sorting after the shared content, so its fetch is spawned last");
    source
        .immutable_store()
        .put(
            source.id,
            other,
            Fragment {
                flags: 0,
                size_payload: content.len() as u32,
                size_content: content.len() as u64,
            },
            Some(Bytes::from(content)),
            false,
        )
        .await
        .expect("the other content is stored");
    let cached = context_with_state(RemoteState::Offline).await;
    let hold = Arc::new(tokio::sync::Notify::new());
    let (session, remote) = serving_session(
        &source,
        Serving {
            hold: Some((address.hash, hold.clone())),
            ..Serving::default()
        },
    )
    .await;
    let permits = Arc::new(tokio::sync::Semaphore::new(2));

    let cache = under_execution_context(|| {
        cache_via(
            cached.clone(),
            session,
            Some(permits),
            vec![address, twin, other],
            false,
        )
    });
    let release = async {
        until(|| remote.asked().contains(&other)).await;
        hold.notify_one();
    };
    let (fetched, ()) = Box::pin(tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(cache, release)
    }))
    .await
    .expect("the third fetch takes the follower's permit");

    assert_eq!(
        fetched
            .into_result()
            .expect("the cache fetches what it lacks"),
        3
    );
    assert_eq!(remote.gets(), 2, "the shared content is fetched once");
    assert!(
        held(&cached, &BTreeSet::from([address, twin, other])).await,
        "all three are stored"
    );
}

/// A context in `state` whose local store holds the list `written` holds at `root` and every
/// subfragment of it.
async fn holding_list(
    state: RemoteState,
    written: &Arc<RepositoryContext>,
    root: Address,
) -> Arc<RepositoryContext> {
    let context = context_with_state(state).await;
    for address in subfragments(written, root).await.into_iter().chain([root]) {
        let stored = written
            .immutable_store()
            .get(written.id, address)
            .await
            .expect("the fragment is stored");
        context
            .immutable_store()
            .put(context.id, address, stored.fragment, stored.payload, false)
            .await
            .expect("the fragment stores");
    }
    context
}

/// A cache of fragments all held locally, on a context whose remote cannot be connected to,
/// succeeds without trying to connect and fetches nothing. A cache of a fragment the local store
/// lacks then tries the connect once and fails with its error.
#[tokio::test]
async fn a_cache_of_held_fragments_succeeds_without_a_reachable_remote() {
    let (written, root) = written_list(0x71).await;
    let (_, lacking, _) = remote_copy(b"content an unreachable remote holds", 0x71, 0).await;
    for cache_fragmented in [false, true] {
        let connects = Arc::new(AtomicUsize::new(0));
        let unreachable = counted_connect(&connects, Err(ProtocolError::from(Disconnected)));
        let context = holding_list(RemoteState::Pending(unreachable), &written, root).await;

        let held =
            under_execution_context(|| cache(context.clone(), vec![root], cache_fragmented)).await;
        assert_eq!(held.ok(), Some(0));
        assert_eq!(
            connects.load(Ordering::SeqCst),
            0,
            "the remote was connected to"
        );

        let fetched = under_execution_context(|| {
            cache(context.clone(), vec![root, lacking], cache_fragmented)
        })
        .await;
        assert!(
            fetched.as_ref().is_err_and(|err| err.is_disconnected()),
            "got {fetched:?}"
        );
        assert_eq!(connects.load(Ordering::SeqCst), 1);
    }
}

/// A cache of fragments all held locally, on a context whose remote can be connected to, neither
/// connects nor makes a request. A cache of a fragment the local store lacks then connects once
/// and requests that fragment alone.
#[tokio::test]
async fn a_cache_of_held_fragments_neither_connects_nor_requests() {
    let (written, root) = written_list(0x72).await;
    let (source, lacking, _) = remote_copy(b"content a reachable remote holds", 0x72, 0).await;
    for cache_fragmented in [false, true] {
        let requests = Arc::new(Requests::default());
        let remote = serving_remote(&source, Serving::recording(requests.clone()));
        let connects = Arc::new(AtomicUsize::new(0));
        let reachable = counted_connect(&connects, Ok(Connection::detached(vec![remote.clone()])));
        let context = holding_list(RemoteState::Pending(reachable), &written, root).await;

        let held =
            under_execution_context(|| cache(context.clone(), vec![root], cache_fragmented)).await;
        assert_eq!(held.ok(), Some(0));
        assert_eq!(
            (
                connects.load(Ordering::SeqCst),
                requests.recorded().len(),
                remote.starts()
            ),
            (0, 0, 0)
        );

        let fetched = under_execution_context(|| {
            cache(context.clone(), vec![root, lacking], cache_fragmented)
        })
        .await;
        assert_eq!(fetched.ok(), Some(1));
        assert_eq!(connects.load(Ordering::SeqCst), 1);
        assert_eq!(requests.recorded(), vec![(Request::Get(lacking), 1)]);
    }
}

/// A cache of a fragment list the local store holds without its subfragments connects once it
/// finds them lacking, a round below the list, and fetches them all over that one connect.
#[tokio::test]
async fn a_cache_connects_once_for_subfragments_found_lacking() {
    let (written, root) = written_list(0x73).await;
    let leaves = subfragments(&written, root).await;
    let list = written
        .immutable_store()
        .get(written.id, root)
        .await
        .expect("the list is stored");
    let remote = serving_remote(&written, Serving::default());
    let connects = Arc::new(AtomicUsize::new(0));
    let reachable = counted_connect(&connects, Ok(Connection::detached(vec![remote.clone()])));
    let context = context_with_state(RemoteState::Pending(reachable)).await;
    context
        .immutable_store()
        .put(context.id, root, list.fragment, list.payload, false)
        .await
        .expect("the list alone is stored");

    let fetched = under_execution_context(|| cache(context.clone(), vec![root], true)).await;

    assert_eq!(fetched.ok(), Some(leaves.len()));
    assert_eq!(connects.load(Ordering::SeqCst), 1);
    assert_eq!(remote.asked(), leaves);
}

/// A context over in-memory stores counting the reads reaching them, with `remote` as its remote,
/// and the counting store.
async fn counted_context(remote: RemoteState) -> (Arc<RepositoryContext>, Arc<CountingStore>) {
    let (stores, counting) = crate::paged_remote::counted_client_stores().await;
    let context = RepositoryContext::new_with_state(
        None,
        stores.immutable.clone(),
        stores.mutable.clone(),
        stores.writer.id,
        lore_revision::instance::InstanceId::default(),
        remote,
        Arc::default(),
        None,
    );
    (Arc::new(context), counting)
}

/// A cache whose lookup of a fragment in the local store fails fetches that fragment from the
/// remote, stores it and succeeds. A lookup by query fails for its whole batch, so the fragment
/// held beside it is fetched too; a lookup by metadata read, as a cache of fragment lists makes,
/// fails for its address alone.
#[tokio::test]
async fn a_cache_fetches_a_fragment_whose_local_lookup_fails() {
    let (source, address, _) = remote_copy(b"content whose local lookup fails", 0x74, 0).await;
    let (copied, held, _) = remote_copy(b"content held beside it", 0x74, 0).await;
    let stored = copied
        .immutable_store()
        .get(copied.id, held)
        .await
        .expect("the held fragment is stored");
    source
        .immutable_store()
        .put(
            source.id,
            held,
            stored.fragment,
            stored.payload.clone(),
            false,
        )
        .await
        .expect("the remote holds the held fragment");
    for (cache_fragmented, asked) in [
        (false, BTreeSet::from([address, held])),
        (true, BTreeSet::from([address])),
    ] {
        let remote = serving_remote(&source, Serving::default());
        let connection = Connection::detached(vec![remote.clone()]);
        let (context, counting) = counted_context(RemoteState::Connected(connection)).await;
        context
            .immutable_store()
            .put(
                context.id,
                held,
                stored.fragment,
                stored.payload.clone(),
                false,
            )
            .await
            .expect("the held fragment stores");
        if cache_fragmented {
            counting.fail_metadata_read_of(address);
        } else {
            counting.fail_query_of(address, Box::pin(std::future::ready(())));
        }

        let fetched = under_execution_context(|| {
            cache(context.clone(), vec![address, held], cache_fragmented)
        })
        .await;

        assert_eq!(fetched.ok(), Some(asked.len()));
        assert_eq!(remote.asked(), asked);
        assert!(
            is_stored_local(context.clone(), address).await,
            "the fragment is stored"
        );
    }
}

/// A cache whose lookup of a fragment in the local store fails, on a context whose remote cannot
/// be connected to, fails with the connect's error.
#[tokio::test]
async fn a_cache_whose_local_lookup_fails_answers_the_connect_error() {
    let (_, address, _) = remote_copy(b"content an unconnected remote holds", 0x75, 0).await;
    for cache_fragmented in [false, true] {
        let connects = Arc::new(AtomicUsize::new(0));
        let unconnected = counted_connect(&connects, Err(ProtocolError::from(NoRemote)));
        let (context, counting) = counted_context(RemoteState::Pending(unconnected)).await;
        if cache_fragmented {
            counting.fail_metadata_read_of(address);
        } else {
            counting.fail_query_of(address, Box::pin(std::future::ready(())));
        }

        let fetched =
            under_execution_context(|| cache(context.clone(), vec![address], cache_fragmented))
                .await;

        assert!(
            fetched.as_ref().is_err_and(|err| err.is_no_remote()),
            "got {fetched:?}"
        );
        assert_eq!(connects.load(Ordering::SeqCst), 1);
    }
}
