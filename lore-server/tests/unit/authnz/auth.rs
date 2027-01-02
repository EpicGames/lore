// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

mod auth_endpoint {
    use lore_server::authnz::auth::auth_endpoint;
    use lore_server::settings::AuthServiceClientSettings;

    fn endpoint(url: &str) -> tonic::transport::Endpoint {
        auth_endpoint(
            url,
            "lore auth service",
            &AuthServiceClientSettings::DEFAULT,
        )
        .expect("endpoint")
    }

    /// A configured `ucs-auth://` URL is dialed over TLS.
    #[test]
    fn ucs_auth_scheme_dials_https() {
        let endpoint = endpoint("ucs-auth://auth.example.com:8444");
        assert_eq!(endpoint.uri().scheme_str(), Some("https"));
        assert_eq!(
            endpoint.uri().authority().map(|a| a.as_str()),
            Some("auth.example.com:8444")
        );
    }

    #[test]
    fn https_auth_url_is_unchanged() {
        let endpoint = endpoint("https://auth.example.com:8444");
        assert_eq!(endpoint.uri().scheme_str(), Some("https"));
    }

    #[test]
    fn loopback_http_stays_plaintext() {
        let endpoint = endpoint("http://127.0.0.1:41339");
        assert_eq!(endpoint.uri().scheme_str(), Some("http"));
    }
}

mod auth_service_channel {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use futures::StreamExt;
    use lore_proto::lore::user::v1::RepositoryListRequest;
    use lore_proto::lore::user::v1::RepositoryListResponse;
    use lore_proto::lore::user::v1::RepositoryRegisterRequest;
    use lore_proto::lore::user::v1::RepositoryRegisterResponse;
    use lore_proto::lore::user::v1::RepositoryRenameRequest;
    use lore_proto::lore::user::v1::RepositoryRenameResponse;
    use lore_proto::lore::user::v1::RepositoryUnregisterRequest;
    use lore_proto::lore::user::v1::RepositoryUnregisterResponse;
    use lore_proto::lore::user::v1::repository_registry_service_server::RepositoryRegistryService;
    use lore_proto::lore::user::v1::repository_registry_service_server::RepositoryRegistryServiceServer;
    use lore_server::authnz::auth::repository_registry_client;
    use tokio::net::TcpListener;
    use tokio::net::TcpSocket;
    use tokio::sync::oneshot;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::Code;
    use tonic::Status;
    use tonic::transport::Channel;

    use crate::util::test_support::auth_channel;

    /// A registry that counts the registrations it answers.
    #[derive(Default)]
    struct Registry {
        registers: AtomicUsize,
    }

    #[tonic::async_trait]
    impl RepositoryRegistryService for Registry {
        type RepositoryListStream = tokio_stream::Empty<Result<RepositoryListResponse, Status>>;

        async fn repository_list(
            &self,
            _request: tonic::Request<RepositoryListRequest>,
        ) -> Result<tonic::Response<Self::RepositoryListStream>, Status> {
            Err(Status::unimplemented("not under test"))
        }

        async fn repository_register(
            &self,
            _request: tonic::Request<RepositoryRegisterRequest>,
        ) -> Result<tonic::Response<RepositoryRegisterResponse>, Status> {
            self.registers.fetch_add(1, Ordering::Relaxed);
            Ok(tonic::Response::new(RepositoryRegisterResponse::default()))
        }

        async fn repository_unregister(
            &self,
            _request: tonic::Request<RepositoryUnregisterRequest>,
        ) -> Result<tonic::Response<RepositoryUnregisterResponse>, Status> {
            Err(Status::unimplemented("not under test"))
        }

        async fn repository_rename(
            &self,
            _request: tonic::Request<RepositoryRenameRequest>,
        ) -> Result<tonic::Response<RepositoryRenameResponse>, Status> {
            Err(Status::unimplemented("not under test"))
        }
    }

    /// A registry serving on `listener`, with the count of connections it
    /// accepted. Sending on the returned sender stops it, and the returned
    /// receiver answers once it has stopped.
    fn serve(
        listener: std::net::TcpListener,
    ) -> (
        Arc<Registry>,
        Arc<AtomicUsize>,
        oneshot::Sender<()>,
        oneshot::Receiver<()>,
    ) {
        let registry = Arc::new(Registry::default());
        let accepted = Arc::new(AtomicUsize::new(0));
        let counted = accepted.clone();
        listener.set_nonblocking(true).unwrap();
        let (stop, stopping) = oneshot::channel::<()>();
        let (stopped_tx, stopped) = oneshot::channel();
        let service = registry.clone();
        lore_base::lore_spawn!(async move {
            let listener = TcpListener::from_std(listener).unwrap();
            let incoming = TcpListenerStream::new(listener).inspect(move |_| {
                counted.fetch_add(1, Ordering::Relaxed);
            });
            let _ = tonic::transport::Server::builder()
                .add_service(RepositoryRegistryServiceServer::from_arc(service))
                .serve_with_incoming_shutdown(incoming, async {
                    let _ = stopping.await;
                })
                .await;
            let _ = stopped_tx.send(());
        });
        (registry, accepted, stop, stopped)
    }

    fn channel(listener: &std::net::TcpListener) -> Channel {
        auth_channel(&format!("http://{}", listener.local_addr().unwrap()))
    }

    async fn register(channel: &Channel) -> Result<(), Status> {
        repository_registry_client(channel.clone())
            .repository_register(RepositoryRegisterRequest::default())
            .await
            .map(drop)
    }

    #[tokio::test]
    async fn calls_on_a_channel_and_its_clones_share_one_connection() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let channel = channel(&listener);
        let (registry, accepted, _stop, _stopped) = serve(listener);

        for _ in 0..3 {
            register(&channel.clone())
                .await
                .expect("the registry answers");
        }

        assert_eq!(registry.registers.load(Ordering::Relaxed), 3);
        assert_eq!(accepted.load(Ordering::Relaxed), 1);
    }

    /// A dial that fails fails its call as a service that can't be reached,
    /// and the next call dials again.
    #[tokio::test]
    async fn a_failed_dial_is_retried_by_the_next_call() {
        // The socket holds its port from the start and listens only after the first call. Until
        // then Linux and Windows refuse a dial, and macOS leaves it to its connect timeout.
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let address = socket.local_addr().unwrap();
        let channel = auth_channel(&format!("http://{address}"));

        let err = register(&channel)
            .await
            .expect_err("nothing listens at the address");
        assert_eq!(err.code(), Code::Unavailable, "{err:?}");

        let (registry, _accepted, _stop, _stopped) =
            serve(socket.listen(1).unwrap().into_std().unwrap());
        register(&channel)
            .await
            .expect("the next call dials again and reaches the registry");
        assert_eq!(registry.registers.load(Ordering::Relaxed), 1);
    }

    /// A channel whose connection the server closed dials a new one rather
    /// than failing every later call.
    #[tokio::test]
    async fn a_closed_connection_is_redialed() {
        // A duplicate of the listening socket keeps the port bound once the
        // first registry stops, so the second listens on it with no gap.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let held = listener.try_clone().unwrap();
        let channel = channel(&listener);
        let (_first, _accepted, stop, stopped) = serve(listener);
        register(&channel)
            .await
            .expect("the first registry answers");
        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), stopped)
            .await
            .expect("the first registry stops within 5 seconds")
            .unwrap();

        let (second, accepted, _stop, _stopped) = serve(held);
        // A call sent before the client has read the close goes out on the
        // old connection and fails, so the redial is awaited, not assumed.
        tokio::time::timeout(Duration::from_secs(5), async {
            while register(&channel).await.is_err() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a call reaches the second registry within 5 seconds");

        assert_eq!(second.registers.load(Ordering::Relaxed), 1);
        assert_eq!(accepted.load(Ordering::Relaxed), 1);
    }
}
