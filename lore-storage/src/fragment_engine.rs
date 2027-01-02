// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::cmp::min;
use std::future::Future;
use std::sync::Arc;

use bytes::Bytes;
use bytes::BytesMut;
use lore_base::cancellation::CancellationCheck;
use lore_transport::StorageSession;
use tokio::sync::Semaphore;
use tokio::task::JoinError;
use tokio::task::JoinSet;

use crate::chunker::Chunk;
use crate::chunker::FileChunker;
use crate::compress::FRAGMENT_SIZE_THRESHOLD;
use crate::concurrency::FRAGMENT_SIZE_EXPECTED;
use crate::concurrency::FRAGMENT_SIZE_MINIMUM;
use crate::error::StorageError;
use crate::fragment_flags::FragmentFlags;
use crate::hash;
use crate::immutable_store::ImmutableStore;
use crate::options::WriteOptions;
use crate::typed_bytes::TypedBytes;
use crate::typed_bytes::TypedBytesMut;
use crate::types::Address;
use crate::types::Context;
use crate::types::Fragment;
use crate::types::FragmentReference;
use crate::types::Partition;
use crate::write::FragmentOptions;
use crate::write::FusedPublish;
use crate::write::Payload;
use crate::write::StoreResult;
use crate::write::WriteDestination;
use crate::write::store_fragment_publishing;
use crate::write_tracker::WriteContext;

/// Figure out where to cut `buffer` into chunks, all in one go.
///
/// `cut_size` comes from [`WriteOptions::cut_size`], which is where the bound on a fixed chunk
/// size is applied; this cuts at whatever it is given.
#[lore_macro::test_pub]
fn chunk_boundaries(
    buffer: Bytes,
    cut_size: Option<usize>,
) -> Result<Vec<(usize, usize)>, StorageError> {
    let size = buffer.len();
    if let Some(step) = cut_size {
        Ok((0..size)
            .step_by(step)
            .map(|offset| (offset, (offset + step).min(size)))
            .collect())
    } else {
        let chunker = fastcdc::v2020::FastCDC::with_level(
            buffer.as_ref(),
            FRAGMENT_SIZE_MINIMUM as u32,
            FRAGMENT_SIZE_EXPECTED as u32,
            FRAGMENT_SIZE_THRESHOLD as u32,
            fastcdc::v2020::Normalization::Level1,
        );
        Ok(chunker.map(|c| (c.offset, c.offset + c.length)).collect())
    }
}

/// Cuts `buffer` into chunks and stores each one as [`crate::write::store_fragment`] does, asking
/// the remote first where `flags` sets [`WriteOptions::remote_query`].
///
/// Uses `FastCDC` (content-defined chunking) when `flags.fixed_size_chunk` is 0,
/// or fixed-size chunking when it is >0. Each chunk is hashed, stored as a
/// content-addressed fragment in the immutable `store`, and assembled into a
/// fragment list. Returns the root address.
///
/// When the entire buffer fits in a single chunk, the single-fragment fast path
/// is used and no fragment list is created. Under [`WriteOptions::hash_only`], fragments are
/// not actually stored — only their hashes are computed.
///
/// `publish` asks for a `KeyType::Resolve` mapping to ride along with the upload of the tree's
/// top-level fragment, saving the round trip a separate mapping write would cost. See
/// [`FusedPublish`] for how the request travels and when a level withdraws it.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::too_many_arguments, clippy::manual_async_fn)]
pub fn write_fragmented(
    store: Arc<dyn ImmutableStore>,
    partition: Partition,
    context: Context,
    buffer: Bytes,
    flags: WriteOptions,
    remote_session: Option<Arc<StorageSession>>,
    writes: WriteContext,
    mut permit: Option<tokio::sync::OwnedSemaphorePermit>,
    publish: Option<Arc<FusedPublish>>,
) -> impl Future<Output = Result<(Address, bool, bool), StorageError>> {
    let destination = WriteDestination {
        store,
        partition,
        session: remote_session,
        writes,
    };
    async move {
        bodies::write_fragmented(
            &destination,
            &context,
            &buffer,
            &flags,
            &mut permit,
            publish.as_deref(),
        )
        .await
    }
}

/// The body of [`write_fragmented`], compiled only in this crate where debug assertions are on.
pub(crate) mod bodies {
    use super::*;

    /// The body of [`write_fragmented`](super::write_fragmented). `permit` covers `buffer`: each
    /// chunk takes its share of it, and what is left is released once every chunk has its own.
    #[cfg_attr(debug_assertions, inline(never))]
    pub async fn write_fragmented(
        destination: &WriteDestination,
        context: &Context,
        buffer: &Bytes,
        flags: &WriteOptions,
        permit: &mut Option<tokio::sync::OwnedSemaphorePermit>,
        publish: Option<&FusedPublish>,
    ) -> Result<(Address, bool, bool), StorageError> {
        let size = buffer.len();
        let mut tasks = JoinSet::<Result<StoredChunk, StorageError>>::new();

        lore_base::lore_trace!(
            "Write and fragment buffer to immutable store: {size} bytes representing {size} bytes (flags {flags:?})",
        );
        let chunk_boundaries = chunk_boundaries(buffer.clone(), flags.cut_size())?;

        for (chunk_index, (chunk_offset, chunk_end)) in chunk_boundaries.into_iter().enumerate() {
            let chunk_size = chunk_end - chunk_offset;
            let mut chunk_buffer = Payload::Shared(buffer.slice(chunk_offset..chunk_end));

            let fragment = Fragment {
                flags: (*flags).into(),
                size_payload: chunk_size as u32,
                size_content: chunk_size as u64,
            };

            let mut chunk_permit = if flags.hash_only {
                None
            } else {
                let needed = crate::concurrency::fragment_permit_count(chunk_size) as usize;
                match permit.as_mut().and_then(|permit| permit.split(needed)) {
                    Some(permit) => Some(permit),
                    None => crate::concurrency::acquire_fragment_memory_permit(chunk_size).await,
                }
            };

            if chunk_offset == 0 && chunk_size == size {
                let hash = hash::hash_slice(chunk_buffer.as_slice());
                let address = Address {
                    context: *context,
                    hash,
                };
                if flags.hash_only {
                    return Ok((address, false, false));
                }

                let result = store_fragment_publishing(
                    destination,
                    &address,
                    &fragment,
                    &mut chunk_buffer,
                    FragmentOptions::of(*flags),
                    &mut chunk_permit,
                    publish.map(FusedPublish::key),
                )
                .await?;
                record_published(publish, &result);
                return Ok((result.address, result.stored_local, result.stored_durable));
            }

            let destination = destination.clone();
            let (context, flags) = (*context, *flags);
            lore_base::lore_spawn!(tasks, async move {
                let hash = hash::hash_slice(chunk_buffer.as_slice());
                let (chunk_address, chunk_local, chunk_remote) = if flags.hash_only {
                    (Address { context, hash }, false, false)
                } else {
                    let result = store_fragment_publishing(
                        &destination,
                        &Address { context, hash },
                        &fragment,
                        &mut chunk_buffer,
                        FragmentOptions::of(flags),
                        &mut chunk_permit,
                        None,
                    )
                    .await?;
                    (result.address, result.stored_local, result.stored_durable)
                };
                Ok(StoredChunk {
                    index: chunk_index,
                    content_offset: chunk_offset,
                    address: chunk_address,
                    local: chunk_local,
                    remote: chunk_remote,
                })
            });
        }

        drop(permit.take());

        let chunk_count = tasks.len();
        write_chunk_list(
            &mut tasks,
            &mut ChunkResults::default(),
            chunk_count,
            destination,
            context,
            size,
            flags,
            publish,
        )
        .await
    }
}

/// Cuts a file into chunks with [`FileChunker`] and stores each one as
/// [`write_fragmented`] does, without ever holding the file whole. Boundaries are identical
/// to fragmenting the same bytes in memory; see [`crate::chunker`].
///
/// Each chunk's memory permit is taken before its task is spawned, so the chunker
/// stops reading ahead once the fragment limiter saturates: peak residency is bounded
/// by the limiter rather than by the file size.
///
/// A chunk that cannot get a permit uses the one chunk [`FileChunker`] reserved, held as a
/// single-permit slot. Either way the budget travels into the write with the buffer it
/// covers and is released where that buffer is dropped — which is not where this loop
/// dispatched it: a tracker hands the write to a detached leader task, so a budget kept
/// behind here would stop accounting for bytes still resident and, being free again at
/// once, would let this loop stream the whole file into detached writes uncharged.
///
/// Only when the slot is occupied too does the loop wait, for whichever of a permit or the
/// slot comes back first — the chunk holding the slot needs no budget to finish, so the
/// wait always resolves and the window is never held waiting on budget only this file
/// could release.
///
/// This is only reached for files larger than one fragment, so the single-fragment
/// fast path in [`write_fragmented`] cannot apply — no chunk ever exceeds
/// `FRAGMENT_SIZE_THRESHOLD`, so such a file always yields at least two chunks, unless
/// [`WriteOptions::skip_holes`] finds it is one hole, which is a list of that one hole.
///
/// Under [`WriteOptions::skip_holes`] each hole the chunker hands out becomes a hole reference in
/// the list, with no task, no budget and no store.
///
/// `publish` fuses a `KeyType::Resolve` mapping into the upload of the tree's top-level fragment,
/// as it does in [`write_fragmented`]: publishing a file costs no round trip beyond the ones its
/// content already costs.
///
/// Before each chunk or hole it takes, and again once a chunk has its budget, the write checks for
/// a cancel of the work it serves. At a cancel it stores no more chunks, waits for the chunks in
/// flight, and fails with `Cancelled`. The chunks stored stay in the store, whole, and the list
/// naming them and its root are not written. Outside work that carries a cancellation, the check
/// always passes.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[inline]
#[lore_macro::test_pub]
#[allow(clippy::manual_async_fn)]
pub(crate) fn write_fragmented_from_file<'a>(
    destination: &'a WriteDestination,
    context: &'a Context,
    handle: crate::content::ContentHandle,
    size: usize,
    flags: &'a WriteOptions,
    publish: Option<&'a FusedPublish>,
) -> impl Future<Output = Result<(Address, bool, bool), StorageError>> + 'a {
    async move {
        let mut tasks = JoinSet::<Result<StoredChunk, StorageError>>::new();

        lore_base::lore_trace!(
            "Write and fragment file to immutable store: {size} bytes (flags {flags:?})",
        );

        let file_size = size as u64;
        let mut chunker = if let Some(step) = flags.cut_size() {
            FileChunker::fixed_size(handle, file_size, step).await
        } else {
            FileChunker::content_defined(handle, file_size).await
        };
        if flags.skip_holes {
            chunker = chunker.skipping_holes();
        }

        // The chunk the chunker pre-paid, as a slot so its use is tracked rather than inferred.
        let reserved_chunk = Arc::new(Semaphore::new(1));

        let cancellation = CancellationCheck::current();
        let mut results = ChunkResults::default();
        let mut chunk_index = 0usize;
        while let Some(chunk) = chunker.next_chunk().await? {
            results.reap(&mut tasks);
            if results.failure.is_some() {
                break;
            }
            if let Err(cancelled) = cancellation.check() {
                results.failure = Some(StorageError::from(cancelled));
                break;
            }

            let (chunk_offset, chunk_buffer) = match chunk {
                Chunk::Data { offset, data } => (offset as usize, data),
                Chunk::Hole { offset, .. } => {
                    results
                        .entries
                        .push(StoredChunk::hole(chunk_index, offset as usize, *context));
                    chunk_index += 1;
                    continue;
                }
            };
            let chunk_size = chunk_buffer.len();
            let mut chunk_buffer = Payload::Shared(chunk_buffer);

            let fragment = Fragment {
                flags: (*flags).into(),
                size_payload: chunk_size as u32,
                size_content: chunk_size as u64,
            };

            let mut chunk_budget =
                crate::concurrency::acquire_chunk_budget(chunk_size, &reserved_chunk).await;
            if let Err(cancelled) = cancellation.check() {
                results.failure = Some(StorageError::from(cancelled));
                break;
            }

            let destination = destination.clone();
            let (context, flags) = (*context, *flags);
            lore_base::lore_spawn!(tasks, async move {
                let hash = hash::hash_slice(chunk_buffer.as_slice());
                let (chunk_address, chunk_local, chunk_remote) = if flags.hash_only {
                    (Address { context, hash }, false, false)
                } else {
                    let result = store_fragment_publishing(
                        &destination,
                        &Address { context, hash },
                        &fragment,
                        &mut chunk_buffer,
                        FragmentOptions::of(flags),
                        &mut chunk_budget,
                        None,
                    )
                    .await?;
                    (result.address, result.stored_local, result.stored_durable)
                };
                Ok(StoredChunk {
                    index: chunk_index,
                    content_offset: chunk_offset,
                    address: chunk_address,
                    local: chunk_local,
                    remote: chunk_remote,
                })
            });
            chunk_index += 1;
        }

        // Holding a window while the list waits for budget is the hold-and-wait the
        // reservation exists to avoid.
        drop(chunker);

        write_chunk_list(
            &mut tasks,
            &mut results,
            chunk_index,
            destination,
            context,
            size,
            flags,
            publish,
        )
        .await
    }
}

/// What one stored chunk reports back: where its reference belongs in the fragment list, where
/// its bytes begin in the content, and the address it hashed to.
struct StoredChunk {
    index: usize,
    content_offset: usize,
    address: Address,
    /// Where this leaf came to rest, folded across the tree in [`write_chunk_list`]. A tree is
    /// only as stored as its least-stored leaf, which is what lets a caller publishing a key
    /// refuse to name content the server holds only part of.
    local: bool,
    remote: bool,
}

impl StoredChunk {
    /// The reference for a hole at `content_offset`: the zero hash, naming no fragment, which every
    /// store holds as much of as it needs.
    fn hole(index: usize, content_offset: usize, context: Context) -> Self {
        Self {
            index,
            content_offset,
            address: Address {
                hash: crate::types::Hash::default(),
                context,
            },
            local: true,
            remote: true,
        }
    }
}

/// Chunk store results gathered so far, so a file can drain its in-flight tasks part
/// way through without losing what already finished.
#[derive(Default)]
struct ChunkResults {
    entries: Vec<StoredChunk>,
    failure: Option<StorageError>,
}

impl ChunkResults {
    /// Await every task currently in `tasks`, keeping the first error seen.
    async fn drain(&mut self, tasks: &mut JoinSet<Result<StoredChunk, StorageError>>) {
        while let Some(result) = tasks.join_next().await {
            self.record(result);
        }
    }

    /// Collect the tasks that have already finished, without waiting for any.
    fn reap(&mut self, tasks: &mut JoinSet<Result<StoredChunk, StorageError>>) {
        while let Some(result) = tasks.try_join_next() {
            self.record(result);
        }
    }

    fn record(&mut self, result: Result<Result<StoredChunk, StorageError>, JoinError>) {
        match result
            .map_err(|e| StorageError::internal_with_context(e, "task failure"))
            .and_then(|r| r)
        {
            Ok(entry) => self.entries.push(entry),
            Err(err) => self.failure = self.failure.take().or(Some(err)),
        }
    }
}

/// Joins the per-chunk store tasks into a fragment reference list, then Merklizes it.
///
/// The list is reserved before it is allocated and the reservation travels into the write: a
/// list outlives the chunks it names, going on to be compressed, uploaded and stored.
///
/// Placement is the intersection across the leaves, not the union: a tree reported as remote
/// while one leaf failed to upload would let a key name content the server only partly holds.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[inline]
#[allow(clippy::too_many_arguments, clippy::manual_async_fn)]
fn write_chunk_list<'a>(
    tasks: &'a mut JoinSet<Result<StoredChunk, StorageError>>,
    results: &'a mut ChunkResults,
    chunk_count: usize,
    destination: &'a WriteDestination,
    context: &'a Context,
    size: usize,
    flags: &'a WriteOptions,
    publish: Option<&'a FusedPublish>,
) -> impl Future<Output = Result<(Address, bool, bool), StorageError>> + 'a {
    async move {
        results.drain(tasks).await;

        if let Some(err) = results.failure.take() {
            return Err(err);
        }

        if chunk_count == 0 {
            return Err(StorageError::internal(format!(
                "no chunks were written for {size} bytes of content"
            )));
        }

        let list_bytes = chunk_count * std::mem::size_of::<FragmentReference>();
        let mut list_permit = crate::concurrency::acquire_fragment_memory_permit(list_bytes).await;

        let mut list_buffer = BytesMut::with_count_capacity::<FragmentReference>(chunk_count);
        let list = list_buffer.as_type_slice_mut::<FragmentReference>();

        let mut leaves_local = true;
        let mut leaves_remote = true;
        for chunk in std::mem::take(&mut results.entries) {
            list[chunk.index].hash = chunk.address.hash;
            list[chunk.index].offset_content = chunk.content_offset as u64;
            leaves_local &= chunk.local;
            leaves_remote &= chunk.remote;
        }

        // Safety: one entry per chunk was written above, and the capacity was sized for that many.
        unsafe {
            list_buffer.set_count::<FragmentReference>(chunk_count);
        }

        let mut list = Payload::Shared(list_buffer.freeze());
        let (address, root_local, root_remote) = write_fragmentlist_boxed(
            destination,
            context,
            &mut list,
            size,
            flags,
            &mut list_permit,
            publish_if_remote(publish, leaves_remote),
        )
        .await?;
        Ok((
            address,
            root_local && leaves_local,
            root_remote && leaves_remote,
        ))
    }
}

/// The publish request to hand the level above, withdrawn when a child of this level did not reach
/// the remote.
///
/// The frame that stores the top-level fragment cannot see these children, so each level that can
/// gates the request as it passes it on. Without that, a tree the server holds only part of would
/// have its key published with the root's upload.
fn publish_if_remote(
    publish: Option<&FusedPublish>,
    children_remote: bool,
) -> Option<&FusedPublish> {
    publish.filter(|_| children_remote)
}

/// Report back that the top-level fragment's upload carried the key, so the caller owes it no
/// mapping write. Content already durable uploads nothing and leaves the request unmarked.
fn record_published(publish: Option<&FusedPublish>, result: &StoreResult) {
    if result.published
        && let Some(publish) = publish
    {
        publish.mark_published();
    }
}

/// The size of the next chunk of a fragment list with `remaining` bytes of references left: at most
/// `max_chunk_size`, and one reference less when a full chunk would leave a single reference. A
/// fragment list holds at least two references, so the last chunk is never one reference.
fn list_chunk_size(remaining: usize, max_chunk_size: usize) -> usize {
    let reference_size = std::mem::size_of::<FragmentReference>();
    if remaining == max_chunk_size + reference_size {
        max_chunk_size - reference_size
    } else {
        min(remaining, max_chunk_size)
    }
}

/// Helper function to write a list of fragment references
///
/// `permit` covers `buffer`, which the caller reserved before allocating it. It is reused for a
/// list that fits one fragment and split per chunk for one that does not, so the bytes are
/// charged once however deep the tree goes.
///
/// The next level is reserved while this level's chunks still hold their splits. That cannot
/// deadlock: nothing holding a chunk permit ever waits on the budget, so every holder drains
/// regardless.
///
/// A list that fits one fragment *is* the tree's top level, and it is stored last — every level
/// below has already been awaited by the frame that called this one. So it is the one place a
/// [`FusedPublish`] can be honoured, and the only place it is: the recursive branch passes the
/// request on rather than acting on it.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[inline]
#[allow(clippy::too_many_arguments, clippy::manual_async_fn)]
fn write_fragmentlist_impl<'a>(
    destination: &'a WriteDestination,
    context: &'a Context,
    buffer: &'a mut Payload<'_>,
    content_size: usize,
    flags: &'a WriteOptions,
    permit: &'a mut Option<tokio::sync::OwnedSemaphorePermit>,
    publish: Option<&'a FusedPublish>,
) -> impl Future<Output = Result<(Address, bool, bool), StorageError>> + 'a {
    async move {
        let size = buffer.as_slice().len();

        if size <= FRAGMENT_SIZE_THRESHOLD {
            let address = Address {
                context: *context,
                hash: hash::hash_slice(buffer.as_slice()),
            };
            let fragment = Fragment {
                flags: flags.as_u32() | FragmentFlags::PayloadFragmented,
                size_payload: size as u32,
                size_content: content_size as u64,
            };
            if flags.hash_only {
                Ok((address, false, false))
            } else {
                if permit.is_none() {
                    *permit = crate::concurrency::acquire_fragment_memory_permit(size).await;
                }
                let result = store_fragment_publishing(
                    destination,
                    &address,
                    &fragment,
                    buffer,
                    // Fragment lists have local priority.
                    FragmentOptions::new(true, flags.remote_query),
                    permit,
                    publish.map(FusedPublish::key),
                )
                .await?;
                record_published(publish, &result);
                Ok((result.address, result.stored_local, result.stored_durable))
            }
        } else {
            // Fixed size chunking for fragment list
            let mut tasks = JoinSet::<Result<StoredChunk, StorageError>>::new();
            let mut chunk_index = 0usize;
            let mut chunk_offset = 0;
            let mut chunk_content_offset = 0;

            let max_fragment_ref_count =
                FRAGMENT_SIZE_THRESHOLD / std::mem::size_of::<FragmentReference>();
            let max_chunk_size = std::mem::size_of::<FragmentReference>() * max_fragment_ref_count;

            let aligned = buffer
                .take()
                .into_shared()
                .to_aligned::<FragmentReference>();
            let fragment_references = aligned.as_type_slice::<FragmentReference>();

            while chunk_offset < size {
                let chunk_size = list_chunk_size(size - chunk_offset, max_chunk_size);
                let mut chunk_buffer =
                    Payload::Shared(aligned.slice(chunk_offset..(chunk_offset + chunk_size)));

                let chunk_fragment_ref_index =
                    chunk_offset / std::mem::size_of::<FragmentReference>();
                let next_fragment_ref_index = chunk_fragment_ref_index
                    + (chunk_size / std::mem::size_of::<FragmentReference>());

                let chunk_content_size = if chunk_offset + chunk_size < size {
                    fragment_references[next_fragment_ref_index].offset_content as usize
                } else {
                    content_size
                } - fragment_references[chunk_fragment_ref_index]
                    .offset_content as usize;

                let fragment = Fragment {
                    flags: flags.as_u32() | FragmentFlags::PayloadFragmented,
                    size_payload: chunk_size as u32,
                    size_content: chunk_content_size as u64,
                };

                let mut chunk_permit = if flags.hash_only {
                    None
                } else {
                    let needed = crate::concurrency::fragment_permit_count(chunk_size) as usize;
                    match permit.as_mut().and_then(|permit| permit.split(needed)) {
                        Some(permit) => Some(permit),
                        None => {
                            crate::concurrency::acquire_fragment_memory_permit(chunk_size).await
                        }
                    }
                };

                let destination = destination.clone();
                let (context, flags) = (*context, *flags);
                lore_base::lore_spawn!(tasks, async move {
                    let hash = hash::hash_slice(chunk_buffer.as_slice());
                    let (chunk_address, chunk_local, chunk_remote) = if flags.hash_only {
                        (Address { context, hash }, false, false)
                    } else {
                        let result = store_fragment_publishing(
                            &destination,
                            &Address { context, hash },
                            &fragment,
                            &mut chunk_buffer,
                            FragmentOptions::of(flags),
                            &mut chunk_permit,
                            None,
                        )
                        .await?;
                        (result.address, result.stored_local, result.stored_durable)
                    };
                    Ok(StoredChunk {
                        index: chunk_index,
                        content_offset: chunk_content_offset,
                        address: chunk_address,
                        local: chunk_local,
                        remote: chunk_remote,
                    })
                });

                chunk_content_offset += chunk_content_size;
                chunk_offset += chunk_size;
                chunk_index += 1;
            }
            drop(aligned);

            let list_count = tasks.len();
            let next_bytes = list_count * std::mem::size_of::<FragmentReference>();
            let mut next_permit =
                crate::concurrency::acquire_fragment_memory_permit(next_bytes).await;
            let mut list_buffer = BytesMut::with_count_capacity::<FragmentReference>(list_count);
            let list = list_buffer.as_type_slice_mut::<FragmentReference>();

            let mut failure = None;
            let mut children_local = true;
            let mut children_remote = true;
            while let Some(result) = tasks.join_next().await {
                match result
                    .map_err(|e| StorageError::internal_with_context(e, "task failure"))
                    .and_then(|r| r)
                {
                    Ok(chunk) => {
                        list[chunk.index].hash = chunk.address.hash;
                        list[chunk.index].offset_content = chunk.content_offset as u64;
                        children_local &= chunk.local;
                        children_remote &= chunk.remote;
                    }
                    Err(err) => {
                        failure = failure.or(Some(err));
                    }
                }
            }

            if let Some(err) = failure {
                return Err(err);
            }
            drop(permit.take());

            // Safety: one entry per chunk was written above, and the capacity was sized for that many.
            unsafe {
                list_buffer.set_count::<FragmentReference>(list_count);
            }
            let mut next_list = Payload::Shared(list_buffer.freeze());

            let (address, node_local, node_remote) = write_fragmentlist_boxed(
                destination,
                context,
                &mut next_list,
                content_size,
                flags,
                &mut next_permit,
                publish_if_remote(publish, children_remote),
            )
            .await?;
            Ok((
                address,
                node_local && children_local,
                node_remote && children_remote,
            ))
        }
    }
}

/// [`write_fragmentlist_impl`] on the heap, which breaks the recursion of its future through the
/// levels of a fragment list.
#[allow(clippy::type_complexity)]
fn write_fragmentlist_boxed<'a>(
    destination: &'a WriteDestination,
    context: &'a Context,
    buffer: &'a mut Payload<'_>,
    content_size: usize,
    flags: &'a WriteOptions,
    permit: &'a mut Option<tokio::sync::OwnedSemaphorePermit>,
    publish: Option<&'a FusedPublish>,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(Address, bool, bool), StorageError>> + Send + 'a>,
> {
    Box::pin(write_fragmentlist_impl(
        destination,
        context,
        buffer,
        content_size,
        flags,
        permit,
        publish,
    ))
}

/// Writes `buffer`, a list of fragment references, as [`write_fragmentlist_impl`] does, with its
/// future on the heap.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
pub fn write_fragmentlist(
    store: Arc<dyn ImmutableStore>,
    partition: Partition,
    context: Context,
    buffer: Bytes,
    content_size: usize,
    flags: WriteOptions,
    remote_session: Option<Arc<StorageSession>>,
    writes: WriteContext,
    mut permit: Option<tokio::sync::OwnedSemaphorePermit>,
    publish: Option<Arc<FusedPublish>>,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(Address, bool, bool), StorageError>> + Send>,
> {
    let destination = WriteDestination {
        store,
        partition,
        session: remote_session,
        writes,
    };
    let mut buffer = Payload::Shared(buffer);
    Box::pin(async move {
        write_fragmentlist_impl(
            &destination,
            &context,
            &mut buffer,
            content_size,
            &flags,
            &mut permit,
            publish.as_deref(),
        )
        .await
    })
}
