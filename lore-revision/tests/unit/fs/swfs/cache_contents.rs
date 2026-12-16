// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! How an SWFS operation makes the content of a file it writes local.
use std::collections::BTreeSet;
use std::sync::Arc;

use bytes::Bytes;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::FragmentFlags;
use lore_base::types::FragmentReference;
use lore_base::types::TypedBytes;
use lore_revision::fs::swfs::filesystem::cache_contents;
use lore_revision::immutable::is_stored_local;
use lore_revision::immutable::write;
use lore_revision::repository::RemoteState;
use lore_revision::repository::RepositoryContext;
use lore_revision::test_util::context_with_state;
use lore_storage::options::WriteOptions;

use crate::immutable::serving::Serving;
use crate::immutable::serving::ServingStorage;
use crate::immutable::serving::remote_copy;
use crate::immutable::serving::serving_remote;
use crate::immutable::session_tests::under_execution_context;

/// A repository connected to a remote serving what `source` stores, and that remote.
async fn connected_to(
    source: &Arc<RepositoryContext>,
) -> (Arc<RepositoryContext>, Arc<ServingStorage>) {
    let remote = serving_remote(source, Serving::default());
    let connection = lore_transport::Connection::detached(vec![remote.clone()]);
    let context = context_with_state(RemoteState::Connected(connection)).await;
    (context, remote)
}

/// Content the local store holds is looked up: its size is returned and the remote is asked for
/// nothing.
#[tokio::test]
async fn content_the_store_holds_is_not_fetched() {
    let content = b"content the local store holds already";
    let (source, address, fragment) = remote_copy(content, 0x71, 0).await;
    let (context, remote) = connected_to(&source).await;
    context
        .immutable_store()
        .put(
            context.id,
            address,
            fragment,
            Some(Bytes::from_static(content)),
            false,
        )
        .await
        .expect("storing the content locally");

    let size = under_execution_context(|| cache_contents(&context, address))
        .await
        .expect("the content is local");

    assert_eq!(size, content.len() as u64);
    assert!(
        remote.asked().is_empty(),
        "the remote was asked for {:?}",
        remote.asked()
    );
}

/// Content the local store lacks is fetched from the remote and stored.
#[tokio::test]
async fn content_the_store_lacks_is_fetched() {
    let content = b"content only the remote holds";
    let (source, address, _) = remote_copy(content, 0x72, 0).await;
    let (context, remote) = connected_to(&source).await;

    let size = under_execution_context(|| cache_contents(&context, address))
        .await
        .expect("the remote serves the content");

    assert_eq!(size, content.len() as u64);
    assert!(remote.asked().contains(&address), "the content was fetched");
    assert!(
        is_stored_local(context.clone(), address).await,
        "the content is stored"
    );
}

/// The size of fragmented content is the size of the content, not of the list naming its
/// fragments, each of which is fetched.
#[tokio::test]
async fn fragmented_content_is_fetched_whole_and_sized_as_its_content() {
    let source = context_with_state(RemoteState::Offline).await;
    let content: Vec<u8> = (0..1usize << 20)
        .map(|index| (index.wrapping_mul(2_654_435_761) >> 13) as u8 ^ 0x73)
        .collect();
    let length = content.len() as u64;
    // Boxed: the write pipeline's future sits at the crate's `future-size-threshold`.
    let root = under_execution_context(|| {
        Box::pin(write(
            source.clone(),
            Context::from([0x73u8; 16]),
            Bytes::from(content),
            WriteOptions::default(),
        ))
    })
    .await
    .expect("the content stores at the source");
    let list = source
        .immutable_store()
        .get(source.id, root)
        .await
        .expect("the list is stored");
    assert!(
        list.fragment.flags & FragmentFlags::PayloadFragmented != 0,
        "the content is fragmented"
    );
    let (context, remote) = connected_to(&source).await;

    let size = under_execution_context(|| cache_contents(&context, root))
        .await
        .expect("the remote serves the content");

    assert_eq!(size, length);
    assert!(
        remote.asked().len() > 1,
        "the fragments the list names were fetched"
    );
}

/// The zero address is empty content: nothing is asked of the store or the remote.
#[tokio::test]
async fn the_zero_address_is_empty_content() {
    let source = context_with_state(RemoteState::Offline).await;
    let (context, remote) = connected_to(&source).await;

    let size = under_execution_context(|| cache_contents(&context, Address::default()))
        .await
        .expect("empty content");

    assert_eq!(size, 0);
    assert!(remote.asked().is_empty());
}

/// Without a remote the content is read: one the store holds gives its size, and one it lacks
/// fails.
#[tokio::test]
async fn without_a_remote_the_content_is_read() {
    let content = b"content read where no remote is reachable";
    let (held, address, _) = remote_copy(content, 0x74, 0).await;
    let size = under_execution_context(|| cache_contents(&held, address))
        .await
        .expect("the store holds the content");
    assert_eq!(size, content.len() as u64);

    let lacking = context_with_state(RemoteState::Offline).await;
    let missing = under_execution_context(|| cache_contents(&lacking, address)).await;
    let missing = missing.expect_err("the store lacks the content");
    assert!(missing.is_address_not_found(), "got {missing:?}");
}

/// Of fragmented content the store holds part of, only the fragments it lacks are fetched.
#[tokio::test]
async fn only_the_fragments_the_store_lacks_are_fetched() {
    let source = context_with_state(RemoteState::Offline).await;
    let content: Vec<u8> = (0..1usize << 20)
        .map(|index| (index.wrapping_mul(2_654_435_761) >> 13) as u8 ^ 0x75)
        .collect();
    let length = content.len() as u64;
    // Boxed: the write pipeline's future sits at the crate's `future-size-threshold`.
    let root = under_execution_context(|| {
        Box::pin(write(
            source.clone(),
            Context::from([0x75u8; 16]),
            Bytes::from(content),
            WriteOptions::default(),
        ))
    })
    .await
    .expect("the content stores at the source");
    let list = source
        .immutable_store()
        .get(source.id, root)
        .await
        .expect("the list is stored");
    let (_, references) = lore_storage::expand_payload(
        list.fragment,
        list.payload.clone().expect("the list payload"),
    )
    .expect("the list expands");
    let fragments: Vec<Address> = references
        .to_aligned::<FragmentReference>()
        .as_type_slice::<FragmentReference>()
        .iter()
        .filter(|reference| !reference.is_hole())
        .map(|reference| Address {
            context: root.context,
            hash: reference.hash,
        })
        .collect();
    assert!(fragments.len() > 2, "the content has several fragments");
    let (context, remote) = connected_to(&source).await;
    // The list and every other fragment are local already.
    let mut local = vec![root];
    local.extend(fragments.iter().step_by(2).copied());
    for address in &local {
        let held = source
            .immutable_store()
            .get(source.id, *address)
            .await
            .expect("the source holds the fragment");
        context
            .immutable_store()
            .put(context.id, *address, held.fragment, held.payload, false)
            .await
            .expect("storing the fragment locally");
    }

    let size = under_execution_context(|| cache_contents(&context, root))
        .await
        .expect("the remote serves the rest");

    assert_eq!(size, length);
    let lacking: BTreeSet<Address> = fragments.iter().skip(1).step_by(2).copied().collect();
    assert_eq!(remote.asked(), lacking);
}
