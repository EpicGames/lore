// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
mod branch_scope;
mod causal_lock;
mod environment;
mod failed_reads;
mod forwarded_lock_service;
mod forwarded_repository;
mod forwarded_requests;
mod forwarded_revision;
mod handlers;
mod lock_service;
mod notification_service;
mod push_protected;
mod repository;
mod repository_metadata;
mod revision;
mod server;
mod stalled_notification;
mod storage;
mod storage_service;
mod thinclient;
mod tower;

use std::str::FromStr;
use std::sync::Arc;

use bytes::Bytes;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_revision::branch::BranchError;
use lore_revision::diff::DiffError;
use lore_revision::find::FindError;
use lore_revision::immutable::ImmutableError;
use lore_revision::lore::RepositoryId;
use lore_revision::metadata::MetadataError;
use lore_revision::metadata::branch::BranchMetadataError;
use lore_revision::metadata::repository::RepositoryMetadataError;
use lore_revision::repository::RepositoryError;
use lore_revision::state::StateError;
use lore_revision::state::allow_all_repositories;
use lore_server::auth::jwt::AuthorizationToken;
use lore_server::auth::jwt::ResourcePermission;
use lore_server::authnz::repository_authorizer::Action;
use lore_server::authnz::repository_authorizer::RawToken;
use lore_server::authnz::repository_authorizer::RepositoryAuthorizer;
use lore_server::authnz::repository_authorizer::VerifiedToken;
use lore_server::grpc::*;
use lore_storage::StoreError;
use tonic::Code;
use tonic::Extensions;
use tonic::Status;

mod link_read {
    use std::collections::HashSet;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    use async_trait::async_trait;
    use lore_server::authnz::repository_authorizer::AllowAllRepositoryAuthorizer;
    use lore_server::authnz::resource_grants_authorizer::ResourceGrantsAuthorizer;

    use super::*;

    fn repository(hex: &str) -> RepositoryId {
        Context::from_str(hex).unwrap().into()
    }

    const GRANTED: &str = "0194b726b34e72b0b45550b88a967076";
    const UNGRANTED: &str = "f6ca55437aa34198ba0f0fdc33154d51";

    /// Answers in memory from a fixed partition set, and records if the
    /// async path is ever entered. `answers: false` models an authorizer
    /// that needs I/O for every question.
    struct Recording {
        answers: bool,
        granted: HashSet<RepositoryId>,
        async_entered: Arc<AtomicBool>,
    }

    #[async_trait]
    impl RepositoryAuthorizer for Recording {
        async fn check_repository_access(
            &self,
            _token: Option<&VerifiedToken<'_>>,
            _repository_id: RepositoryId,
            _action: Action,
        ) -> Result<(), Status> {
            self.async_entered.store(true, Ordering::SeqCst);
            Ok(())
        }

        fn check_repository_access_sync(
            &self,
            _token: Option<&VerifiedToken<'_>>,
            repository_id: RepositoryId,
            action: Action,
        ) -> Option<Result<(), Status>> {
            assert_eq!(action, Action::Read, "a link read asks read");
            self.answers.then(|| {
                if self.granted.contains(&repository_id) {
                    Ok(())
                } else {
                    Err(Status::permission_denied("not granted"))
                }
            })
        }
    }

    fn extensions_with_token(claims: AuthorizationToken) -> Extensions {
        let mut extensions = Extensions::new();
        extensions.insert(claims);
        extensions.insert(RawToken("raw.jwt".to_string()));
        extensions
    }

    /// The closure never enters the authorizer's async path: it takes
    /// the synchronous verdict as-is.
    #[test]
    fn answers_from_the_sync_verdict_without_entering_the_async_path() {
        let async_entered = Arc::new(AtomicBool::new(false));
        let authorizer: Arc<dyn RepositoryAuthorizer> = Arc::new(Recording {
            answers: true,
            granted: [repository(GRANTED)].into(),
            async_entered: async_entered.clone(),
        });
        let can_read =
            link_read_authorizer(&authorizer, &extensions_with_token(Default::default()));
        assert!(can_read(repository(GRANTED)));
        assert!(!can_read(repository(UNGRANTED)));
        assert!(!async_entered.load(Ordering::SeqCst));
    }

    /// An authorizer that cannot answer without I/O denies the link read;
    /// the async path — which would permit here — is not consulted.
    #[test]
    fn denies_when_the_authorizer_cannot_answer_synchronously() {
        let async_entered = Arc::new(AtomicBool::new(false));
        let authorizer: Arc<dyn RepositoryAuthorizer> = Arc::new(Recording {
            answers: false,
            granted: [repository(GRANTED)].into(),
            async_entered: async_entered.clone(),
        });
        let can_read =
            link_read_authorizer(&authorizer, &extensions_with_token(Default::default()));
        assert!(!can_read(repository(GRANTED)));
        assert!(!async_entered.load(Ordering::SeqCst));
    }

    /// No verifier configured: no token in the extensions, and the
    /// allow-all authorizer selected alongside lets every link through.
    #[test]
    fn no_token_under_allow_all_reads_every_partition() {
        let authorizer: Arc<dyn RepositoryAuthorizer> = Arc::new(AllowAllRepositoryAuthorizer);
        let can_read = link_read_authorizer(&authorizer, &Extensions::new());
        assert!(can_read(repository(GRANTED)));
        assert!(can_read(repository(UNGRANTED)));
    }

    /// Tier 2 end to end: the verified token's claim decides, per
    /// partition, with no network.
    #[test]
    fn resource_grants_answers_from_the_verified_token() {
        let authorizer: Arc<dyn RepositoryAuthorizer> = Arc::new(ResourceGrantsAuthorizer::new(
            "resources".to_string(),
            "resource_id".to_string(),
            None,
            "urc-{id}".to_string(),
            "urc-*".to_string(),
        ));
        let claims = AuthorizationToken {
            resources: Some(vec![ResourcePermission {
                resource_id: format!("urc-{}", repository(GRANTED)),
                permission: vec![],
            }]),
            ..Default::default()
        };
        let can_read = link_read_authorizer(&authorizer, &extensions_with_token(claims));
        assert!(can_read(repository(GRANTED)));
        assert!(!can_read(repository(UNGRANTED)));

        // Any entry naming the partition grants the link read, whatever it lists.
        let write_only = AuthorizationToken {
            resources: Some(vec![ResourcePermission {
                resource_id: format!("urc-{}", repository(GRANTED)),
                permission: vec!["write".to_string()],
            }]),
            ..Default::default()
        };
        let can_read = link_read_authorizer(&authorizer, &extensions_with_token(write_only));
        assert!(can_read(repository(GRANTED)));

        // A verifier is configured but this request carries no token:
        // nothing is granted.
        let can_read = link_read_authorizer(&authorizer, &Extensions::new());
        assert!(!can_read(repository(GRANTED)));
    }
}

#[test]
fn revision_signature_reads_a_whole_signature() {
    let hash = Hash::hash_buffer(&[1, 2, 3]);
    let read = revision_signature(Bytes::from(hash)).expect("a whole signature is read");
    assert_eq!(read, hash);
}

// Not a partial signature but an unset one, which the callers already answer
// for as a revision that does not exist.
#[test]
fn revision_signature_reads_an_absent_signature_as_zero() {
    let read = revision_signature(Bytes::new()).expect("an unset signature is read");
    assert!(read.is_zero());
}

// Both directions of wrong: a prefix of a hash, and a hash with anything
// trailing it.
#[test]
fn revision_signature_refuses_a_signature_that_is_not_whole() {
    let hash = Hash::hash_buffer(&[1, 2, 3]);
    for length in [1, 8, size_of::<Hash>() - 1, size_of::<Hash>() + 1] {
        let mut signature = Vec::from(Bytes::from(hash));
        signature.resize(length, 0);

        let status = revision_signature(Bytes::from(signature))
            .expect_err("a signature that is not whole is refused");
        assert_eq!(
            status.code(),
            tonic::Code::FailedPrecondition,
            "a {length} byte signature was not refused as a failed precondition",
        );
        assert!(
            status.message().contains("partial revision hash signature"),
            "the refusal does not say what was wrong: {}",
            status.message(),
        );
    }
}

#[test]
fn get_authorization_extracts_auth() {
    let mut extensions = Extensions::new();
    let test_authz_token = AuthorizationToken::default();
    extensions.insert(test_authz_token.clone());

    let authz_data = get_authorization(&extensions).ok().unwrap();
    assert_eq!(authz_data, test_authz_token);
}

/// Asserts that `check` answers that the caller may not through the authorizer `refusing` builds
/// from a denial, and fails with `failure`'s code through the one it builds from `failure`.
async fn assert_a_denial_answers_no_and_a_failure_errs(
    refusing: fn(Status) -> Arc<dyn RepositoryAuthorizer>,
    failure: Status,
    check: impl AsyncFn(&Arc<dyn RepositoryAuthorizer>) -> Result<bool, Status>,
) {
    let code = failure.code();
    for (refusal, outcome) in [
        (Status::permission_denied("denied"), Ok(false)),
        (failure, Err(code)),
    ] {
        let result = check(&refusing(refusal))
            .await
            .map_err(|status| status.code());
        assert_eq!(result, outcome);
    }
}

/// An authorizer that refuses every per-action check with `refusal`.
fn refusing_checks(refusal: Status) -> Arc<dyn RepositoryAuthorizer> {
    Arc::new(crate::authnz::repository_authorizer::RefusingAuthorizer(
        refusal,
    ))
}

/// An authorizer that refuses the enumeration of a caller's grants with `refusal` and permits every
/// per-action check, so a check that asked per action would answer that the caller may.
fn refusing_enumeration(refusal: Status) -> Arc<dyn RepositoryAuthorizer> {
    Arc::new(crate::authnz::repository_authorizer::RefusingEnumeration(
        refusal,
    ))
}

mod may_administer {
    use std::collections::HashSet;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use lore_server::authnz::repository_authorizer::Grants;

    use super::*;

    /// Grants a fixed action set and records the questions asked of it.
    /// `enumerates: false` models an authorizer that answers only
    /// per-action questions.
    pub(super) struct Recording {
        enumerates: bool,
        actions: HashSet<String>,
        pub(super) asked: Mutex<Vec<String>>,
        pub(super) enumerated: Mutex<usize>,
    }

    impl Recording {
        pub(super) fn new(enumerates: bool, actions: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                enumerates,
                actions: actions.iter().map(ToString::to_string).collect(),
                asked: Mutex::new(Vec::new()),
                enumerated: Mutex::new(0),
            })
        }
    }

    #[async_trait]
    impl RepositoryAuthorizer for Recording {
        async fn check_repository_access(
            &self,
            _token: Option<&VerifiedToken<'_>>,
            _repository_id: RepositoryId,
            action: Action,
        ) -> Result<(), Status> {
            self.asked.lock().unwrap().push(action.to_string());
            if self.actions.contains(action.as_str()) {
                Ok(())
            } else {
                Err(Status::permission_denied("not granted"))
            }
        }

        async fn granted_actions(
            &self,
            _token: Option<&VerifiedToken<'_>>,
            _repository_id: RepositoryId,
        ) -> Result<Option<Grants>, Status> {
            if !self.enumerates {
                return Ok(None);
            }
            *self.enumerated.lock().unwrap() += 1;
            Ok(Some(Grants::Actions(self.actions.clone())))
        }
    }

    pub(super) fn extensions_with_token() -> Extensions {
        let mut extensions = Extensions::new();
        extensions.insert(AuthorizationToken::default());
        extensions.insert(RawToken("raw.jwt".to_string()));
        extensions
    }

    /// An enumerating authorizer answers `owner` and `admin` from one
    /// enumeration, with no per-action question.
    #[tokio::test]
    async fn one_enumeration_answers_owner_and_admin() {
        for (actions, permitted) in [(&["admin"][..], true), (&["write"][..], false)] {
            let recording = Recording::new(true, actions);
            let authorizer: Arc<dyn RepositoryAuthorizer> = recording.clone();
            assert_eq!(
                may_administer_repository(
                    &authorizer,
                    &extensions_with_token(),
                    RepositoryId::default(),
                    "alice",
                    "mallory",
                )
                .await
                .unwrap(),
                permitted,
                "{actions:?}"
            );
            assert_eq!(*recording.enumerated.lock().unwrap(), 1);
            assert!(recording.asked.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn a_non_enumerating_authorizer_is_asked_per_action() {
        let recording = Recording::new(false, &["admin"]);
        let authorizer: Arc<dyn RepositoryAuthorizer> = recording.clone();
        assert!(
            may_administer_repository(
                &authorizer,
                &extensions_with_token(),
                RepositoryId::default(),
                "alice",
                "mallory",
            )
            .await
            .unwrap()
        );
        assert_eq!(
            *recording.asked.lock().unwrap(),
            ["owner".to_string(), "admin".to_string()]
        );
    }

    /// The creator needs `write`, answered from the same one enumeration.
    #[tokio::test]
    async fn the_creator_needs_write() {
        for (actions, permitted) in [(&["write"][..], true), (&["read"][..], false)] {
            let recording = Recording::new(true, actions);
            let authorizer: Arc<dyn RepositoryAuthorizer> = recording.clone();
            assert_eq!(
                may_administer_repository(
                    &authorizer,
                    &extensions_with_token(),
                    RepositoryId::default(),
                    "alice",
                    "alice",
                )
                .await
                .unwrap(),
                permitted,
                "{actions:?}"
            );
            assert!(recording.asked.lock().unwrap().is_empty());
            assert_eq!(*recording.enumerated.lock().unwrap(), 1);
        }
    }

    /// A non-enumerating authorizer is asked `owner`, `admin` and then
    /// `write`, and `write` permits only the recorded creator.
    #[tokio::test]
    async fn a_non_enumerating_authorizer_decides_the_creator_path_per_action() {
        for (user, permitted) in [("alice", true), ("mallory", false)] {
            let recording = Recording::new(false, &["write"]);
            let authorizer: Arc<dyn RepositoryAuthorizer> = recording.clone();
            assert_eq!(
                may_administer_repository(
                    &authorizer,
                    &extensions_with_token(),
                    RepositoryId::default(),
                    "alice",
                    user,
                )
                .await
                .unwrap(),
                permitted,
                "{user}"
            );
            assert_eq!(
                *recording.asked.lock().unwrap(),
                [
                    "owner".to_string(),
                    "admin".to_string(),
                    "write".to_string()
                ]
            );
        }
    }

    /// The grants the partition-access layer already enumerated answer, so
    /// the authorizer is not asked again.
    #[tokio::test]
    async fn the_layers_grants_answer_without_another_enumeration() {
        let recording = Recording::new(true, &[]);
        let authorizer: Arc<dyn RepositoryAuthorizer> = recording.clone();
        let mut extensions = extensions_with_token();
        extensions.insert(
            lore_server::authnz::repository_authorizer::PartitionGrants {
                repository_id: RepositoryId::default(),
                grants: Grants::Actions(["admin".to_string()].into()),
            },
        );
        assert!(
            may_administer_repository(
                &authorizer,
                &extensions,
                RepositoryId::default(),
                "alice",
                "mallory",
            )
            .await
            .unwrap()
        );
        assert_eq!(*recording.enumerated.lock().unwrap(), 0);
        assert!(recording.asked.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_layers_grants_answer_set_protected() {
        let (immutable_store, mutable_store, _execution) =
            crate::store::test_support::test_store_create()
                .await
                .expect("Failed to create stores");
        let recording = Recording::new(false, &[]);
        let authorizer: Arc<dyn RepositoryAuthorizer> = recording.clone();
        let mut extensions = extensions_with_token();
        extensions.insert(
            lore_server::authnz::repository_authorizer::PartitionGrants {
                repository_id: RepositoryId::default(),
                grants: Grants::Actions(["set-protected".to_string()].into()),
            },
        );
        let repository = Arc::new(
            lore_revision::repository::RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                RepositoryId::default(),
                allow_all_repositories(),
            ),
        );
        require_branch_protection_administration(&authorizer, &extensions, repository, "mallory")
            .await
            .expect("set-protected permits");
        assert!(recording.asked.lock().unwrap().is_empty());
    }

    /// No verified token means no identity to compare, as on a server with
    /// no `[server.auth]` where every caller is `<unknown>` and the recorded
    /// creator is whatever the client sent: `write` alone decides.
    #[tokio::test]
    async fn without_a_token_write_alone_decides() {
        for (actions, permitted) in [(&["write"][..], true), (&["read"][..], false)] {
            let authorizer: Arc<dyn RepositoryAuthorizer> = Recording::new(true, actions);
            assert_eq!(
                may_administer_repository(
                    &authorizer,
                    &Extensions::new(),
                    RepositoryId::default(),
                    "alice",
                    "<unknown>",
                )
                .await
                .unwrap(),
                permitted,
                "{actions:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_failed_check_is_an_error_and_a_denial_is_not() {
        super::assert_a_denial_answers_no_and_a_failure_errs(
            super::refusing_checks,
            Status::resource_exhausted("rate limited"),
            async |authorizer| {
                may_administer_repository(
                    authorizer,
                    &extensions_with_token(),
                    RepositoryId::default(),
                    "alice",
                    "mallory",
                )
                .await
            },
        )
        .await;
    }

    /// An enumeration the authorizer denies denies the caller, and one it fails to make is an
    /// error, each without asking per action.
    #[tokio::test]
    async fn a_denied_or_failed_enumeration_asks_nothing_per_action() {
        super::assert_a_denial_answers_no_and_a_failure_errs(
            super::refusing_enumeration,
            Status::unavailable("down"),
            async |authorizer| {
                may_administer_repository(
                    authorizer,
                    &extensions_with_token(),
                    RepositoryId::default(),
                    "alice",
                    "mallory",
                )
                .await
            },
        )
        .await;
    }
}

mod may_act_on_behalf {
    use lore_server::authnz::repository_authorizer::Grants;
    use lore_server::authnz::repository_authorizer::PartitionGrants;
    use tonic::Request;

    use super::may_administer::Recording;
    use super::may_administer::extensions_with_token;
    use super::*;
    use crate::grpc::push_protected::TIERS;
    use crate::grpc::push_protected::Tier;
    use crate::grpc::push_protected::allow_all;

    /// The repository the tokens grant on.
    fn repository() -> RepositoryId {
        RepositoryId::from([7u8; 16])
    }

    /// A verified token of each tier carrying `conclude-on-behalf`, `owner` or `admin` permits
    /// acting for another user's lock, and one carrying `write` alone doesn't.
    #[tokio::test]
    async fn the_grant_owner_or_admin_permits_and_write_alone_does_not() {
        for tier in TIERS {
            for (actions, permitted) in [
                (&["write", "conclude-on-behalf"][..], true),
                (&["conclude-on-behalf"][..], true),
                (&["owner", "write"][..], true),
                (&["admin", "write"][..], true),
                (&["write"][..], false),
                (&["write", "push-protected", "set-protected"][..], false),
            ] {
                let request = tier.with_token(Request::new(()), repository(), actions);
                assert_eq!(
                    may_act_on_behalf(&tier.authorizer(), request.extensions(), repository())
                        .await
                        .expect("the check is made"),
                    permitted,
                    "{tier:?} {actions:?}"
                );
            }
        }
    }

    /// A grant on another repository permits nothing on this one, on the tiers whose grants name
    /// a repository.
    #[tokio::test]
    async fn a_grant_on_another_repository_does_not_permit() {
        for tier in [Tier::Resource, Tier::AuthClient] {
            let request = tier.with_token(
                Request::new(()),
                RepositoryId::from([8u8; 16]),
                &["write", "conclude-on-behalf"],
            );
            assert!(
                !may_act_on_behalf(&tier.authorizer(), request.extensions(), repository())
                    .await
                    .expect("the check is made"),
                "{tier:?}"
            );
        }
    }

    /// Without authentication every caller holds write access and no elevated action, so none
    /// acts for another user's lock: neither a caller without a token nor one whose trusted
    /// unsigned token, which carries no verified token, names every action that would permit it.
    #[tokio::test]
    async fn without_authentication_no_caller_does() {
        let mut unsigned = Extensions::new();
        unsigned.insert(AuthorizationToken {
            user_id: "alice".to_string(),
            groups: Some(
                ["owner", "admin", "conclude-on-behalf"]
                    .map(str::to_string)
                    .to_vec(),
            ),
            ..Default::default()
        });
        for extensions in [Extensions::new(), unsigned] {
            assert!(
                !may_act_on_behalf(&allow_all(), &extensions, repository())
                    .await
                    .expect("the check is made")
            );
        }
    }

    /// The grants the partition-access layer enumerated answer without a question to the
    /// authorizer, and one enumeration answers otherwise.
    #[tokio::test]
    async fn one_enumeration_at_most_answers() {
        for (actions, permitted) in [
            (&["conclude-on-behalf"][..], true),
            (&["admin"][..], true),
            (&["write"][..], false),
        ] {
            let recording = Recording::new(true, actions);
            let authorizer: Arc<dyn RepositoryAuthorizer> = recording.clone();
            assert_eq!(
                may_act_on_behalf(&authorizer, &extensions_with_token(), repository())
                    .await
                    .unwrap(),
                permitted,
                "{actions:?}"
            );
            assert_eq!(*recording.enumerated.lock().unwrap(), 1);
            assert!(recording.asked.lock().unwrap().is_empty());

            let recording = Recording::new(true, &[]);
            let authorizer: Arc<dyn RepositoryAuthorizer> = recording.clone();
            let mut extensions = extensions_with_token();
            extensions.insert(PartitionGrants {
                repository_id: repository(),
                grants: Grants::Actions(actions.iter().map(ToString::to_string).collect()),
            });
            assert_eq!(
                may_act_on_behalf(&authorizer, &extensions, repository())
                    .await
                    .unwrap(),
                permitted,
                "{actions:?} from the layer's grants"
            );
            assert_eq!(*recording.enumerated.lock().unwrap(), 0);
            assert!(recording.asked.lock().unwrap().is_empty());
        }
    }

    /// An authorizer that can't enumerate is asked `owner`, `admin` and then
    /// `conclude-on-behalf`, stopping at the first it permits; the caller is permitted only
    /// when one is.
    #[tokio::test]
    async fn a_non_enumerating_authorizer_is_asked_per_action() {
        for (actions, asked, permitted) in [
            (&["owner"][..], &["owner"][..], true),
            (
                &["conclude-on-behalf"][..],
                &["owner", "admin", "conclude-on-behalf"][..],
                true,
            ),
            (
                &["write"][..],
                &["owner", "admin", "conclude-on-behalf"][..],
                false,
            ),
        ] {
            let recording = Recording::new(false, actions);
            let authorizer: Arc<dyn RepositoryAuthorizer> = recording.clone();
            assert_eq!(
                may_act_on_behalf(&authorizer, &extensions_with_token(), repository())
                    .await
                    .unwrap(),
                permitted,
                "{actions:?}"
            );
            assert_eq!(*recording.asked.lock().unwrap(), asked, "{actions:?}");
        }
    }

    /// A check the authorizer fails to make is an error, and a denial is not.
    #[tokio::test]
    async fn a_failed_check_is_an_error_and_a_denial_is_not() {
        super::assert_a_denial_answers_no_and_a_failure_errs(
            super::refusing_checks,
            Status::resource_exhausted("rate limited"),
            async |authorizer| {
                may_act_on_behalf(authorizer, &extensions_with_token(), repository()).await
            },
        )
        .await;
    }

    /// An enumeration the authorizer denies denies the caller, and one it fails to make is an
    /// error, each without asking per action.
    #[tokio::test]
    async fn a_denied_or_failed_enumeration_asks_nothing_per_action() {
        super::assert_a_denial_answers_no_and_a_failure_errs(
            super::refusing_enumeration,
            Status::unavailable("down"),
            async |authorizer| {
                may_act_on_behalf(authorizer, &extensions_with_token(), repository()).await
            },
        )
        .await;
    }
}

mod timeout_grpc_tests {
    use std::time::Duration;

    use lore_base::runtime::LORE_CONTEXT;
    use lore_revision::runtime::Cancellation;
    use lore_revision::runtime::check_cancelled;
    use lore_server::util::core_hop::with_request_cancellation;
    use lore_server::util::setup_execution;

    use super::*;

    #[tokio::test]
    async fn returns_ok_when_future_succeeds_within_timeout() {
        let fut = async { Ok::<_, Status>(42) };
        let result = timeout_grpc(Duration::from_secs(1), fut).await;
        assert_eq!(result.unwrap(), 42);
    }

    #[tokio::test]
    async fn preserves_original_error_when_future_fails_within_timeout() {
        let fut = async { Err::<i32, _>(Status::not_found("missing")) };
        let result = timeout_grpc(Duration::from_secs(1), fut).await;
        let status = result.unwrap_err();
        assert_eq!(status.code(), Code::NotFound);
        assert_eq!(status.message(), "missing");
    }

    /// A handler that runs until its call is cancelled, then fails as cancelled.
    async fn until_cancelled() -> Result<i32, Status> {
        let execution = setup_execution("test", String::default(), String::default());
        LORE_CONTEXT
            .scope(execution, async {
                loop {
                    if check_cancelled().is_err() {
                        return Err(Status::cancelled("stopped"));
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
    }

    #[tokio::test]
    async fn holds_the_handler_future_once() {
        let handler = async {
            let buffer = [0u8; 4096];
            tokio::task::yield_now().await;
            Ok::<_, Status>(buffer.len())
        };
        let handler_size = size_of_val(&handler);
        let timed = timeout_grpc(Duration::from_secs(1), handler);
        assert!(
            size_of_val(&timed) < 2 * handler_size,
            "the timeout holds {} bytes for a handler of {handler_size}",
            size_of_val(&timed)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancels_the_handler_at_the_deadline_and_reports_the_timeout() {
        let status = timeout_grpc(Duration::from_millis(10), until_cancelled())
            .await
            .expect_err("the handler stops once cancelled");
        assert_eq!(status.code(), Code::DeadlineExceeded);
        assert_eq!(status.message(), "Request handler timeout exceeded");
    }

    #[tokio::test(start_paused = true)]
    async fn a_handler_that_finishes_past_the_deadline_keeps_its_result() {
        let fut = async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            Ok::<_, Status>(42)
        };
        let value = timeout_grpc(Duration::from_millis(10), fut)
            .await
            .expect("the handler is not dropped at the deadline");
        assert_eq!(value, 42);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_cancelled_after_the_deadline_reports_the_timeout() {
        let request = Cancellation::new();
        let cancel_late = request.clone();
        let handler = async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel_late.cancel();
            Err::<i32, _>(Status::cancelled("client left"))
        };
        let status =
            with_request_cancellation(request, timeout_grpc(Duration::from_millis(10), handler))
                .await
                .expect_err("the handler fails as cancelled");
        assert_eq!(status.code(), Code::DeadlineExceeded);
        assert_eq!(status.message(), "Request handler timeout exceeded");
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_cancelled_before_the_deadline_keeps_its_own_status() {
        let request = Cancellation::new();
        let cancel_early = request.clone();
        let handler = async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            cancel_early.cancel();
            tokio::time::sleep(Duration::from_millis(15)).await;
            Err::<i32, _>(Status::cancelled("client left"))
        };
        let status =
            with_request_cancellation(request, timeout_grpc(Duration::from_millis(10), handler))
                .await
                .expect_err("the handler fails as cancelled");
        assert_eq!(status.code(), Code::Cancelled);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_the_request_cancels_the_handler_before_the_deadline() {
        let request = Cancellation::new();
        let handler = with_request_cancellation(
            request.clone(),
            timeout_grpc(Duration::from_secs(3600), until_cancelled()),
        );
        request.cancel();
        let status = handler
            .await
            .expect_err("the handler stops once its request is cancelled");
        assert_eq!(status.code(), Code::Cancelled);
        assert_eq!(status.message(), "stopped");
    }
}

mod filter_slow_down_tests {
    use lore_base::error::SlowDown;

    use super::*;

    #[test]
    fn state_ok_passes_through() {
        let result: Result<i32, StateError> = Ok(42);
        let filtered = result.filter_slow_down().unwrap();
        assert_eq!(filtered.unwrap(), 42);
    }

    #[test]
    fn state_slow_down_returns_resource_exhausted() {
        let result: Result<i32, StateError> = Err(StateError::from(SlowDown));
        let status = result.filter_slow_down().unwrap_err();
        assert_eq!(status.code(), Code::ResourceExhausted);
    }

    #[test]
    fn state_error_passes_through() {
        let result: Result<i32, StateError> = Err(StateError::internal("other error"));
        let filtered = result.filter_slow_down().unwrap();
        let underlying_error = filtered.expect_err("Should be err");
        assert!(!underlying_error.is_slow_down());
    }

    #[test]
    fn metadata_ok_passes_through() {
        let result: Result<i32, MetadataError> = Ok(42);
        let filtered = result.filter_slow_down().unwrap();
        assert_eq!(filtered.unwrap(), 42);
    }

    #[test]
    fn metadata_slow_down_returns_resource_exhausted() {
        let result: Result<i32, MetadataError> = Err(MetadataError::from(SlowDown));
        let status = result.filter_slow_down().unwrap_err();
        assert_eq!(status.code(), Code::ResourceExhausted);
    }

    #[test]
    fn metadata_error_passes_through() {
        let result: Result<i32, MetadataError> = Err(MetadataError::internal("other error"));
        let filtered = result.filter_slow_down().unwrap();
        let underlying_error = filtered.expect_err("Should be err");
        assert!(!underlying_error.is_slow_down());
    }

    #[test]
    fn store_ok_passes_through() {
        let result: Result<i32, StoreError> = Ok(42);
        let filtered = result.filter_slow_down().unwrap();
        assert_eq!(filtered.unwrap(), 42);
    }

    #[test]
    fn store_slow_down_returns_resource_exhausted() {
        let result: Result<i32, StoreError> = Err(StoreError::from(SlowDown));
        let status = result.filter_slow_down().unwrap_err();
        assert_eq!(status.code(), Code::ResourceExhausted);
    }

    #[test]
    fn store_error_passes_through() {
        let result: Result<i32, StoreError> = Err(StoreError::internal("other error"));
        let filtered = result.filter_slow_down().unwrap();
        let underlying_error = filtered.expect_err("Should be err");
        assert!(!underlying_error.is_slow_down());
    }

    #[test]
    fn branch_slow_down_returns_resource_exhausted() {
        let result: Result<i32, BranchError> = Err(BranchError::from(SlowDown));
        let status = result.filter_slow_down().unwrap_err();
        assert_eq!(status.code(), Code::ResourceExhausted);
    }

    #[test]
    fn branch_error_passes_through() {
        let result: Result<i32, BranchError> = Err(BranchError::internal("other error"));
        let filtered = result.filter_slow_down().unwrap();
        let underlying_error = filtered.expect_err("Should be err");
        assert!(!underlying_error.is_slow_down());
    }

    #[test]
    fn repository_slow_down_returns_resource_exhausted() {
        let result: Result<i32, RepositoryError> = Err(RepositoryError::from(SlowDown));
        let status = result.filter_slow_down().unwrap_err();
        assert_eq!(status.code(), Code::ResourceExhausted);
    }

    #[test]
    fn immutable_slow_down_returns_resource_exhausted() {
        let result: Result<i32, ImmutableError> = Err(ImmutableError::from(SlowDown));
        let status = result.filter_slow_down().unwrap_err();
        assert_eq!(status.code(), Code::ResourceExhausted);
    }

    #[test]
    fn branch_metadata_slow_down_returns_resource_exhausted() {
        let result: Result<i32, BranchMetadataError> = Err(BranchMetadataError::from(SlowDown));
        let status = result.filter_slow_down().unwrap_err();
        assert_eq!(status.code(), Code::ResourceExhausted);
    }

    /// `filter_slow_down`'s mapping must survive: flattening every
    /// undiscarded error into the internal arm loses it silently, because
    /// both arms still produce a `Status`.
    #[test]
    fn discarded_error_is_none_and_others_keep_their_status() {
        let absent: Result<i32, StoreError> = Err(StoreError::from(
            lore_base::error::AddressNotFound::from(lore_base::types::Address::default()),
        ));
        assert_eq!(
            none_or_status(absent, StoreError::is_address_not_found).unwrap(),
            None
        );

        let throttled: Result<i32, StoreError> = Err(StoreError::from(SlowDown));
        let status = none_or_status(throttled, StoreError::is_address_not_found)
            .expect_err("an undiscarded error must not become None");
        assert_eq!(status.code(), Code::ResourceExhausted);

        let failed: Result<i32, StoreError> = Err(StoreError::internal("store unusable"));
        let status = none_or_status(failed, StoreError::is_address_not_found)
            .expect_err("an undiscarded error must not become None");
        assert_eq!(status.code(), Code::Internal);
    }

    /// A read that stopped because its request was cancelled is no failure of the server.
    #[test]
    fn a_cancelled_read_answers_cancelled() {
        let cancelled = || Err::<i32, _>(StoreError::from(lore_base::error::Cancelled));
        let answers = [
            none_or_status(cancelled(), StoreError::is_address_not_found),
            listed_record(cancelled(), "record", 1),
            found_or_status(cancelled(), |_err| Status::not_found("absent")).map(Some),
        ];
        for answer in answers {
            let status = answer.expect_err("a cancelled read must not become None");
            assert_eq!(status.code(), Code::Cancelled);
        }
    }

    #[test]
    fn find_slow_down_returns_resource_exhausted() {
        let result: Result<i32, FindError> = Err(FindError::from(SlowDown));
        let status = result.filter_slow_down().unwrap_err();
        assert_eq!(status.code(), Code::ResourceExhausted);
    }

    #[test]
    fn find_error_passes_through() {
        let result: Result<i32, FindError> = Err(FindError::internal("no revision found"));
        let filtered = result.filter_slow_down().unwrap();
        let underlying_error = filtered.expect_err("Should be err");
        assert!(!underlying_error.is_slow_down());
    }

    #[test]
    fn diff_slow_down_returns_resource_exhausted() {
        let result: Result<i32, DiffError> = Err(DiffError::from(SlowDown));
        let status = result.filter_slow_down().unwrap_err();
        assert_eq!(status.code(), Code::ResourceExhausted);
    }

    #[test]
    fn repository_metadata_slow_down_returns_resource_exhausted() {
        let result: Result<i32, RepositoryMetadataError> =
            Err(RepositoryMetadataError::from(SlowDown));
        let status = result.filter_slow_down().unwrap_err();
        assert_eq!(status.code(), Code::ResourceExhausted);
    }
}

mod is_code_considered_server_error {
    use super::*;

    #[test]
    fn a_server_timeout_is_a_server_error() {
        assert!(is_code_considered_server_error(&Code::DeadlineExceeded));
    }

    #[test]
    fn a_client_cancel_is_not_a_server_error() {
        assert!(!is_code_considered_server_error(&Code::Cancelled));
    }
}

mod map_message_handle_error_to_status {
    use lore_server::protocol::storage::messages::MessageHandleError;

    use super::*;

    /// A rejected argument is the client's fault: it answers `InvalidArgument`
    /// with the reason, and is not counted as a server error.
    #[test]
    fn invalid_argument_answers_invalid_argument() {
        let error = MessageHandleError::InvalidArgument("bad key_type".into());

        let status = lore_server::grpc::map_message_handle_error_to_status(&error, None, None);

        assert_eq!(status.code(), Code::InvalidArgument);
        assert_eq!(status.message(), "Invalid argument: bad key_type");
        assert!(!is_code_considered_server_error(&status.code()));
    }
}

mod hook_error_to_status {
    use std::time::Duration;

    use lore_server::hooks::HookError;
    use lore_server::hooks::StatusCode;

    use super::*;

    #[test]
    fn unavailable_rejection_answers_unavailable() {
        let error =
            HookError::rejected("auth", "auth service unreachable", StatusCode::Unavailable);

        assert_eq!(hook_error_to_status(error).code(), Code::Unavailable);
    }

    #[test]
    fn timeout_answers_unavailable() {
        let error = HookError::timeout("auth", Duration::from_millis(200));

        assert_eq!(hook_error_to_status(error).code(), Code::Unavailable);
    }

    #[test]
    fn panic_answers_internal() {
        let error = HookError::panic("auth", "boom");

        assert_eq!(hook_error_to_status(error).code(), Code::Internal);
    }
}

mod until_request_cancelled {
    use std::time::Duration;

    use futures::StreamExt;
    use lore_base::runtime::LORE_CONTEXT;
    use lore_revision::runtime::Cancellation;
    use lore_server::grpc::until_request_cancelled;
    use lore_server::util::core_hop::with_request_cancellation;
    use lore_server::util::setup_execution;

    #[tokio::test]
    async fn a_waiting_stream_ends_once_the_request_is_cancelled() {
        let request = Cancellation::new();
        let execution = with_request_cancellation(request.clone(), async {
            setup_execution("test", String::default(), String::default())
        })
        .await;
        let next = LORE_CONTEXT
            .scope(execution, async {
                let mut stream =
                    std::pin::pin!(until_request_cancelled(futures::stream::pending::<u32>()));
                request.cancel();
                tokio::time::timeout(Duration::from_secs(5), stream.next()).await
            })
            .await
            .expect("the stream ends without another message");
        assert_eq!(next, None);
    }

    #[tokio::test]
    async fn a_stream_already_waiting_ends_once_the_request_is_cancelled() {
        let request = Cancellation::new();
        let execution = with_request_cancellation(request.clone(), async {
            setup_execution("test", String::default(), String::default())
        })
        .await;
        let next = LORE_CONTEXT
            .scope(execution, async {
                let mut stream =
                    std::pin::pin!(until_request_cancelled(futures::stream::pending::<u32>()));
                assert!(futures::poll!(stream.next()).is_pending());
                request.cancel();
                tokio::time::timeout(Duration::from_secs(5), stream.next()).await
            })
            .await
            .expect("the cancellation wakes the waiting stream");
        assert_eq!(next, None);
    }

    #[tokio::test]
    async fn every_message_passes_while_the_request_is_live() {
        let request = Cancellation::new();
        let execution = with_request_cancellation(request, async {
            setup_execution("test", String::default(), String::default())
        })
        .await;
        let items = LORE_CONTEXT
            .scope(execution, async {
                until_request_cancelled(futures::stream::iter([1, 2, 3]))
                    .collect::<Vec<_>>()
                    .await
            })
            .await;
        assert_eq!(items, [1, 2, 3]);
    }
}

mod run_detached {
    use lore_base::runtime::LORE_CONTEXT;
    use lore_revision::runtime::Cancellation;
    use lore_revision::runtime::check_cancelled;
    use lore_server::util::core_hop::with_request_cancellation;
    use lore_server::util::setup_execution;

    use super::*;

    #[tokio::test]
    async fn the_task_is_not_cancelled_with_its_request() {
        let cancellation = Cancellation::new();
        cancellation.cancel();
        let request = with_request_cancellation(cancellation, async {
            setup_execution("test", String::default(), String::default())
        })
        .await;

        let checked = LORE_CONTEXT
            .scope(request, async {
                run_detached("test", async { check_cancelled() }).await
            })
            .await
            .expect("the task runs to its end");
        checked.expect("the task does not see its request's cancellation");
    }
}

/// The creator is read from its own key of the stored metadata, whichever other keys the metadata
/// lacks.
#[tokio::test]
async fn repository_creator_reads_the_creator_key_alone() {
    let (immutable_store, mutable_store, execution) =
        crate::store::test_support::test_store_create()
            .await
            .expect("Failed to create stores");
    lore_base::runtime::LORE_CONTEXT
        .scope(execution, async {
            let repository = Arc::new(
                lore_revision::repository::RepositoryContext::new_server_context(
                    immutable_store,
                    mutable_store,
                    rand::random::<RepositoryId>(),
                    allow_all_repositories(),
                ),
            );
            let mut metadata = lore_revision::metadata::Metadata::new();
            metadata
                .set_string(lore_revision::repository::CREATOR, "alice")
                .expect("the creator sets");
            crate::store::test_support::store_repository_metadata(&repository, &metadata).await;
            assert_eq!(
                repository_creator(repository)
                    .await
                    .expect("the creator reads"),
                "alice"
            );
        })
        .await;
}

mod hook_user_agent {
    use lore_server::grpc::hook_user_agent;
    use lore_server::hooks::HookPoint;
    use tonic::metadata::MetadataValue;

    use crate::util::hook_recorder::post_recording_dispatcher;

    fn request_with(user_agent: MetadataValue<tonic::metadata::Ascii>) -> tonic::Request<()> {
        let mut request = tonic::Request::new(());
        request.metadata_mut().insert("user-agent", user_agent);
        request
    }

    #[tokio::test]
    async fn reads_the_header_when_a_hook_is_registered_for_the_point() {
        let (dispatcher, _received) = post_recording_dispatcher(&[HookPoint::Lock]);
        let request = request_with(MetadataValue::from_static("lore-cli/1.2"));

        assert_eq!(
            hook_user_agent(&request, &dispatcher, HookPoint::Lock).as_deref(),
            Some("lore-cli/1.2")
        );
    }

    #[tokio::test]
    async fn is_absent_without_a_hook_for_the_point() {
        let (dispatcher, _received) = post_recording_dispatcher(&[HookPoint::BranchCreate]);
        let request = request_with(MetadataValue::from_static("lore-cli/1.2"));

        assert_eq!(
            hook_user_agent(&request, &dispatcher, HookPoint::Lock),
            None
        );
    }

    #[tokio::test]
    async fn is_absent_for_an_invalid_header_or_none() {
        let (dispatcher, _received) = post_recording_dispatcher(&[HookPoint::Lock]);
        let long = "a".repeat(257);
        let long = request_with(long.parse().expect("a header value"));
        let tab = request_with(MetadataValue::from_static("lore\tcli"));

        assert_eq!(hook_user_agent(&long, &dispatcher, HookPoint::Lock), None);
        assert_eq!(hook_user_agent(&tab, &dispatcher, HookPoint::Lock), None);
        assert_eq!(
            hook_user_agent(&tonic::Request::new(()), &dispatcher, HookPoint::Lock),
            None
        );
    }
}
