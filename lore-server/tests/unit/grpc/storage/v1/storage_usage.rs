// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The `StorageUsage` reports of `lore.storage.v1` streaming calls: one usage window per call.

use std::sync::Arc;
use std::time::Duration;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Context;
use lore_proto::lore::storage::v1 as storage_v1;
use lore_proto::lore::storage::v1::storage_service_client::StorageServiceClient;
use lore_proto::lore::storage::v1::storage_service_server::StorageServiceServer;
use lore_revision::fragment::generate_random;
use lore_server::authnz::repository_authorizer::AllowAllRepositoryAuthorizer;
use lore_server::grpc::storage_service::LoreStorageService;
use lore_server::hooks::HookContext;
use lore_server::hooks::HookDispatcher;
use lore_server::hooks::context::*;
use lore_transport::grpc::PARTITION_ID_KEY;
use rand::random;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::Request;
use tonic::metadata::BinaryMetadataValue;
use tonic::transport::Channel;
use tonic::transport::Endpoint;

use crate::store::test_support::GatedGetStore;
use crate::store::test_support::test_store_create;
use crate::util::hook_recorder::next_context;
use crate::util::hook_recorder::usage_recording_dispatcher;

/// Serves `lore.storage.v1` over the test stores with `hook_dispatcher`, and returns a client
/// connected to it that names itself `lore-test/1.0`.
async fn client_of(hook_dispatcher: Arc<HookDispatcher>) -> StorageServiceClient<Channel> {
    let (immutable_store, mutable_store, _execution) =
        test_store_create().await.expect("Failed to create stores");
    client_over(hook_dispatcher, immutable_store, mutable_store).await
}

/// Serves `lore.storage.v1` over `immutable_store` and `mutable_store` with `hook_dispatcher`, and
/// returns a client connected to it that names itself `lore-test/1.0`.
async fn client_over(
    hook_dispatcher: Arc<HookDispatcher>,
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
) -> StorageServiceClient<Channel> {
    let service = LoreStorageService::new(
        immutable_store.clone(),
        immutable_store,
        mutable_store,
        Arc::new(AllowAllRepositoryAuthorizer),
    )
    .with_hook_dispatcher(hook_dispatcher);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a local port");
    let address = listener.local_addr().expect("a bound address");
    lore_base::lore_spawn!(async move {
        tonic::transport::Server::builder()
            .add_service(StorageServiceServer::new(service))
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
    });
    let channel = Endpoint::from_shared(format!("http://{address}"))
        .expect("an endpoint")
        .user_agent("lore-test/1.0")
        .expect("a user agent")
        .connect()
        .await
        .expect("connect to the local server");
    StorageServiceClient::new(channel)
}

fn streaming_request<T: Send + 'static>(
    repository: Context,
    items: Vec<T>,
) -> Request<tokio_stream::Iter<std::vec::IntoIter<T>>> {
    let mut request = Request::new(tokio_stream::iter(items));
    request.metadata_mut().insert_bin(
        PARTITION_ID_KEY,
        BinaryMetadataValue::from_bytes(repository.data()),
    );
    request
}

/// Reads every item of a response stream, so the call has ended once it returns.
async fn drain<T>(response: tonic::Response<tonic::Streaming<T>>) -> Vec<T> {
    let mut stream = response.into_inner();
    let mut items = Vec::new();
    while let Some(item) = stream.message().await.expect("the stream reads") {
        items.push(item);
    }
    items
}

async fn report(contexts: &mut UnboundedReceiver<HookContext>) -> HookContext {
    next_context(contexts).await
}

#[tokio::test]
async fn each_streaming_call_reports_its_successful_operations() {
    let (_store, _mutable, execution) = test_store_create().await.expect("Failed to create stores");
    LORE_CONTEXT
        .scope(execution, async move {
            let (dispatcher, mut contexts) = usage_recording_dispatcher(Duration::from_secs(3600));
            let mut client = client_of(dispatcher).await;
            let repository = random::<Context>();
            let (fragment, address, payload) = generate_random();

            drain(
                client
                    .put(streaming_request(
                        repository,
                        vec![storage_v1::PutRequest {
                            address: Some(address.into()),
                            fragment: Some(fragment.into()),
                            payload: Some(payload.clone()),
                        }],
                    ))
                    .await
                    .expect("the put call opens"),
            )
            .await;
            let put = report(&mut contexts).await;

            let (_, absent, _) = generate_random();
            drain(
                client
                    .get(streaming_request(
                        repository,
                        vec![address.into(), absent.into()],
                    ))
                    .await
                    .expect("the get call opens"),
            )
            .await;
            let get = report(&mut contexts).await;

            drain(
                client
                    .copy(streaming_request(
                        repository,
                        vec![storage_v1::CopyRequest {
                            source_repository_id: repository.data().to_vec().into(),
                            source_address: Some(address.into()),
                            target_context: random::<Context>().data().to_vec().into(),
                        }],
                    ))
                    .await
                    .expect("the copy call opens"),
            )
            .await;
            let copy = report(&mut contexts).await;

            let payload_len = payload.len().to_string();
            let content = fragment.size_content.to_string();
            for ctx in [&put, &get, &copy] {
                assert_eq!(
                    ctx.get_metadata(METADATA_STORAGE_PROTOCOL),
                    Some(STORAGE_PROTOCOL_GRPC)
                );
                assert!(
                    ctx.user_agent()
                        .is_some_and(|agent| agent.starts_with("lore-test/1.0")),
                    "{:?}",
                    ctx.user_agent()
                );
            }
            assert_eq!(put.get_metadata(METADATA_PUT_COUNT), Some("1"));
            assert_eq!(
                put.get_metadata(METADATA_PUT_PAYLOAD_BYTES),
                Some(payload_len.as_str())
            );
            assert_eq!(
                put.get_metadata(METADATA_PUT_LEAF_CONTENT_BYTES),
                Some(content.as_str())
            );
            assert_eq!(put.get_metadata(METADATA_LEAF_PUT_COUNT), Some("1"));
            assert_eq!(put.get_metadata(METADATA_GET_COUNT), Some("0"));
            // The absent fragment's get fails and counts nothing.
            assert_eq!(get.get_metadata(METADATA_GET_COUNT), Some("1"));
            assert_eq!(
                get.get_metadata(METADATA_GET_PAYLOAD_BYTES),
                Some(payload_len.as_str())
            );
            assert_eq!(
                get.get_metadata(METADATA_GET_LEAF_CONTENT_BYTES),
                Some(content.as_str())
            );
            assert_eq!(copy.get_metadata(METADATA_COPY_COUNT), Some("1"));
            assert_eq!(copy.get_metadata(METADATA_PUT_COUNT), Some("0"));
        })
        .await;
}

#[tokio::test]
async fn resolved_puts_and_gets_count_as_puts_and_gets() {
    let (_store, _mutable, execution) = test_store_create().await.expect("Failed to create stores");
    LORE_CONTEXT
        .scope(execution, async move {
            let (dispatcher, mut contexts) = usage_recording_dispatcher(Duration::from_secs(3600));
            let mut client = client_of(dispatcher).await;
            let repository = random::<Context>();
            let (fragment, address, payload) = generate_random();
            let key = random::<lore_base::types::Hash>();

            let published = drain(
                client
                    .put_resolved(streaming_request(
                        repository,
                        vec![storage_v1::PutResolvedRequest {
                            request_id: 1,
                            key: key.data().to_vec().into(),
                            address: Some(address.into()),
                            fragment: Some(fragment.into()),
                            payload: payload.clone(),
                        }],
                    ))
                    .await
                    .expect("the put_resolved call opens"),
            )
            .await;
            assert_eq!(published[0].status, None, "{published:?}");
            let put = report(&mut contexts).await;

            let resolved = drain(
                client
                    .get_resolved(streaming_request(
                        repository,
                        vec![storage_v1::GetResolvedRequest {
                            request_id: 1,
                            key: Some(
                                lore_base::types::Address {
                                    hash: key,
                                    context: address.context,
                                }
                                .into(),
                            ),
                            flags: 0,
                        }],
                    ))
                    .await
                    .expect("the get_resolved call opens"),
            )
            .await;
            assert_eq!(resolved[0].status, None, "{resolved:?}");
            let get = report(&mut contexts).await;

            let payload_len = payload.len().to_string();
            assert_eq!(put.get_metadata(METADATA_PUT_COUNT), Some("1"));
            assert_eq!(put.get_metadata(METADATA_LEAF_PUT_COUNT), Some("1"));
            assert_eq!(
                put.get_metadata(METADATA_PUT_PAYLOAD_BYTES),
                Some(payload_len.as_str())
            );
            assert_eq!(get.get_metadata(METADATA_GET_COUNT), Some("1"));
            assert_eq!(
                get.get_metadata(METADATA_GET_PAYLOAD_BYTES),
                Some(payload_len.as_str())
            );
        })
        .await;
}

#[tokio::test]
async fn a_call_reports_each_interval_until_its_last_response_after_its_requests_end() {
    let (store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");
    LORE_CONTEXT
        .scope(execution, async move {
            let (dispatcher, mut contexts) = usage_recording_dispatcher(Duration::from_millis(200));
            let (fast_fragment, fast, fast_payload) = generate_random();
            let (held_fragment, held, held_payload) = generate_random();
            let gated = GatedGetStore::new(store, [held.hash]);
            let mut client = client_over(dispatcher, gated.clone(), mutable_store).await;
            let repository = random::<Context>();
            drain(
                client
                    .put(streaming_request(
                        repository,
                        [
                            (fast_fragment, fast, fast_payload),
                            (held_fragment, held, held_payload),
                        ]
                        .into_iter()
                        .map(|(fragment, address, payload)| storage_v1::PutRequest {
                            address: Some(address.into()),
                            fragment: Some(fragment.into()),
                            payload: Some(payload),
                        })
                        .collect(),
                    ))
                    .await
                    .expect("the put call opens"),
            )
            .await;
            let put = report(&mut contexts).await;
            assert_eq!(put.get_metadata(METADATA_PUT_COUNT), Some("2"));

            // The request stream ends with both gets sent; the held one is still running.
            let mut responses = client
                .get(streaming_request(
                    repository,
                    vec![fast.into(), held.into()],
                ))
                .await
                .expect("the get call opens")
                .into_inner();
            responses
                .message()
                .await
                .expect("the stream reads")
                .expect("the fast get answers");
            gated.wait_for_in_flight(|held| *held == 1).await;

            let periodic = report(&mut contexts).await;
            gated.open();
            while responses
                .message()
                .await
                .expect("the stream reads")
                .is_some()
            {}
            let last = report(&mut contexts).await;

            assert_eq!(periodic.get_metadata(METADATA_GET_COUNT), Some("1"));
            assert_eq!(last.get_metadata(METADATA_GET_COUNT), Some("1"));
        })
        .await;
}
