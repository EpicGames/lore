// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use lore_base::error::Disconnected;
use lore_base::error::NotFound;
use lore_base::error::SlowDown;
use lore_revision::auth::userinfo::*;
use lore_revision::lore::RepositoryId;
use lore_transport::ProtocolError;
use lore_transport::ResolvedUser;
use lore_transport::UserService;
use parking_lot::Mutex;

#[test]
fn strip_pulls_current_user_out_and_preserves_other_order() {
    let ids = vec![
        "other-a".to_string(),
        "self-id".to_string(),
        "other-b".to_string(),
    ];
    let (has_current, remaining) = strip_current_user(ids, "self-id");
    assert!(has_current);
    assert_eq!(
        remaining,
        vec!["other-a".to_string(), "other-b".to_string()]
    );
}

#[test]
fn strip_reports_absent_current_user() {
    let ids = vec!["other-a".to_string(), "other-b".to_string()];
    let (has_current, remaining) = strip_current_user(ids, "self-id");
    assert!(!has_current);
    assert_eq!(
        remaining,
        vec!["other-a".to_string(), "other-b".to_string()]
    );
}

#[test]
fn strip_with_only_current_user_leaves_remaining_empty() {
    let ids = vec!["self-id".to_string()];
    let (has_current, remaining) = strip_current_user(ids, "self-id");
    assert!(has_current);
    assert!(
        remaining.is_empty(),
        "current-only list yields empty remaining; got {remaining:?}"
    );
}

#[tokio::test]
async fn supplied_token_describes_only_the_identity_the_call_acts_as() {
    use std::sync::Arc;

    use lore_base::runtime::LORE_CONTEXT;
    use lore_revision::interface::ExecutionContext;
    use lore_revision::interface::LoreGlobalArgs;
    use lore_revision::relay::EventDispatcher;

    /// `{"iss":"lore","sub":"alice","name":"Alice Example","preferred_username":"alice.e","exp":2000000000,"aud":["example.com"]}`
    const ALICE_TOKEN: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJsb3JlIiwic3ViIjoiYWxpY2UiLCJuYW1lIjoiQWxpY2UgRXhhbXBsZSIsInByZWZlcnJlZF91c2VybmFtZSI6ImFsaWNlLmUiLCJleHAiOjIwMDAwMDAwMDAsImF1ZCI6WyJleGFtcGxlLmNvbSJdfQ.signature";

    // `identity` is what `LoreGlobalArgs::validate` derives from the token.
    let globals = LoreGlobalArgs {
        identity: "alice".into(),
        identity_token: ALICE_TOKEN.into(),
        ..Default::default()
    };
    let execution = Arc::new(ExecutionContext::new_client(
        globals,
        EventDispatcher::no_dispatch(),
    ));

    // An empty auth URL keeps the token store out of this: a lookup there
    // fails before it reads anything, so whatever comes back can only have
    // come from the supplied token.
    let resolved = LORE_CONTEXT
        .scope(execution, async {
            resolve_local_user_info("", &["alice".to_string(), "bob".to_string()]).await
        })
        .await;

    assert_eq!(resolved.len(), 2);
    assert_eq!(resolved[0].id, "alice");
    assert_eq!(resolved[0].name, "Alice Example");
    assert_eq!(
        resolved[0]
            .local_user_info
            .as_ref()
            .map(|info| info.token.as_str()),
        Some(ALICE_TOKEN),
        "the identity the call acts as is described by the supplied token"
    );
    assert_eq!(
        resolved[0].refresh_expires, None,
        "a supplied token is never refreshed"
    );
    assert_eq!(resolved[1].id, "bob");
    assert!(
        resolved[1].local_user_info.is_none(),
        "another user must not be described by this call's token"
    );
}

#[test]
fn strip_removes_every_occurrence_of_current_user() {
    // The fast path emits one event for the current user; the remote
    // call must not see any self-id so it cannot emit a duplicate.
    let ids = vec![
        "self-id".to_string(),
        "other".to_string(),
        "self-id".to_string(),
    ];
    let (has_current, remaining) = strip_current_user(ids, "self-id");
    assert!(has_current);
    assert_eq!(
        remaining,
        vec!["other".to_string()],
        "every occurrence of the current user must be stripped"
    );
}

const PAST: u64 = 1;
const FUTURE: u64 = i64::MAX as u64;

fn identity(expires: u64, refresh_expires: Option<u64>) -> ResolvedIdentity {
    ResolvedIdentity {
        id: "alice".to_string(),
        name: "Alice".to_string(),
        local_user_info: Some(lore_credential::UserInfo {
            expires,
            ..Default::default()
        }),
        refresh_expires,
    }
}

#[test]
fn session_with_unexpired_token_is_valid() {
    assert!(identity(FUTURE, None).session_valid());
    assert!(identity(FUTURE, Some(PAST)).session_valid());
}

#[test]
fn session_with_expired_token_is_valid_while_refresh_token_is() {
    assert!(identity(PAST, Some(FUTURE)).session_valid());
}

#[test]
fn session_with_expired_token_and_refresh_token_without_deadline_is_valid() {
    assert!(identity(PAST, Some(0)).session_valid());
}

#[test]
fn session_with_expired_token_and_expired_refresh_token_is_expired() {
    assert!(!identity(PAST, Some(PAST)).session_valid());
}

#[test]
fn session_with_expired_token_and_no_refresh_token_is_expired() {
    assert!(!identity(PAST, None).session_valid());
}

#[test]
fn session_without_token_is_expired() {
    let resolved = ResolvedIdentity {
        local_user_info: None,
        ..identity(FUTURE, Some(FUTURE))
    };
    assert!(!resolved.session_valid());
}

#[test]
fn session_valid_uses_receipt_and_iat_under_clock_drift() {
    let now = lore_credential::now_ms();
    // Client clock 2 hours ahead: exp is in the past locally, but 1-hour lifetime was just stored.
    let ahead = ResolvedIdentity {
        id: "alice".to_string(),
        name: "Alice".to_string(),
        local_user_info: Some(lore_credential::UserInfo {
            issued_at: Some(now - 7_200_000),
            expires: now - 3_600_000,
            received_at: Some(now - 60_000),
            lifetime_ms: Some(3_600_000),
            ..Default::default()
        }),
        refresh_expires: None,
    };
    assert!(ahead.session_valid());

    // Client clock 2 hours behind: exp is in the future locally, but 1-hour lifetime has elapsed.
    let behind = ResolvedIdentity {
        id: "alice".to_string(),
        name: "Alice".to_string(),
        local_user_info: Some(lore_credential::UserInfo {
            issued_at: Some(now + 3_600_000),
            expires: now + 7_200_000,
            received_at: Some(now - 3_660_000),
            lifetime_ms: Some(3_600_000),
            ..Default::default()
        }),
        refresh_expires: None,
    };
    assert!(!behind.session_valid());
}

/// `{"iss":"lore","sub":"alice","name":"Alice","exp":2000000000,"aud":["example.com"]}`
const ALICE_TOKEN: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJsb3JlIiwic3ViIjoiYWxpY2UiLCJuYW1lIjoiQWxpY2UiLCJleHAiOjIwMDAwMDAwMDAsImF1ZCI6WyJleGFtcGxlLmNvbSJdfQ.signature";

fn alice_access_token_event(
    with_token: bool,
    with_claims: bool,
) -> Result<LoreAuthIdentityEventData, UserInfoError> {
    access_token_event(
        "https://auth.example.com".to_string(),
        lore_revision::lore::RepositoryId::default(),
        "alice".to_string(),
        ALICE_TOKEN.to_string(),
        with_token,
        with_claims,
    )
}

#[test]
fn access_token_event_carries_the_token_and_the_claims_only_as_asked() {
    let alice_claims = serde_json::json!({
        "iss": "lore",
        "sub": "alice",
        "name": "Alice",
        "exp": 2000000000,
        "aud": ["example.com"],
    });
    for (with_token, with_claims) in [(false, false), (true, false), (false, true), (true, true)] {
        let event = alice_access_token_event(with_token, with_claims).expect("the token decodes");

        let expected_token = if with_token { ALICE_TOKEN } else { "" };
        assert_eq!(
            event.token.as_str(),
            expected_token,
            "with_token {with_token}"
        );
        if with_claims {
            let claims: serde_json::Value =
                serde_json::from_str(event.claims.as_str()).expect("the claims are JSON");
            assert_eq!(claims, alice_claims);
        } else {
            assert!(event.claims.is_empty(), "with_claims {with_claims}");
        }
        assert_eq!(event.expires, 2_000_000_000_000);
    }
}

#[test]
fn access_token_event_with_claims_of_a_token_that_is_not_a_jwt_fails() {
    let event = access_token_event(
        String::new(),
        lore_revision::lore::RepositoryId::default(),
        "alice".to_string(),
        "not-a-jwt".to_string(),
        true,
        true,
    );

    assert!(event.is_err_and(|err| err.is_not_supported()));
}

/// The JSON form of an event keeps the types `lore.h` declares, from which
/// TypeScript types are generated, so `claims` is a string even though it
/// holds JSON.
#[test]
fn access_token_event_json_holds_the_claims_as_a_string() {
    let with_claims = alice_access_token_event(false, true).expect("the token decodes");
    let without_claims = alice_access_token_event(false, false).expect("the token decodes");

    let json = serde_json::to_value(&with_claims).expect("the event serializes");
    let claims = json["claims"].as_str().expect("the claims are a string");
    let claims: serde_json::Value = serde_json::from_str(claims).expect("the claims are JSON");
    assert_eq!(claims["sub"], "alice");
    let json = serde_json::to_value(&without_claims).expect("the event serializes");
    assert_eq!(json["claims"], "");
}

/// A user service that records the ids of each request and the most requests
/// in flight at once, and fails each request whose index is in
/// `failing_requests` with the error beside it. Each request yields a few
/// times before it answers, so requests the caller runs at once overlap.
#[derive(Default)]
struct RecordingUserService {
    requests: Mutex<Vec<Vec<String>>>,
    failing_requests: Vec<(usize, ProtocolError)>,
    cancel_on_request: Option<(usize, lore_revision::runtime::Cancellation)>,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    completed: AtomicUsize,
}

#[async_trait]
impl UserService for RecordingUserService {
    async fn get_user_info(
        &self,
        _user_url: &str,
        _authz_token: &str,
        _repository: RepositoryId,
        user_ids: &[String],
        _correlation_id: &str,
    ) -> Result<Vec<ResolvedUser>, ProtocolError> {
        let index = {
            let mut requests = self.requests.lock();
            requests.push(user_ids.to_vec());
            requests.len() - 1
        };
        let in_flight = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(in_flight, Ordering::SeqCst);
        if let Some((trigger, cancellation)) = &self.cancel_on_request
            && *trigger == index
        {
            cancellation.cancel();
        }
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        self.completed.fetch_add(1, Ordering::SeqCst);

        if let Some((_, err)) = self.failing_requests.iter().find(|(i, _)| *i == index) {
            return Err(err.clone());
        }
        Ok(user_ids
            .iter()
            .map(|id| ResolvedUser {
                user_id: id.clone(),
                user_name: format!("name-{id}"),
            })
            .collect())
    }

    async fn get_user_id(
        &self,
        _user_url: &str,
        _authz_token: &str,
        _repository: RepositoryId,
        _display_name: &str,
        _correlation_id: &str,
    ) -> Result<Option<ResolvedUser>, ProtocolError> {
        Ok(None)
    }
}

fn numbered_ids(count: usize) -> Vec<String> {
    (0..count).map(|index| format!("user-{index}")).collect()
}

async fn resolve_batched(
    service: &RecordingUserService,
    ids: &[String],
) -> (Result<(), UserInfoError>, Vec<String>) {
    let mut resolved = vec![];
    let result = resolve_user_info_batched(
        service,
        "https://users.test",
        "token",
        RepositoryId::default(),
        ids.to_vec(),
        "correlation",
        |user| {
            assert_eq!(user.user_name, format!("name-{}", user.user_id));
            resolved.push(user.user_id);
        },
    )
    .await;
    (result, resolved)
}

fn request_sizes(service: &RecordingUserService) -> Vec<usize> {
    service.requests.lock().iter().map(Vec::len).collect()
}

#[tokio::test]
async fn batched_lookup_splits_ids_into_requests_of_at_most_the_limit() {
    for (count, expected_sizes) in [
        (1, vec![1]),
        (100, vec![100]),
        (101, vec![100, 1]),
        (201, vec![100, 100, 1]),
        (250, vec![100, 100, 50]),
    ] {
        let service = RecordingUserService::default();
        let ids = numbered_ids(count);

        let (result, resolved) = resolve_batched(&service, &ids).await;

        assert!(result.is_ok(), "{count} ids: {result:?}");
        assert_eq!(request_sizes(&service), expected_sizes, "{count} ids");
        assert_eq!(resolved, ids, "{count} ids");
    }
}

#[tokio::test]
async fn batched_lookup_sends_each_id_once_in_input_order() {
    let mut ids = numbered_ids(105);
    ids.extend(numbered_ids(105).into_iter().rev());

    let service = RecordingUserService::default();
    let (result, resolved) = resolve_batched(&service, &ids).await;

    assert!(result.is_ok());
    assert_eq!(request_sizes(&service), vec![100, 5]);
    assert_eq!(resolved, numbered_ids(105));
}

#[tokio::test]
async fn batched_lookup_resolves_the_other_requests_when_one_fails() {
    let service = RecordingUserService {
        failing_requests: vec![(1, Disconnected.into())],
        ..Default::default()
    };
    let ids = numbered_ids(250);

    let (result, resolved) = resolve_batched(&service, &ids).await;

    assert!(result.is_ok(), "{result:?}");
    assert_eq!(request_sizes(&service), vec![100, 100, 50]);
    let expected: Vec<String> = ids[..100].iter().chain(&ids[200..]).cloned().collect();
    assert_eq!(resolved, expected);
}

#[tokio::test]
async fn batched_lookup_fails_when_every_request_fails() {
    let service = RecordingUserService {
        failing_requests: vec![(0, Disconnected.into()), (1, SlowDown.into())],
        ..Default::default()
    };

    let (result, resolved) = resolve_batched(&service, &numbered_ids(110)).await;

    assert!(
        matches!(result, Err(UserInfoError::Disconnected(_))),
        "{result:?}"
    );
    assert_eq!(request_sizes(&service), vec![100, 10]);
    assert!(resolved.is_empty());
}

#[tokio::test]
async fn batched_lookup_of_no_ids_sends_no_request() {
    let service = RecordingUserService::default();

    let (result, resolved) = resolve_batched(&service, &[]).await;

    assert!(result.is_ok());
    assert!(service.requests.lock().is_empty());
    assert!(resolved.is_empty());
}

#[tokio::test]
async fn batched_lookup_runs_at_most_four_requests_at_once() {
    let service = RecordingUserService::default();
    let ids = numbered_ids(600);

    let (result, resolved) = resolve_batched(&service, &ids).await;

    assert!(result.is_ok());
    assert_eq!(request_sizes(&service), vec![100; 6]);
    assert_eq!(service.max_in_flight.load(Ordering::SeqCst), 4);
    assert_eq!(resolved, ids);
}

#[tokio::test]
async fn batched_lookup_stops_admitting_batches_and_drains_on_cancellation() {
    use std::sync::Arc;

    use lore_base::runtime::LORE_CONTEXT;
    use lore_revision::interface::ExecutionContext;
    use lore_revision::interface::LoreGlobalArgs;
    use lore_revision::relay::EventDispatcher;
    use lore_revision::runtime::Cancellation;

    let cancellation = Cancellation::new();
    let execution = Arc::new(
        ExecutionContext::new_client(LoreGlobalArgs::default(), EventDispatcher::no_dispatch())
            .with_cancellation(cancellation.clone()),
    );
    let service = RecordingUserService {
        cancel_on_request: Some((0, cancellation)),
        ..Default::default()
    };
    let ids = numbered_ids(600);

    let (result, resolved) = LORE_CONTEXT
        .scope(execution, resolve_batched(&service, &ids))
        .await;

    assert!(result.is_err_and(|err| err.is_cancelled()));
    // The first four batches were pushed before the first poll triggered cancellation; no further
    // batches are admitted, and all started requests finish before returning.
    assert_eq!(request_sizes(&service), vec![100; 4]);
    assert_eq!(service.completed.load(Ordering::SeqCst), 4);
    assert_eq!(service.in_flight.load(Ordering::SeqCst), 0);
    assert_eq!(resolved, ids[..400]);
}

#[tokio::test]
async fn batched_lookup_reports_cancellation_when_all_batches_were_already_admitted() {
    use std::sync::Arc;

    use lore_base::runtime::LORE_CONTEXT;
    use lore_revision::interface::ExecutionContext;
    use lore_revision::interface::LoreGlobalArgs;
    use lore_revision::relay::EventDispatcher;
    use lore_revision::runtime::Cancellation;

    let cancellation = Cancellation::new();
    let execution = Arc::new(
        ExecutionContext::new_client(LoreGlobalArgs::default(), EventDispatcher::no_dispatch())
            .with_cancellation(cancellation.clone()),
    );
    let service = RecordingUserService {
        cancel_on_request: Some((0, cancellation)),
        ..Default::default()
    };
    let ids = numbered_ids(200);

    let (result, resolved) = LORE_CONTEXT
        .scope(execution, resolve_batched(&service, &ids))
        .await;

    assert!(result.is_err_and(|err| err.is_cancelled()));
    assert_eq!(request_sizes(&service), vec![100, 100]);
    assert_eq!(service.completed.load(Ordering::SeqCst), 2);
    assert_eq!(service.in_flight.load(Ordering::SeqCst), 0);
    assert_eq!(resolved, ids);
}

/// A user service that answers one name and one ID lookup as the test sets.
struct AnsweringUserService {
    named: Result<Option<&'static str>, ProtocolError>,
    known: Result<Vec<&'static str>, ProtocolError>,
    lookups: AtomicUsize,
}

fn resolved(user_id: &str) -> ResolvedUser {
    ResolvedUser {
        user_id: user_id.to_string(),
        user_name: format!("name-{user_id}"),
    }
}

#[async_trait]
impl UserService for AnsweringUserService {
    async fn get_user_info(
        &self,
        _user_url: &str,
        _authz_token: &str,
        _repository: RepositoryId,
        _user_ids: &[String],
        _correlation_id: &str,
    ) -> Result<Vec<ResolvedUser>, ProtocolError> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        let known = self.known.clone()?;
        Ok(known.into_iter().map(resolved).collect())
    }

    async fn get_user_id(
        &self,
        _user_url: &str,
        _authz_token: &str,
        _repository: RepositoryId,
        _display_name: &str,
        _correlation_id: &str,
    ) -> Result<Option<ResolvedUser>, ProtocolError> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        Ok(self.named.clone()?.map(resolved))
    }
}

/// How [`find_user`] answers for the user `alice`, and the lookups it made.
async fn find_alice(
    named: Result<Option<&'static str>, ProtocolError>,
    known: Result<Vec<&'static str>, ProtocolError>,
) -> (Result<Option<String>, UserInfoError>, usize) {
    let service = AnsweringUserService {
        named,
        known,
        lookups: AtomicUsize::new(0),
    };
    let found = find_user(
        &service,
        "https://users.test",
        "token",
        RepositoryId::default(),
        "alice",
        "correlation",
    )
    .await;
    (found, service.lookups.load(Ordering::SeqCst))
}

/// A user is found by name with one lookup, and otherwise by ID with a second one. One neither
/// lookup knows is none, a lookup that finds no such resource included.
#[tokio::test]
async fn a_user_is_found_by_name_or_else_by_id() {
    for (named, known, found, lookups) in [
        (Ok(Some("u-1")), Ok(vec!["alice"]), Some("u-1"), 1),
        (Ok(None), Ok(vec!["alice"]), Some("alice"), 2),
        (Err(NotFound.into()), Ok(vec!["alice"]), Some("alice"), 2),
        (Ok(None), Ok(vec![]), None, 2),
        (Ok(None), Ok(vec!["u-1"]), None, 2),
        (Err(NotFound.into()), Err(NotFound.into()), None, 2),
    ] {
        let case = format!("{named:?}, {known:?}");
        let (answer, made) = find_alice(named, known).await;
        assert_eq!(answer.expect(&case).as_deref(), found, "{case}");
        assert_eq!(made, lookups, "{case}");
    }
}

/// A lookup that fails fails the search with its error. One by name that fails isn't followed by
/// one by ID, which could find another user, whose ID is that name.
#[tokio::test]
async fn a_failed_user_lookup_fails_the_search() {
    let (by_name, made) = find_alice(Err(Disconnected.into()), Ok(vec!["alice"])).await;
    assert!(
        matches!(by_name, Err(UserInfoError::Disconnected(_))),
        "{by_name:?}"
    );
    assert_eq!(made, 1);
    let (by_id, _) = find_alice(Ok(None), Err(SlowDown.into())).await;
    assert!(
        matches!(by_id, Err(UserInfoError::SlowDown(_))),
        "{by_id:?}"
    );
}
