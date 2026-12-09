// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use lore_base::types::RepositoryId;
use lore_proto::lore::user::v1::User;
use lore_proto::lore::user::v1::UserFindRequest;
use lore_proto::lore::user::v1::UserFindResponse;
use lore_proto::lore::user::v1::UserGetRequest;
use lore_proto::lore::user::v1::UserGetResponse;
use lore_proto::lore::user::v1::user_find_request::Query;
use lore_proto::lore::user::v1::user_service_server::UserService as Service;
use lore_proto::lore::user::v1::user_service_server::UserServiceServer;
use lore_transport::auth::user_service_v1::UserServiceV1;
use lore_transport::error::ProtocolError;
use lore_transport::traits::UserService;
use tokio::sync::Notify;
use tonic::service::Routes;

/// `(id, display_name, username)`. Two users share the display name Sam.
const USERS: [(&str, &str, &str); 4] = [
    ("u-ann", "Ann Lee", "ann"),
    ("u-nameless", "", "nameless"),
    ("u-sam1", "Sam", "sam1"),
    ("u-sam2", "Sam", "sam2"),
];

fn users(matches: impl Fn(&(&str, &str, &str)) -> bool) -> Vec<User> {
    USERS
        .iter()
        .filter(|user| matches(user))
        .map(|(id, display_name, username)| User {
            id: id.to_string(),
            display_name: display_name.to_string(),
            username: username.to_string(),
            email: None,
        })
        .collect()
}

struct Directory {
    finds: AtomicUsize,
    gets: AtomicUsize,
    first_get: FirstGet,
}

/// What the first user lookup does.
enum FirstGet {
    Answer,
    /// Answers `UNAVAILABLE`.
    Unavailable,
    /// Notifies the proxy it came through to cut its connection, and never answers.
    Cut(Arc<Notify>),
}

#[tonic::async_trait]
impl Service for Directory {
    async fn user_get(
        &self,
        request: tonic::Request<UserGetRequest>,
    ) -> Result<tonic::Response<UserGetResponse>, tonic::Status> {
        if self.gets.fetch_add(1, Ordering::AcqRel) == 0 {
            match &self.first_get {
                FirstGet::Answer => {}
                FirstGet::Unavailable => return Err(tonic::Status::unavailable("unavailable")),
                FirstGet::Cut(cut) => {
                    cut.notify_one();
                    std::future::pending::<()>().await;
                }
            }
        }
        let request = request.into_inner();
        assert_eq!(request.partition.len(), 16, "the repository id bytes");
        let user = users(|(id, _, _)| request.id.iter().any(|wanted| wanted == id));
        Ok(tonic::Response::new(UserGetResponse { user }))
    }

    async fn user_find(
        &self,
        request: tonic::Request<UserFindRequest>,
    ) -> Result<tonic::Response<UserFindResponse>, tonic::Status> {
        self.finds.fetch_add(1, Ordering::AcqRel);
        let user = match request.into_inner().query {
            Some(Query::Username(name)) => users(|(_, _, username)| *username == name),
            Some(Query::DisplayName(name)) => users(|(_, display_name, _)| *display_name == name),
            None => Vec::new(),
        };
        Ok(tonic::Response::new(UserFindResponse { user }))
    }
}

async fn serve() -> (String, Arc<Directory>) {
    let (address, directory, _) = serve_answering(FirstGet::Answer).await;
    (format!("http://{address}"), directory)
}

/// A directory whose first user lookup does as `first_get` says, with the number of connections
/// it has accepted.
async fn serve_answering(first_get: FirstGet) -> (SocketAddr, Arc<Directory>, Arc<AtomicUsize>) {
    let directory = Arc::new(Directory {
        finds: AtomicUsize::new(0),
        gets: AtomicUsize::new(0),
        first_get,
    });
    let (address, connections) = crate::grpc::serve_counting_connections(Routes::new(
        UserServiceServer::from_arc(directory.clone()),
    ))
    .await;
    (address, directory, connections)
}

async fn names_of(url: &str) -> Result<Vec<String>, ProtocolError> {
    Ok(UserServiceV1
        .get_user_info(
            url,
            "token",
            RepositoryId::default(),
            &["u-ann".to_string()],
            "corr",
        )
        .await?
        .into_iter()
        .map(|user| user.user_name)
        .collect())
}

/// Calls to one URL, made at once or one after another, share one connection, and another URL has
/// a connection of its own.
#[tokio::test]
async fn calls_to_one_url_share_a_connection() {
    let (address, _, connections) = serve_answering(FirstGet::Answer).await;
    let url = format!("http://{address}");
    let other_url = format!("{url}/");
    let at_once = futures::future::join_all((0..4).map(|_| names_of(&url))).await;
    for answer in at_once {
        assert_eq!(answer.unwrap(), ["Ann Lee"]);
    }
    for url in [&url, &other_url, &other_url] {
        assert_eq!(names_of(url).await.unwrap(), ["Ann Lee"]);
    }
    assert_eq!(connections.load(Ordering::Acquire), 2);
}

/// A call whose connection is cut before it is answered is made once more, on a new connection.
/// An answer of `UNAVAILABLE` from the service is the call's answer.
#[tokio::test]
async fn only_a_call_whose_connection_is_cut_is_made_again() {
    let cut = Arc::new(Notify::new());
    let (backend, directory, connections) = serve_answering(FirstGet::Cut(cut.clone())).await;
    let url = format!("http://{}", crate::grpc::cutting_proxy(backend, cut).await);
    assert_eq!(names_of(&url).await.unwrap(), ["Ann Lee"]);
    assert_eq!(directory.gets.load(Ordering::Acquire), 2);
    assert_eq!(connections.load(Ordering::Acquire), 2);

    let (address, directory, connections) = serve_answering(FirstGet::Unavailable).await;
    let answered = names_of(&format!("http://{address}")).await;
    assert!(answered.is_err_and(|err| err.is_disconnected()));
    assert_eq!(directory.gets.load(Ordering::Acquire), 1);
    assert_eq!(connections.load(Ordering::Acquire), 1);
}

#[tokio::test]
async fn user_get_reads_the_display_name_or_the_login_name() {
    let (url, _) = serve().await;
    let users = UserServiceV1
        .get_user_info(
            &url,
            "token",
            RepositoryId::default(),
            &[
                "u-ann".to_string(),
                "u-nameless".to_string(),
                "u-gone".to_string(),
            ],
            "corr",
        )
        .await
        .unwrap();
    let names: Vec<_> = users.iter().map(|u| (&*u.user_id, &*u.user_name)).collect();
    assert_eq!(names, [("u-ann", "Ann Lee"), ("u-nameless", "nameless")]);
}

async fn id_of(url: &str, name: &str) -> Option<String> {
    UserServiceV1
        .get_user_id(url, "token", RepositoryId::default(), name, "corr")
        .await
        .unwrap()
        .map(|u| u.user_id)
}

#[tokio::test]
async fn a_username_resolves_in_one_find() {
    let (url, directory) = serve().await;
    assert_eq!(id_of(&url, "ann").await.as_deref(), Some("u-ann"));
    assert_eq!(directory.finds.load(Ordering::Acquire), 1);
}

#[tokio::test]
async fn a_display_name_resolves_after_a_second_find() {
    let (url, directory) = serve().await;
    assert_eq!(id_of(&url, "Ann Lee").await.as_deref(), Some("u-ann"));
    assert_eq!(directory.finds.load(Ordering::Acquire), 2);
}

#[tokio::test]
async fn a_shared_display_name_and_an_unknown_name_resolve_to_none() {
    let (url, _) = serve().await;
    assert_eq!(id_of(&url, "Sam").await, None);
    assert_eq!(id_of(&url, "nobody").await, None);
}
