// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::HashSet;
use std::pin::Pin;
use std::pin::pin;
use std::sync::Arc;

use lore_base::lore_spawn;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Hash;
use lore_proto::lore::model::v1 as model_v1;
use lore_proto::lore::thin_client::v1 as thin_client_v1;
use lore_proto::lore::thin_client::v1::RevisionDiffRequest;
use lore_proto::lore::thin_client::v1::RevisionDiffResponse;
use lore_proto::lore::thin_client::v1::revision_diff_response::Payload;
use lore_revision::branch;
use lore_revision::branch::BranchError;
use lore_revision::change::NodeChange;
use lore_revision::diff::diff_revision_paths;
use lore_revision::link;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::repository::RepositoryContext;
use lore_revision::revision::DiffItem;
use lore_revision::revision::LinkSettlement;
use lore_revision::state::State;
use lore_telemetry::tracing::fields::BRANCH_ID;
use lore_telemetry::tracing::fields::REPOSITORY_ID;
use lore_telemetry::tracing::fields::REVISION;
use tokio::sync::mpsc;
use tokio_stream::Stream;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tracing::Instrument;
use tracing::debug;
use tracing::warn;

use super::helpers::PartitionTable;
use super::helpers::diff_conflict_from_pair;
use super::helpers::identifier_for_signature;
use super::helpers::link_pin_change_to_diff_change;
use super::helpers::node_change_to_diff_change;
use super::helpers::resolve_to_identifier;
use crate::authnz::repository_authorizer::RepositoryAuthorizer;
use crate::grpc::FilterCancelledExt;
use crate::grpc::FilterSlowDownExt;
use crate::grpc::check_request_cancelled;
use crate::grpc::extract_correlation_id;
use crate::grpc::get_repository;
use crate::grpc::get_user_id;
use crate::grpc::link_read_authorizer;
use crate::grpc::until_request_cancelled;
use crate::grpc::warn_error_to_status;
use crate::util::core_hop::request_cancellation;
use crate::util::setup_execution;

#[lore_macro::test_pub]
type RevisionDiffStream =
    Pin<Box<dyn Stream<Item = Result<RevisionDiffResponse, Status>> + Send + 'static>>;

/// Default maximum number of source-side change items the thin-client
/// `RevisionDiff` handler accepts for a 3-way diff. Diffs whose source
/// side exceeds this count abort with `Status::resource_exhausted`
/// before target's walk runs; callers needing unbounded diffs use the
/// SDK (`lore-capi` or `lore` CLI). Operators can override per
/// deployment via `feature.revision_diff_source_cap` in the server
/// config; this constant is the fallback when no override is set.
///
/// Default ≈ 100k items × ~232 bytes/`NodeChange` + heap paths ≈ ~50 MB
/// worst-case for the source `Vec`. See
/// `docs/specs/streaming-three-way-revision-diff.md` Open Question #3
/// for calibration discussion.
pub const DEFAULT_REVISION_DIFF_SOURCE_CAP: usize = 100_000;

/// Resolved tunables for the v1 thin-client `RevisionDiff` handler.
/// Built once at server start from `FeatureSettings` and threaded
/// through `LoreThinClientV1Service` into the per-request handler.
#[derive(Clone, Copy, Debug)]
pub struct RevisionDiffConfig {
    /// Source-side change-count cap. A 3-way diff whose source side changes more paths than
    /// this fails with `BranchError::Oversized` before the target side is walked.
    pub source_cap: usize,
    /// Permit count for the parallel history-walk semaphore inside
    /// `revision::diff3_with_source_cap`, and for the revision
    /// comparisons of its walks of the history lines for deleted paths.
    /// `None` falls back to
    /// `lore_revision::revision::DEFAULT_HISTORY_WALK_CONCURRENCY`.
    pub history_walk_concurrency: Option<usize>,
}

impl Default for RevisionDiffConfig {
    fn default() -> Self {
        Self {
            source_cap: DEFAULT_REVISION_DIFF_SOURCE_CAP,
            history_walk_concurrency: None,
        }
    }
}

/// `lore.thin_client.v1.ThinClientService.RevisionDiff` handler.
///
/// Server-streams a `RevisionDiffHeader` first (echoing both resolved
/// revisions and, for 3-way diffs, the resolved common-ancestor base),
/// then `DiffChange` items, then — in 3-way mode only — `DiffConflict`
/// items.
///
/// Mode selection is server-side from revision metadata:
/// * **2-way** when both revisions live on the same branch, or when
///   one is the branch point of the other's branch.
/// * **3-way** otherwise. The branches' stacks give a candidate for
///   the common ancestor, and walks of both histories search for the
///   newest revision both reach. The call fails with
///   `FAILED_PRECONDITION` where [`branch::resolve_diff3_base`] fails
///   with `Divergent`.
///   When the base is one of the two revisions, the diff falls back to
///   **2-way**.
///
/// Identical revisions short-circuit to an OK header-only stream with
/// `_base` unset.
#[tracing::instrument(name = "RevisionDiff::v1::handle", skip_all)]
pub async fn handler(
    request: Request<RevisionDiffRequest>,
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    repository_authorizer: Arc<dyn RepositoryAuthorizer>,
    config: RevisionDiffConfig,
    history_step_size: u64,
    acceleration: crate::grpc::server::RevisionListAcceleration,
) -> Result<Response<RevisionDiffStream>, Status> {
    let repository_id = get_repository(request.metadata())?;
    let user_id = get_user_id(request.extensions());
    let can_read = link_read_authorizer(&repository_authorizer, request.extensions());
    let correlation_id = extract_correlation_id(&request).unwrap_or_default();
    let req = request.into_inner();

    let Some(query_from) = req.query_from else {
        return Err(Status::invalid_argument(
            "RevisionDiffRequest.query_from must be set",
        ));
    };
    let Some(query_to) = req.query_to else {
        return Err(Status::invalid_argument(
            "RevisionDiffRequest.query_to must be set",
        ));
    };
    let autoresolve = req.autoresolve;

    let execution = setup_execution(module_path!(), correlation_id, user_id);
    let repository = Arc::new(RepositoryContext::new_server_context(
        immutable_store,
        mutable_store,
        repository_id,
        can_read,
    ));

    LORE_CONTEXT
        .scope(execution, async move {
            // Resolve both sides up-front so unary errors surface before
            // the stream opens.
            let (from_sig, from_id) = resolve_to_identifier(
                &repository,
                query_from.into(),
                history_step_size,
                acceleration,
            )
            .await?;
            let (to_sig, to_id) = resolve_to_identifier(
                &repository,
                query_to.into(),
                history_step_size,
                acceleration,
            )
            .await?;

            let (tx, rx) = mpsc::channel(256);

            lore_spawn!(
                async move {
                    stream_diff(
                        repository,
                        from_sig,
                        from_id,
                        to_sig,
                        to_id,
                        autoresolve,
                        config,
                        tx,
                    )
                    .await;
                }
                .in_current_span()
            );

            let stream: RevisionDiffStream = Box::pin(ReceiverStream::from(rx));
            Ok(Response::new(stream))
        })
        .await
}

#[allow(clippy::too_many_arguments)]
async fn stream_diff(
    repository: Arc<RepositoryContext>,
    from_sig: Hash,
    from_id: model_v1::RevisionIdentifier,
    to_sig: Hash,
    to_id: model_v1::RevisionIdentifier,
    autoresolve: bool,
    config: RevisionDiffConfig,
    tx: mpsc::Sender<Result<RevisionDiffResponse, Status>>,
) {
    // Identical short-circuit: emit a header-only OK stream.
    if from_sig == to_sig {
        let header = thin_client_v1::RevisionDiffHeader {
            identifier_from: Some(from_id),
            signature_from: from_sig.into(),
            identifier_to: Some(to_id),
            signature_to: to_sig.into(),
            identifier_base: None,
            signature_base: None,
        };
        let _ = send_header(&tx, header).await;
        return;
    }

    let from_branch = BranchId::from(&from_id.branch_id);
    let to_branch = BranchId::from(&to_id.branch_id);

    // 2-way mode kicks in when the two revisions share a branch OR when
    // one is the branch point of the other's branch — in both cases
    // there is no divergence to merge.
    let two_way = if from_branch == to_branch {
        debug!(
            {REPOSITORY_ID} = %repository.id,
            {BRANCH_ID} = %from_branch,
            "RevisionDiff: same branch → 2-way",
        );
        true
    } else if from_branch.is_zero() || to_branch.is_zero() {
        debug!(
            {REPOSITORY_ID} = %repository.id,
            from_branch = %from_branch,
            to_branch = %to_branch,
            "RevisionDiff: a branch is zeroed → 2-way",
        );
        true
    } else {
        match is_branch_point_of_other(&repository, from_sig, to_branch, to_sig, from_branch).await
        {
            Ok(true) => {
                debug!(
                    {REPOSITORY_ID} = %repository.id,
                    "RevisionDiff: branch-point-of-other → 2-way",
                );
                true
            }
            Ok(false) => false,
            Err(status) => {
                let _ = tx.send(Err(status)).await;
                return;
            }
        }
    };

    if two_way {
        if let Err(status) = run_two_way(&repository, from_sig, from_id, to_sig, to_id, &tx).await {
            let _ = tx.send(Err(status)).await;
        }
    } else if let Err(status) = run_three_way(
        &repository,
        from_sig,
        from_id,
        from_branch,
        to_sig,
        to_id,
        to_branch,
        autoresolve,
        config,
        &tx,
    )
    .await
    {
        let _ = tx.send(Err(status)).await;
    }
}

/// Returns `Ok(true)` when either `from_sig` appears as a branch point
/// in `to_branch`'s stack, or `to_sig` appears in `from_branch`'s
/// stack. Used to fold the "branch point of other's branch" case into
/// 2-way mode.
async fn is_branch_point_of_other(
    repository: &Arc<RepositoryContext>,
    from_sig: Hash,
    to_branch: BranchId,
    to_sig: Hash,
    from_branch: BranchId,
) -> Result<bool, Status> {
    if branch_stack_contains(repository, to_branch, from_sig).await? {
        return Ok(true);
    }
    if branch_stack_contains(repository, from_branch, to_sig).await? {
        return Ok(true);
    }
    Ok(false)
}

async fn branch_stack_contains(
    repository: &Arc<RepositoryContext>,
    branch_id: BranchId,
    revision: Hash,
) -> Result<bool, Status> {
    let metadata = match branch::metadata(repository.clone(), branch_id)
        .await
        .filter_slow_down()?
    {
        Ok(metadata) => metadata,
        Err(err) if err.is_branch_not_found() => return Ok(false),
        Err(err) => {
            warn!(
                {REPOSITORY_ID} = %repository.id, {BRANCH_ID} = %branch_id, ?err,
                "Failed to load branch metadata for branch-point check",
            );
            return Err(warn_error_to_status(&err, |e| {
                Status::internal(e.to_string())
            }));
        }
    };
    Ok(branch::stack(&metadata)
        .iter()
        .any(|point| point.revision == revision))
}

async fn run_two_way(
    repository: &Arc<RepositoryContext>,
    from_sig: Hash,
    from_id: model_v1::RevisionIdentifier,
    to_sig: Hash,
    to_id: model_v1::RevisionIdentifier,
    tx: &mpsc::Sender<Result<RevisionDiffResponse, Status>>,
) -> Result<(), Status> {
    let (from_state, to_state) = tokio::try_join!(
        load_state(repository, from_sig),
        load_state(repository, to_sig),
    )?;

    // Compared before the header goes out so a failure aborts the call rather
    // than truncating a stream that has already started. Streaming the content
    // changes alone would claim no pin moved, which the consumer cannot
    // distinguish from a pin that genuinely did not move.
    let (from_pins, to_pins) = tokio::try_join!(
        link_pins(repository, &from_state),
        link_pins(repository, &to_state),
    )?;
    let pin_changes = link::link_branch_changes(&from_pins, &to_pins);

    // Header first, before opening the producer's sender so a failure in
    // the producer setup surfaces before any header is emitted.
    let header = thin_client_v1::RevisionDiffHeader {
        identifier_from: Some(from_id),
        signature_from: from_sig.into(),
        identifier_to: Some(to_id),
        signature_to: to_sig.into(),
        identifier_base: None,
        signature_base: None,
    };
    send_header(tx, header).await?;

    // Emitted ahead of the walk so a consumer sees a link before its contents.
    let mut partitions = PartitionTable::new(repository.id);
    if announce_partitions(
        &mut partitions,
        link::touched_link_repositories(&from_pins, &to_pins),
        tx,
    )
    .await
    .is_err()
    {
        return Ok(());
    }
    if send_link_pin_changes(&mut partitions, &pin_changes, tx)
        .await
        .is_err()
    {
        return Ok(());
    }

    // End-to-end streaming: bounded channel between the diff producer and
    // an adaptor loop that forwards each NodeChange onto the gRPC wire
    // sender.
    let (producer_tx, mut producer_rx) = mpsc::channel::<
        Result<lore_revision::change::NodeChange, lore_revision::diff::DiffError>,
    >(256);
    let repo_clone = repository.clone();
    let from_sig_clone = from_sig;
    let to_sig_clone = to_sig;
    let producer = lore_spawn!(async move {
        diff_revision_paths(repo_clone, from_state, to_state, None, producer_tx).await
    });
    while let Some(item) = producer_rx.recv().await {
        let change = item
            .filter_slow_down()?
            .filter_cancelled()?
            .map_err(|err| {
                warn!(
                    {REPOSITORY_ID} = %repository.id,
                    from = %from_sig_clone,
                    to = %to_sig_clone,
                    ?err,
                    "Failed to calculate 2-way revision diff",
                );
                warn_error_to_status(&err, |e| Status::internal(e.to_string()))
            })?;
        let Ok(index) = partitions
            .resolve_or_announce(change.content_repository_id(), tx)
            .await
        else {
            return Ok(());
        };
        let payload = Payload::Change(node_change_to_diff_change(&change, index).await);
        match send_payload(tx, payload).await {
            SendOutcome::Sent => {}
            SendOutcome::ReceiverDropped => return Ok(()),
        }
    }

    // Surface any error from the producer task itself.
    let produced = match producer.await {
        Ok(produced) => produced,
        Err(join_err) => {
            warn!(
                {REPOSITORY_ID} = %repository.id,
                ?join_err,
                "2-way revision diff producer task panicked",
            );
            return Err(Status::internal("revision diff producer task failed"));
        }
    };

    match produced.filter_slow_down()?.filter_cancelled()? {
        Ok(()) => Ok(()),
        Err(err) => {
            warn!(
                {REPOSITORY_ID} = %repository.id,
                from = %from_sig,
                to = %to_sig,
                ?err,
                "2-way revision diff producer returned error",
            );
            Err(warn_error_to_status(&err, |e| {
                Status::internal(e.to_string())
            }))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_three_way(
    repository: &Arc<RepositoryContext>,
    from_sig: Hash,
    from_id: model_v1::RevisionIdentifier,
    from_branch: BranchId,
    to_sig: Hash,
    to_id: model_v1::RevisionIdentifier,
    to_branch: BranchId,
    autoresolve: bool,
    config: RevisionDiffConfig,
    tx: &mpsc::Sender<Result<RevisionDiffResponse, Status>>,
) -> Result<(), Status> {
    // Resolve the common-ancestor base up front so we can emit the header
    // (which carries `_base`) before any DiffItem is produced. This lets
    // the handler stream items directly from the producer onto the wire —
    // no handler-side buffering, no second copy of the diff.
    //
    // The producer itself (branch::diff3 → revision::diff3) still buffers
    // internally because the 3-way merge step needs both intermediate
    // sets present (see `docs/specs/streaming-revision-diff.md`
    // "Limitations"). We can't change that here, but we can keep the
    // *handler* a pure passthrough.
    let (base, merges) = branch::resolve_diff3_base_and_merges(
        repository.clone(),
        from_branch,
        from_sig,
        to_branch,
        to_sig,
    )
    .await
    .filter_slow_down()?
    .filter_cancelled()?
    .map_err(|err| {
        warn!(
            {REPOSITORY_ID} = %repository.id,
            from_branch = %from_branch,
            to_branch = %to_branch,
            ?err,
            "Failed to resolve 3-way base revision",
        );
        if err.is_divergent() {
            Status::failed_precondition(err.to_string())
        } else if err.is_invalid_arguments() {
            Status::invalid_argument(err.to_string())
        } else if err.is_max_history_search_depth() {
            Status::resource_exhausted(err.to_string())
        } else {
            warn_error_to_status(&err, |e| Status::internal(e.to_string()))
        }
    })?;

    // One side is an ancestor of the other, for example through a merge's
    // second parent, which the branch checks in `stream_diff` do not see.
    // The 3-way walk only reports target changes at paths the source changed,
    // so it would drop them here; the 2-way diff is the correct answer.
    if base == from_sig || base == to_sig {
        debug!(
            {REPOSITORY_ID} = %repository.id,
            %base,
            "RevisionDiff: base is one side → 2-way",
        );
        return run_two_way(repository, from_sig, from_id, to_sig, to_id, tx).await;
    }

    // Spawned before the link comparison so the walk runs concurrently with it. It is stopped
    // through the request's cancellation rather than aborted, so no store read is cut off part way.
    let (producer_tx, producer_rx) = mpsc::channel::<Result<DiffItem, BranchError>>(256);
    let repo_clone = repository.clone();
    let producer = lore_spawn!(async move {
        Box::pin(branch::diff3_with_base(
            repo_clone,
            base,
            merges,
            from_sig,
            to_sig,
            None,
            false,
            autoresolve,
            Some(config.source_cap),
            config.history_walk_concurrency,
            // The display diff reports every changed path individually.
            None,
            LinkSettlement::Display,
            producer_tx,
        ))
        .await
    });

    let forwarded = async {
        let (base_id, (touched_links, branch_changes)) = tokio::try_join!(
            identifier_for_signature(repository, base),
            three_way_links(repository, base, from_sig, to_sig),
        )?;
        let header = thin_client_v1::RevisionDiffHeader {
            identifier_from: Some(from_id),
            signature_from: from_sig.into(),
            identifier_to: Some(to_id),
            signature_to: to_sig.into(),
            identifier_base: Some(base_id),
            signature_base: Some(base.into()),
        };
        send_header(tx, header).await?;

        let mut partitions = PartitionTable::new(repository.id);
        if announce_partitions(&mut partitions, touched_links, tx)
            .await
            .is_err()
            || send_link_branch_settlement(&mut partitions, &branch_changes, tx)
                .await
                .is_err()
        {
            return Ok(Forwarded::ClientGone);
        }

        let conflicted: HashSet<&str> = branch_changes
            .conflicts
            .iter()
            .map(|(source, _)| source.link_path.as_str())
            .collect();
        // The producer emits nothing until it has walked both sides, so only request cancellation
        // signals a client disconnect during that time.
        let mut produced = pin!(until_request_cancelled(ReceiverStream::new(producer_rx)));
        while let Some(item) = produced.next().await {
            let item = item.filter_cancelled()?.map_err(|err| {
                warn!(
                    {REPOSITORY_ID} = %repository.id,
                    from_branch = %from_branch,
                    to_branch = %to_branch,
                    ?err,
                    "Failed to calculate 3-way revision diff",
                );
                map_branch_error_to_status(err)
            })?;
            let payload = match item {
                // The link's conflict, sent above, stands for it.
                DiffItem::Change(change)
                    if change.to.is_link() && conflicted.contains(change.path().as_str()) =>
                {
                    continue;
                }
                DiffItem::Change(change) => {
                    let Some(payload) = change_payload(&mut partitions, &change, tx).await else {
                        return Ok(Forwarded::ClientGone);
                    };
                    payload
                }
                DiffItem::Resolved(pair) => {
                    let Some(payload) = change_payload(&mut partitions, &pair.1, tx).await else {
                        return Ok(Forwarded::ClientGone);
                    };
                    payload
                }
                DiffItem::Conflict(pair) => {
                    let Ok(index_from) = partitions
                        .resolve_or_announce(pair.0.content_repository_id(), tx)
                        .await
                    else {
                        return Ok(Forwarded::ClientGone);
                    };
                    let Ok(index_to) = partitions
                        .resolve_or_announce(pair.1.content_repository_id(), tx)
                        .await
                    else {
                        return Ok(Forwarded::ClientGone);
                    };
                    Payload::Conflict(diff_conflict_from_pair(&pair, index_from, index_to).await)
                }
                // Only a diff carrying folders, which this one's `LinkSettlement::Display` isn't,
                // yields one.
                DiffItem::CarriedFolder(_) => continue,
            };
            match send_payload(tx, payload).await {
                SendOutcome::Sent => {}
                SendOutcome::ReceiverDropped => return Ok(Forwarded::ClientGone),
            }
        }
        // A stream that ended on cancellation leaves the producer walking.
        check_request_cancelled()?;
        Ok(Forwarded::Exhausted)
    }
    .await;

    if !matches!(forwarded, Ok(Forwarded::Exhausted)) {
        // The producer may still be walking. Cancelled before the final status is sent, as a
        // client that has stopped reading can hold that send. The status goes out before the
        // join, so the client isn't kept waiting for the producer's next cancellation check.
        if let Some(cancellation) = request_cancellation() {
            cancellation.cancel();
        }
        if let Err(status) = forwarded {
            let _ = tx.send(Err(status)).await;
        }
        // Its answer has no reader any more.
        let _ = producer.await;
        return Ok(());
    }

    let produced = producer.await;

    // Surface any error from the producer task itself. The summary is
    // unused on the wire — the header already carries `base`, `source`,
    // `target`.
    match produced {
        Ok(Ok(_summary)) => Ok(()),
        Ok(Err(err)) if err.is_cancelled() => Err(Status::cancelled(err.to_string())),
        Ok(Err(err)) => {
            warn!(
                {REPOSITORY_ID} = %repository.id,
                from_branch = %from_branch,
                to_branch = %to_branch,
                ?err,
                "3-way revision diff producer returned error",
            );
            Err(map_branch_error_to_status(err))
        }
        Err(join_err) => {
            warn!(
                {REPOSITORY_ID} = %repository.id,
                ?join_err,
                "3-way revision diff producer task panicked",
            );
            Err(Status::internal("revision diff producer task failed"))
        }
    }
}

/// Why the 3-way handler stopped forwarding its producer's items without an error.
enum Forwarded {
    /// The producer's channel is exhausted.
    Exhausted,
    /// The client is gone, so nothing more can be sent.
    ClientGone,
}

/// Map a `BranchError` from the 3-way diff producer to a gRPC `Status`.
/// `Oversized` surfaces as `resource_exhausted` so clients can
/// distinguish "diff too large" from generic internal failures — the
/// typed variant lets us avoid string-matching the inner `StateError`
/// across crate boundaries.
fn map_branch_error_to_status(err: BranchError) -> Status {
    if err.is_slow_down() || err.is_oversized() || err.is_max_history_search_depth() {
        Status::resource_exhausted(err.to_string())
    } else if err.is_divergent() {
        Status::failed_precondition(err.to_string())
    } else {
        warn_error_to_status(&err, |e| Status::internal(e.to_string()))
    }
}

/// Repositories of the links either side changed from `base`, read from the
/// host's link registries alone so every caller gets the same set, and the
/// links either side moves only its branch from `base`, settled.
async fn three_way_links(
    repository: &Arc<RepositoryContext>,
    base: Hash,
    from_sig: Hash,
    to_sig: Hash,
) -> Result<(Vec<RepositoryId>, link::LinkBranchSettlement), Status> {
    let (base_state, from_state, to_state) = tokio::try_join!(
        load_state(repository, base),
        load_state(repository, from_sig),
        load_state(repository, to_sig),
    )?;
    let (base_pins, from_pins, to_pins) = tokio::try_join!(
        link_pins(repository, &base_state),
        link_pins(repository, &from_state),
        link_pins(repository, &to_state),
    )?;
    let touched = link::touched_link_repositories(&base_pins, &from_pins)
        .chain(link::touched_link_repositories(&base_pins, &to_pins))
        .collect();
    let settlement = link::settle_link_branch_changes(&base_pins, &from_pins, &to_pins);
    Ok((touched, settlement))
}

/// Sends a change for each of `pin_changes`, its partition announced first where it is new.
async fn send_link_pin_changes(
    partitions: &mut PartitionTable,
    pin_changes: &[link::LinkPinChange],
    tx: &mpsc::Sender<Result<RevisionDiffResponse, Status>>,
) -> Result<(), SendOutcome> {
    for pin_change in pin_changes {
        send_in_partition(partitions, pin_change.link_repository, tx, |index| {
            Payload::Change(link_pin_change_to_diff_change(pin_change, index))
        })
        .await?;
    }
    Ok(())
}

/// [`send_link_pin_changes`] for the moves `settlement` leaves standing, and a conflict for each
/// it finds in conflict.
async fn send_link_branch_settlement(
    partitions: &mut PartitionTable,
    settlement: &link::LinkBranchSettlement,
    tx: &mpsc::Sender<Result<RevisionDiffResponse, Status>>,
) -> Result<(), SendOutcome> {
    send_link_pin_changes(partitions, &settlement.stands, tx).await?;
    for (source, target) in &settlement.conflicts {
        send_in_partition(partitions, source.link_repository, tx, |index| {
            Payload::Conflict(thin_client_v1::DiffConflict {
                change_from: Some(link_pin_change_to_diff_change(source, index)),
                change_to: Some(link_pin_change_to_diff_change(target, index)),
            })
        })
        .await?;
    }
    Ok(())
}

/// Sends the payload `payload` makes of the index of `link_repository`'s partition, announced
/// first where it is new.
async fn send_in_partition(
    partitions: &mut PartitionTable,
    link_repository: RepositoryId,
    tx: &mpsc::Sender<Result<RevisionDiffResponse, Status>>,
    payload: impl FnOnce(u32) -> Payload,
) -> Result<(), SendOutcome> {
    let index = partitions.resolve_or_announce(link_repository, tx).await?;
    match send_payload(tx, payload(index)).await {
        SendOutcome::Sent => Ok(()),
        SendOutcome::ReceiverDropped => Err(SendOutcome::ReceiverDropped),
    }
}

async fn announce_partitions(
    partitions: &mut PartitionTable,
    link_repositories: impl IntoIterator<Item = RepositoryId>,
    tx: &mpsc::Sender<Result<RevisionDiffResponse, Status>>,
) -> Result<(), SendOutcome> {
    for link_repository in link_repositories {
        partitions.resolve_or_announce(link_repository, tx).await?;
    }
    Ok(())
}

async fn link_pins(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
) -> Result<Vec<link::LinkAtPath>, Status> {
    link::link_pins_by_path(state, repository.clone())
        .await
        .filter_slow_down()?
        .map_err(|err| {
            warn!(
                {REPOSITORY_ID} = %repository.id,
                {REVISION} = %state.revision(),
                ?err,
                "Failed to list link pins",
            );
            Status::internal(err.to_string())
        })
}

async fn load_state(
    repository: &Arc<RepositoryContext>,
    signature: Hash,
) -> Result<Arc<State>, Status> {
    State::deserialize(repository.clone(), signature)
        .await
        .filter_slow_down()?
        .map_err(|err| state_status(repository, signature, err))
}

fn state_status(
    repository: &Arc<RepositoryContext>,
    signature: Hash,
    err: lore_revision::state::StateError,
) -> Status {
    if err.is_slow_down() {
        return Status::resource_exhausted(err.to_string());
    }
    if err.is_not_found() {
        Status::not_found(format!("Revision {signature} not found"))
    } else {
        warn!(
            {REPOSITORY_ID} = %repository.id, {REVISION} = %signature, ?err,
            "Failed to deserialize revision state",
        );
        warn_error_to_status(&err, |e| Status::internal(e.to_string()))
    }
}

async fn send_header(
    tx: &mpsc::Sender<Result<RevisionDiffResponse, Status>>,
    header: thin_client_v1::RevisionDiffHeader,
) -> Result<(), Status> {
    if tx
        .send(Ok(RevisionDiffResponse {
            payload: Some(Payload::Header(header)),
        }))
        .await
        .is_err()
    {
        warn!("RevisionDiff receiver dropped before header — client cancelled or disconnected");
    }
    Ok(())
}

/// Outcome of attempting to forward one payload to the gRPC wire sender.
///
/// `ReceiverDropped` is **not** a server-side failure: it means the gRPC
/// client cancelled the stream or disconnected, the wire-side receiver is
/// gone, and `tonic` cannot deliver any further messages (including a
/// `Status::cancelled`) to that peer.
#[lore_macro::test_pub]
#[derive(Debug)]
enum SendOutcome {
    Sent,
    ReceiverDropped,
}

/// Send a single non-header payload to the wire sender. On
/// receiver-drop, logs a `warn!` line (cancellation is rare and useful
/// to surface in operator logs) and returns `ReceiverDropped`.
async fn send_payload(
    tx: &mpsc::Sender<Result<RevisionDiffResponse, Status>>,
    payload: Payload,
) -> SendOutcome {
    if tx
        .send(Ok(RevisionDiffResponse {
            payload: Some(payload),
        }))
        .await
        .is_err()
    {
        warn!("RevisionDiff receiver dropped mid-stream — client cancelled or disconnected");
        return SendOutcome::ReceiverDropped;
    }
    SendOutcome::Sent
}

/// The payload of `change`, its partition announced on `tx` first where it is new, or `None`
/// where the receiver is gone.
async fn change_payload(
    partitions: &mut PartitionTable,
    change: &NodeChange,
    tx: &mpsc::Sender<Result<RevisionDiffResponse, Status>>,
) -> Option<Payload> {
    let index = partitions
        .resolve_or_announce(change.content_repository_id(), tx)
        .await
        .ok()?;
    Some(Payload::Change(
        node_change_to_diff_change(change, index).await,
    ))
}

impl PartitionTable {
    /// Resolve `partition` to its index, sending a `DiffPartition` on
    /// first sighting (before the index is returned, so the announcement
    /// always precedes the change that references it). `Err` only when
    /// the receiver is gone.
    #[lore_macro::test_pub]
    async fn resolve_or_announce(
        &mut self,
        partition: RepositoryId,
        tx: &mpsc::Sender<Result<RevisionDiffResponse, Status>>,
    ) -> Result<u32, SendOutcome> {
        let (index, announcement) = self.resolve(partition);
        if let Some(announcement) = announcement
            && let SendOutcome::ReceiverDropped =
                send_payload(tx, Payload::Partition(announcement)).await
        {
            return Err(SendOutcome::ReceiverDropped);
        }
        Ok(index)
    }
}
