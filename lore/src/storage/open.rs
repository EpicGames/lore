// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_storage_open` — acquire a handle to a content-addressed store.
//!
//! Two modes:
//! - **Disk-backed** (`repository_path` non-empty, `in_memory == 0`): finds the immutable store
//!   with `lore_revision::repository::immutable_store_path_and_options`, opens it with
//!   `create_immutable_store_at_path`, and opens the mutable store and claims both with
//!   `claim_opened_stores`, through the path-keyed cache in `lore_revision`, for the handle's
//!   lifetime. Two handles on the same path share one underlying `Arc<dyn ImmutableStore>` and its
//!   evictor.
//! - **In-memory** (`repository_path` empty, `in_memory == 1`): calls
//!   `LocalImmutableStore::new(None, ...)` + `LocalMutableStore::new(None, ...)` directly. Each
//!   open produces an independent backend pair — no cache.
//!
//! In either mode, the returned backend Arcs are wrapped in a fresh per-handle `StoreInternal`.
//! When `args.has_remote_config != 0`, a `RemoteEndpoint` keyed by the handle's identity is
//! also constructed and stashed on the `StoreInternal` for ops that consult a peer service.
//! Construction does not open the gRPC connection; the connection is established lazily by the
//! first session lookup. The handle is registered and delivered via `LORE_EVENT_STORAGE_OPENED`
//! before `Complete`.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use futures::future::Either;
use lore_base::cancellation::check_cancelled;
use lore_base::error::InvalidArguments;
use lore_base::runtime::LORE_CONTEXT;
use lore_error_set::prelude::*;
use lore_macro::LoreArgs;
use lore_macro::ValidateText;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreString;
use lore_revision::lore::execution_context;
use lore_revision::protocol::RemoteEndpoint;
use lore_revision::repository;
use lore_revision::repository::RepositoryConfig;
use lore_revision::repository::get_dot_lore_path;
use lore_revision::store::event::LoreStorageOpenedEventData;
use lore_revision::util::path::make_absolute;
use lore_storage::ImmutableStore;
use lore_storage::MutableStore;
use lore_storage::StorageError;
use lore_storage::local::immutable_store::ImmutableStoreCreateOptions;
use lore_storage::local::immutable_store::ImmutableStoreSettings;
use lore_storage::local::immutable_store::create as create_immutable;
use lore_storage::local::mutable_store::LocalMutableStore;
use lore_storage::local::mutable_store::MutableStoreSettings;
use lore_storage::local::store_lock::StoreHold;

use crate::call::PreparedStoreOpen;
use crate::call::armed;
use crate::call::no_repository_call;
use crate::call::open_without_waiting;
use crate::call::setup_execution;
use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreGlobalArgs;
use crate::storage::handle;
use crate::storage::store::BoundFlags;
use crate::storage::store::StoreInternal;
use crate::util::log_command_done;
use crate::util::log_command_info;

/// Remote endpoint configuration for a storage handle.
#[repr(C)]
#[derive(
    Debug,
    Clone,
    PartialEq,
    Default,
    ValidateText,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
pub struct LoreStorageRemoteConfig {
    /// gRPC endpoint of the peer storage service; authenticated with the open call's `globals.identity`
    pub remote_url: LoreString,
}

/// Arguments for `lore_storage_open`.
#[repr(C)]
#[derive(
    Debug,
    Clone,
    PartialEq,
    Default,
    LoreArgs,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[handler(open_local)]
pub struct LoreStorageOpenArgs {
    /// Path to an existing lore repository; must be empty when `in_memory` is set
    pub repository_path: LoreString,
    /// Open a fresh in-memory store; `repository_path` must then be empty
    pub in_memory: u8,
    /// Remote endpoint binding for ops that consult a peer; honored only when `has_remote_config` is set
    pub remote_config: LoreStorageRemoteConfig,
    /// Activate `remote_config`; otherwise the handle has no remote
    pub has_remote_config: u8,
    /// Alias of `globals.trust_remote` for this handle: the handle trusts its remote when either is
    /// set, so payloads fetched from it have only their sizes checked against their length and are
    /// never hashed. Payloads the local store holds are never hashed either way.
    pub skip_verify: u8,
    /// Soft cap on total immutable-store bytes (compactor target). A non-zero cache target enables
    /// incremental background GC for the handle; `0` then selects the default. A store this
    /// process already has open takes these targets; a shared store keeps its own instead
    pub cache_target_bytes: u64,
    /// Soft cap on immutable-store fragment count (evictor target). A non-zero cache target enables
    /// incremental background GC for the handle; `0` then selects the default. A store this
    /// process already has open takes these targets; a shared store keeps its own instead
    pub cache_target_fragments: u64,
}

// Lock the C ABI layout of `LoreStorageOpenArgs`. The struct is exposed via cbindgen and
// callers must zero-initialize it (`= {0}` in C). Re-ordering existing fields breaks ABI
// compatibility; appending new fields at the tail is safe IF the caller zero-initialized.
// This assertion catches accidental field re-ordering at compile time.
//
// Layout on a 64-bit target with `#[repr(C)]`:
//   repository_path: LoreString { ptr, len }              → 16 bytes
//   in_memory: u8 + 7-byte tail pad                       →  8 bytes
//   remote_config: LoreStorageRemoteConfig { LoreString } → 16 bytes
//   has_remote_config: u8, skip_verify: u8 + 6-byte pad   →  8 bytes
//   cache_target_bytes: u64                               →  8 bytes
//   cache_target_fragments: u64                           →  8 bytes
//                                                  total  → 64 bytes
const _: () = assert!(std::mem::size_of::<LoreStorageOpenArgs>() == 64);

/// Default soft cap on total bytes held in the immutable store when `gc=1` and the caller
/// passes `cache_target_bytes = 0`.
#[lore_macro::test_pub]
const DEFAULT_CACHE_TARGET_BYTES: usize = 1 << 30;

/// Default soft cap on fragment count when `gc=1` and the caller passes
/// `cache_target_fragments = 0`.
#[lore_macro::test_pub]
const DEFAULT_CACHE_TARGET_FRAGMENTS: usize = 1 << 20;

/// Internal floor the evictor enforces in `lore-storage`. Targets below this are silently
/// raised by the evictor; the open path warns the caller so a misconfiguration doesn't go
/// unnoticed.
const EVICTOR_MIN_CAPACITY: usize = 1 << 20;

/// Build the `ImmutableStoreCreateOptions` for a handle from the caller's cache targets.
/// Incremental background GC (evictor + compactor) is opt-in per handle: with both targets
/// `0` the result is `none()` — no evictor or compactor spawn. When either target is non-zero,
/// GC is enabled and a `0` field resolves to the built-in default; a non-zero
/// `cache_target_fragments` below the evictor's internal floor (`EVICTOR_MIN_CAPACITY`) is
/// passed through but logged at `warn` so the caller knows the effective cap is the floor, not
/// the value they asked for.
#[lore_macro::test_pub]
fn build_create_options(
    cache_target_bytes: u64,
    cache_target_fragments: u64,
) -> ImmutableStoreCreateOptions {
    if cache_target_bytes == 0 && cache_target_fragments == 0 {
        return ImmutableStoreCreateOptions::none();
    }
    let max_size = if cache_target_bytes == 0 {
        DEFAULT_CACHE_TARGET_BYTES
    } else {
        cache_target_bytes as usize
    };
    let max_capacity = if cache_target_fragments == 0 {
        DEFAULT_CACHE_TARGET_FRAGMENTS
    } else {
        cache_target_fragments as usize
    };
    if cache_target_fragments != 0 && (cache_target_fragments as usize) < EVICTOR_MIN_CAPACITY {
        lore_base::lore_warn!(
            "cache_target_fragments={cache_target_fragments} is below the evictor's internal floor of {EVICTOR_MIN_CAPACITY}; the effective fragment cap will be the floor"
        );
    }
    ImmutableStoreCreateOptions {
        max_capacity: Some(max_capacity),
        eviction_delay: None,
        max_size: Some(max_size),
        compaction_delay: None,
    }
}

/// Acquire a handle to a content-addressed store.
///
/// On success the caller receives `LORE_EVENT_STORAGE_OPENED` carrying
/// `{handle}` before `Complete` with `status` `0`. On failure, no
/// `STORAGE_OPENED` fires; `Complete` carries the error code in `status` and
/// the full detail in its `error` field.
pub fn open(
    globals: LoreGlobalArgs,
    args: LoreStorageOpenArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, open_local)
}

fn open_local(
    globals: LoreGlobalArgs,
    args: LoreStorageOpenArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed(
        if globals.no_block() && args.in_memory == 0 && !args.repository_path.is_empty() {
            Either::Right(Box::pin(open_local_without_waiting(
                globals, args, callback,
            )))
        } else {
            Either::Left(no_repository_call(
                globals,
                callback,
                args,
                open,
                open_stores,
            ))
        },
    )
}

/// [`open_local`] for a call made with `no_block` that opens the stores of an instance: the open
/// runs through [`open_without_waiting`], so the call completes with `WouldBlock` where the
/// immutable store is busy once the open is prepared ([`prepare_stores`]), which checks the
/// arguments first, as without `no_block`. The hold lasts until the handle has opened and claimed
/// the stores, and the call otherwise runs as without `no_block`.
///
/// Boxed by its caller: only a call made with `no_block` runs it.
async fn open_local_without_waiting(
    globals: LoreGlobalArgs,
    args: LoreStorageOpenArgs,
    callback: LoreEventCallback,
) -> i32 {
    let execution = setup_execution(globals, callback);
    LORE_CONTEXT
        .scope(execution, async move {
            log_command_info(&open, &args);
            let time_start = Instant::now();

            let detail = open_without_waiting(|| prepare_stores(args))
                .await
                .err()
                .unwrap_or_default();

            log_command_done(&open, time_start);
            execution_context().dispatcher.complete(detail).await
        })
        .await
}

/// Opens the stores `args` names and registers a handle on them, delivering it in
/// `LORE_EVENT_STORAGE_OPENED`: [`prepare_stores`], then [`finish_stores`].
fn open_stores(args: LoreStorageOpenArgs) -> impl Future<Output = Result<(), StorageError>> {
    futures::TryFutureExt::and_then(prepare_stores(args), finish_stores)
}

/// A storage open prepared up to its stores, as [`prepare_stores`] gives it: it has checked its
/// arguments and found the stores it opens, and holds no lock.
struct PreparedStores {
    args: LoreStorageOpenArgs,
    bound_flags: BoundFlags,
    identity: String,
    stores: HandleStores,
}

/// The stores a [`PreparedStores`] opens.
///
/// Its variants differ in size by the instance's config, which is not boxed: one is held per open,
/// in the open's future, where a box would cost every storage open an allocation.
#[allow(clippy::large_enum_variant)]
enum HandleStores {
    /// Fresh stores in memory, the immutable store created with `create_options`.
    InMemory {
        create_options: ImmutableStoreCreateOptions,
    },
    /// The stores of the instance whose Lore directory is `dotpath` and whose config is `config`,
    /// its immutable store in `directory`, opened with `options`.
    OfInstance {
        config: RepositoryConfig,
        dotpath: PathBuf,
        directory: PathBuf,
        options: ImmutableStoreCreateOptions,
    },
}

impl PreparedStoreOpen for PreparedStores {
    type Opened = ();
    type Error = StorageError;

    fn immutable_store_directory(&self) -> Option<&Path> {
        match &self.stores {
            HandleStores::OfInstance { directory, .. } => Some(directory),
            HandleStores::InMemory { .. } => None,
        }
    }

    fn finish(self) -> impl Future<Output = Result<(), StorageError>> {
        finish_stores(self)
    }
}

/// The first step of [`open_stores`]: checks `args` against the call's globals, and finds the
/// stores they name, taking no lock.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn prepare_stores(
    args: LoreStorageOpenArgs,
) -> impl Future<Output = Result<PreparedStores, StorageError>> {
    async move {
        let path = args.repository_path.as_str();
        let in_memory = args.in_memory != 0;

        let bound_flags = BoundFlags::try_from_globals(execution_context().globals())?;
        // Bound `remote=1` without a `remote_config` produces a silently-broken handle —
        // every read misses local then finds no remote. Reject up front.
        if bound_flags.remote && args.has_remote_config == 0 {
            return Err(StorageError::from(InvalidArguments {
                reason: "`globals.remote=1` requires `has_remote_config != 0`".into(),
            }));
        }
        let create_options = if execution_context().globals().no_gc() {
            ImmutableStoreCreateOptions::none()
        } else {
            build_create_options(args.cache_target_bytes, args.cache_target_fragments)
        };

        let identity = execution_context()
            .globals()
            .identity()
            .unwrap_or("")
            .to_owned();

        let stores = match (path.is_empty(), in_memory) {
            (true, true) => HandleStores::InMemory { create_options },
            (false, false) => {
                // Made absolute against the call's working directory, falling back to the raw
                // path on failure so the dotpath check below surfaces the real error. The store
                // caches resolve whichever spelling arrives to the directory it names.
                let absolute = make_absolute(path).unwrap_or_else(|_| PathBuf::from(path));
                let dotpath = get_dot_lore_path(&absolute).map_err(|err| {
                    if !err.is_invalid_path() {
                        return StorageError::internal_with_context(
                            err,
                            "finding the Lore directory of the repository",
                        );
                    }
                    StorageError::from(InvalidArguments {
                        reason: format!(
                            "unable to find .lore directory for repository at {}",
                            absolute.display(),
                        ),
                    })
                })?;
                // Without this guard, `load_repository_config` would return defaults and
                // `LocalImmutableStore` would create the directory tree, silently fabricating
                // a fresh repo on any path.
                if !dotpath.is_dir() {
                    return Err(StorageError::from(InvalidArguments {
                        reason: format!(
                            "no lore repository at {} (missing {})",
                            absolute.display(),
                            dotpath.display()
                        ),
                    }));
                }
                let config = repository::load_repository_config(&absolute)
                    .forward_any::<StorageError>("loading repository config")?;
                let (directory, options) =
                    repository::immutable_store_path_and_options(&config, &dotpath, create_options)
                        .await
                        .forward_any::<StorageError>("finding the immutable store")?;
                HandleStores::OfInstance {
                    config,
                    dotpath,
                    directory,
                    options,
                }
            }
            _ => {
                return Err(StorageError::from(InvalidArguments {
                    reason: "`repository_path` non-empty requires `in_memory == 0`; \
                             `repository_path` empty requires `in_memory == 1`"
                        .into(),
                }));
            }
        };

        Ok(PreparedStores {
            args,
            bound_flags,
            identity,
            stores,
        })
    }
}

/// The rest of [`open_stores`]: opens and claims the stores `prepared` found
/// ([`open_handle_stores`]), and registers a handle on them.
///
/// Maps the future that opens the stores, so only that future and the parts of `prepared` the
/// registration uses are held while the stores open.
fn finish_stores(prepared: PreparedStores) -> impl Future<Output = Result<(), StorageError>> {
    let PreparedStores {
        args,
        bound_flags,
        identity,
        stores,
    } = prepared;
    futures::FutureExt::map(open_handle_stores(stores), move |opened| {
        let (immutable, mutable, stores) = opened?;
        let remote = if args.has_remote_config != 0 {
            let url = args.remote_config.remote_url.as_str();
            if url.is_empty() {
                return Err(StorageError::from(InvalidArguments {
                    reason: "`remote_config.remote_url` must be non-empty when \
                             `has_remote_config != 0`"
                        .into(),
                }));
            }
            let identity_for_remote = if identity.is_empty() {
                None
            } else {
                Some(identity.as_str())
            };
            Some(Arc::new(RemoteEndpoint::new(url, identity_for_remote)))
        } else {
            None
        };

        let store = Arc::new(
            StoreInternal::new(
                identity,
                immutable,
                mutable,
                remote,
                bound_flags,
                args.skip_verify != 0 || execution_context().globals().trust_remote(),
                stores,
            )
            .holding_background_flush(execution_context().globals().no_background_flush()),
        );
        let handle = handle::register(store);
        LoreEvent::StorageOpened(LoreStorageOpenedEventData {
            handle_id: handle.handle_id,
        })
        .send();
        Ok::<(), StorageError>(())
    })
}

/// A storage handle's stores and the claims it holds on them, as [`open_handle_stores`] gives
/// them.
type OpenedHandleStores = (Arc<dyn ImmutableStore>, Arc<dyn MutableStore>, StoreHold);

/// The stores of a storage handle, with the claims it holds on them: `stores` opened, and
/// claimed for as long as the handle is open. An open store is one this process is using, and the
/// flock is how other processes are told, so the claim belongs to the handle's lifetime, not to
/// each call made through it. Every operation through the handle then joins this claim instead of
/// taking a lock and reading the epoch of its own. A store in memory takes no claim.
///
/// Each kind of stores opens in a future of its own, holding only what that kind needs. The stores
/// of an instance open only where the call had not been cancelled at the check before them, and a
/// cancel while the open waits for another open or another process to let go of one of them, as it
/// opens or claims them, stops it, leaving neither open nor claimed for it.
fn open_handle_stores(
    stores: HandleStores,
) -> impl Future<Output = Result<OpenedHandleStores, StorageError>> {
    match stores {
        HandleStores::InMemory { create_options } => Either::Left(async move {
            let immutable = create_immutable(
                Option::<PathBuf>::None,
                create_options,
                false,
                ImmutableStoreSettings::default(),
            )
            .await
            .forward_any::<StorageError>("creating in-memory immutable store")?;
            lore_storage::maintenance::spawn_gc(&immutable, &create_options);
            let mutable: Arc<dyn MutableStore> = Arc::new(
                LocalMutableStore::new(
                    Option::<&std::path::Path>::None,
                    MutableStoreSettings::default(),
                    immutable.clone(),
                )
                .await
                .forward::<StorageError>("creating in-memory mutable store")?,
            );
            Ok::<_, StorageError>((immutable, mutable, StoreHold::default()))
        }),
        HandleStores::OfInstance {
            config,
            dotpath,
            directory,
            options,
        } => Either::Right(async move {
            check_cancelled()?;
            let (immutable, opening) =
                repository::create_immutable_store_at_path(directory, options, false)
                    .await
                    .forward_any::<StorageError>("opening immutable store")?;
            let (immutable, mutable, stores) =
                repository::claim_opened_stores(immutable, opening, |immutable| {
                    repository::create_client_mutable_store(&config, &dotpath, immutable)
                })
                .await
                .forward_any::<StorageError>("opening the mutable store and claiming both")?;
            Ok::<_, StorageError>((immutable, mutable as Arc<dyn MutableStore>, stores))
        }),
    }
}
