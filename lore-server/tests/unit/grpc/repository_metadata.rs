// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Who may write repository metadata, on both repository services: every write takes write
//! access, and a change of the unmergeable key also takes repository administration, with
//! authentication on and off, and no write adds, changes or removes a read-only key. The server's
//! decision against the stored list is in [`unmergeable`], the enforcement keys and the lock
//! policy a request reads in [`enforcement`], and the read-only key rule on its own in
//! [`read_only`].
mod enforcement;
mod read_only;
mod unmergeable;

use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Hash;
use lore_revision::lore::RepositoryId;
use lore_revision::metadata::Metadata;
use lore_revision::metadata::MetadataType;
use lore_revision::metadata::repository::CHAIN_ENFORCEMENT;
use lore_revision::metadata::repository::LOCK_ENFORCEMENT;
use lore_revision::metadata::repository::READ_ONLY_KEYS;
use lore_revision::metadata::repository::UNMERGEABLE;
use lore_revision::repository;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::allow_all_repositories;
use lore_server::authnz::repository_authorizer::Action;
use lore_server::authnz::repository_authorizer::RepositoryAuthorizer;
use lore_server::authnz::repository_authorizer::VerifiedToken;
use lore_server::authnz::repository_registry::RepositoryRegistry;
use lore_server::grpc::handlers::repository_create as legacy_create;
use lore_server::grpc::handlers::repository_delete as legacy_delete;
use lore_server::grpc::handlers::repository_metadata_set as legacy;
use lore_server::grpc::repository::v1::repository_create as v1_create;
use lore_server::grpc::repository::v1::repository_delete as v1_delete;
use lore_server::grpc::repository::v1::repository_metadata_set as v1;
use lore_server::grpc::repository_metadata::changed_keys;
use lore_server::hooks::HookDispatcher;
use rand::random;
use tonic::Code;
use tonic::Request;
use tonic::Status;

use crate::grpc::push_protected::TIERS;
use crate::grpc::push_protected::Tier;
use crate::grpc::push_protected::allow_all;
use crate::store::test_support::TestInstrumentProvider;
use crate::store::test_support::store_repository_metadata;
use crate::store::test_support::test_store_create;

/// A caller's tier and the actions its token holds, `None` for a request without a token, as a
/// server without authentication sees it.
type Caller = Option<(Tier, &'static [&'static str])>;

/// The two services that write repository metadata.
#[derive(Clone, Copy, Debug)]
enum Surface {
    Legacy,
    V1,
}

const SURFACES: [Surface; 2] = [Surface::Legacy, Surface::V1];

/// The identity `Tier::with_token` puts in its tokens.
const CALLER: &str = "pusher";

/// A write-only caller of each tier.
const WRITERS: [(Tier, &[&str]); 3] = [
    (Tier::Global, &["read", "write"]),
    (Tier::Resource, &["read", "write"]),
    (Tier::AuthClient, &["read", "write"]),
];

/// The stores of a test and a repository in them.
struct Fixture {
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    repository: RepositoryId,
}

impl Fixture {
    fn context(&self) -> Arc<RepositoryContext> {
        Arc::new(RepositoryContext::new_server_context(
            self.immutable_store.clone(),
            self.mutable_store.clone(),
            self.repository,
            allow_all_repositories(),
        ))
    }

    /// `request` carrying `caller`'s token, or none.
    fn with_caller<T>(&self, caller: Caller, request: Request<T>) -> Request<T> {
        match caller {
            Some((tier, actions)) => tier.with_token(request, self.repository, actions),
            None => request,
        }
    }

    /// The repository's metadata pointer, zero before the first write.
    async fn pointer(&self) -> Hash {
        repository::metadata_hash(self.context())
            .await
            .unwrap_or_default()
    }

    /// Writes `proposed` over the stored metadata through `surface`, as `caller`, answering the
    /// status of a refused write, and checks the compare-and-swap took any other.
    async fn write(
        &self,
        surface: Surface,
        caller: Caller,
        proposed: &Metadata,
    ) -> Result<(), Status> {
        let authorizer = caller.map_or_else(allow_all, |(tier, _)| tier.authorizer());
        self.write_with(surface, caller, authorizer, proposed).await
    }

    /// Writes `proposed` as [`Self::write`] does, with the server's checks made by `authorizer`.
    async fn write_with(
        &self,
        surface: Surface,
        caller: Caller,
        authorizer: Arc<dyn RepositoryAuthorizer>,
        proposed: &Metadata,
    ) -> Result<(), Status> {
        let expected = self.pointer().await;
        let updated = proposed
            .serialize(self.context())
            .await
            .expect("the proposed metadata stores");
        let taken = match surface {
            Surface::Legacy => {
                let request = self.with_caller(
                    caller,
                    Request::new(lore_proto::RepositoryMetadataSetRequest {
                        repository_id: self.repository.data().to_vec().into(),
                        expected_hash: expected.into(),
                        new_hash: updated.into(),
                    }),
                );
                legacy::handler(
                    request,
                    authorizer,
                    self.immutable_store.clone(),
                    self.mutable_store.clone(),
                )
                .await?
                .into_inner()
                .success
            }
            Surface::V1 => {
                let request = self.with_caller(
                    caller,
                    Request::new(
                        lore_proto::lore::repository::v1::RepositoryMetadataSetRequest {
                            id: self.repository.data().to_vec().into(),
                            expected: expected.into(),
                            updated: updated.into(),
                        },
                    ),
                );
                let current: Hash = v1::handler(
                    request,
                    authorizer,
                    self.immutable_store.clone(),
                    self.mutable_store.clone(),
                )
                .await?
                .into_inner()
                .metadata
                .into();
                current == updated
            }
        };
        assert!(taken, "the compare-and-swap takes the write");
        Ok(())
    }

    /// The repository's stored metadata.
    async fn stored(&self) -> Metadata {
        Metadata::deserialize(self.context(), self.pointer().await)
            .await
            .expect("the stored metadata reads")
    }

    /// Creates the repository as `name` through the create handler of `surface`, from a request
    /// without a token.
    async fn create(&self, surface: Surface, name: &str) -> Result<(), Status> {
        let default_branch_id =
            bytes::Bytes::from(lore_base::types::Context::from(uuid::Uuid::now_v7()));
        match surface {
            Surface::Legacy => legacy_create::handler(
                Request::new(lore_proto::RepositoryCreateRequest {
                    id: self.repository.data().to_vec().into(),
                    name: name.into(),
                    default_branch_id,
                    default_branch_name: "main".into(),
                    ..Default::default()
                }),
                &RepositoryRegistry::Unregistered,
                self.immutable_store.clone(),
                self.mutable_store.clone(),
                &HookDispatcher::empty(),
                &TestInstrumentProvider,
            )
            .await
            .map(drop),
            Surface::V1 => v1_create::handler(
                Request::new(lore_proto::lore::repository::v1::RepositoryCreateRequest {
                    id: self.repository.data().to_vec().into(),
                    name: name.into(),
                    default_branch_id,
                    default_branch_name: "main".into(),
                    ..Default::default()
                }),
                &RepositoryRegistry::Unregistered,
                self.immutable_store.clone(),
                self.mutable_store.clone(),
                &None,
                &HookDispatcher::empty(),
                &TestInstrumentProvider,
            )
            .await
            .map(drop),
        }
    }

    /// Deletes the repository through the delete handler of `surface`, from a request without a
    /// token.
    async fn delete(&self, surface: Surface) -> Result<(), Status> {
        let id = bytes::Bytes::from(self.repository.data().to_vec());
        let authorizer = allow_all();
        match surface {
            Surface::Legacy => legacy_delete::handler(
                Request::new(lore_proto::RepositoryDeleteRequest { id }),
                &RepositoryRegistry::Unregistered,
                &authorizer,
                self.immutable_store.clone(),
                self.mutable_store.clone(),
                &TestInstrumentProvider,
            )
            .await
            .map(drop),
            Surface::V1 => v1_delete::handler(
                Request::new(lore_proto::lore::repository::v1::RepositoryDeleteRequest { id }),
                &RepositoryRegistry::Unregistered,
                &authorizer,
                self.immutable_store.clone(),
                self.mutable_store.clone(),
                &TestInstrumentProvider,
            )
            .await
            .map(drop),
        }
    }

    /// Writes `proposed` through `surface`, expecting it refused with `code`, and checks the
    /// stored metadata is unchanged.
    async fn refused(&self, surface: Surface, caller: Caller, proposed: &Metadata, code: Code) {
        let before = self.pointer().await;
        let refused = self.write(surface, caller, proposed).await;
        assert_eq!(
            refused.map_err(|status| status.code()),
            Err(code),
            "{surface:?} {caller:?}"
        );
        assert_eq!(
            self.pointer().await,
            before,
            "a refused write changes nothing"
        );
    }
}

/// Runs `test` on a fixture whose repository holds `stored`, stored without the checks of a
/// metadata write.
async fn with_fixture<F, Fut>(stored: Metadata, test: F)
where
    F: FnOnce(Fixture) -> Fut,
    Fut: Future<Output = ()>,
{
    with_bare_fixture(async |fixture| {
        store_repository_metadata(&fixture.context(), &stored).await;
        test(fixture).await;
    })
    .await;
}

/// Runs `test` on a fixture whose repository holds no metadata.
async fn with_bare_fixture<F, Fut>(test: F)
where
    F: FnOnce(Fixture) -> Fut,
    Fut: Future<Output = ()>,
{
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");
    let fixture = Fixture {
        immutable_store,
        mutable_store,
        repository: random::<RepositoryId>(),
    };
    Box::pin(LORE_CONTEXT.scope(execution, test(fixture))).await;
}

/// Metadata holding a name and `description`, and `list` under the unmergeable key where given.
fn metadata(description: &str, list: Option<&str>) -> Metadata {
    let mut metadata = Metadata::new();
    metadata
        .set_string(repository::NAME, "repo")
        .expect("the name sets");
    metadata
        .set_string(repository::DESCRIPTION, description)
        .expect("the description sets");
    if let Some(list) = list {
        metadata
            .set_string(UNMERGEABLE, list)
            .expect("the list sets");
    }
    metadata
}

/// A write-only caller is refused setting, changing and clearing the unmergeable key, alone or
/// beside another key, on both services, and the refusal changes nothing.
#[tokio::test]
async fn write_alone_changes_no_unmergeable_key() {
    for surface in SURFACES {
        for writer in WRITERS {
            with_fixture(metadata("a", None), async |fixture| {
                let caller = Some(writer);
                let denied = Code::PermissionDenied;
                fixture
                    .refused(surface, caller, &metadata("a", Some("psd")), denied)
                    .await;
                fixture
                    .refused(surface, caller, &metadata("b", Some("psd")), denied)
                    .await;
                fixture
                    .write(surface, None, &metadata("a", Some("psd")))
                    .await
                    .expect("a write without authentication sets the list");
                fixture
                    .refused(surface, caller, &metadata("a", Some("fbx")), denied)
                    .await;
                fixture
                    .refused(surface, caller, &metadata("a", None), denied)
                    .await;
            })
            .await;
        }
    }
}

/// A write-only caller changes the other keys as before, beside an unmergeable key it leaves as
/// it is.
#[tokio::test]
async fn write_changes_the_other_keys_beside_an_unchanged_list() {
    for surface in SURFACES {
        for writer in WRITERS {
            with_fixture(metadata("a", Some("psd")), async |fixture| {
                fixture
                    .write(surface, Some(writer), &metadata("b", Some("psd")))
                    .await
                    .unwrap_or_else(|err| panic!("{surface:?} {writer:?}: {err}"));
            })
            .await;
        }
    }
}

/// An owner or an admin with write access sets, changes and clears the unmergeable key, alone or
/// beside another key.
#[tokio::test]
async fn owner_or_admin_changes_the_unmergeable_key() {
    for surface in SURFACES {
        for tier in TIERS {
            for actions in [&["owner", "write"][..], &["admin", "write"][..]] {
                with_fixture(metadata("a", None), async |fixture| {
                    let caller = Some((tier, actions));
                    for proposed in [
                        metadata("a", Some("psd")),
                        metadata("b", Some("psd,fbx")),
                        metadata("b", None),
                    ] {
                        fixture
                            .write(surface, caller, &proposed)
                            .await
                            .unwrap_or_else(|err| {
                                panic!("{surface:?} {tier:?} {actions:?}: {err}")
                            });
                    }
                })
                .await;
            }
        }
    }
}

/// An owner or an admin without write access is refused every metadata write, a change of the
/// unmergeable key included, as the client's upload of the new metadata takes write access too.
/// The global tier grants `write` to every token holder, so only the per-repository tiers have
/// such a caller.
#[tokio::test]
async fn administration_without_write_changes_nothing() {
    for surface in SURFACES {
        for tier in [Tier::Resource, Tier::AuthClient] {
            for actions in [&["owner"][..], &["admin"][..]] {
                with_fixture(metadata("a", None), async |fixture| {
                    let caller = Some((tier, actions));
                    let denied = Code::PermissionDenied;
                    fixture
                        .refused(surface, caller, &metadata("a", Some("psd")), denied)
                        .await;
                    fixture
                        .refused(surface, caller, &metadata("b", None), denied)
                        .await;
                })
                .await;
            }
        }
    }
}

/// Without authentication every caller has write access and no token, which changes the
/// unmergeable key.
#[tokio::test]
async fn without_authentication_any_caller_changes_the_unmergeable_key() {
    for surface in SURFACES {
        with_fixture(metadata("a", None), async |fixture| {
            for proposed in [metadata("a", Some("psd")), metadata("a", None)] {
                fixture
                    .write(surface, None, &proposed)
                    .await
                    .unwrap_or_else(|err| panic!("{surface:?}: {err}"));
            }
        })
        .await;
    }
}

/// A value under the unmergeable key that isn't text is refused as an invalid argument, whoever
/// writes it, and changes nothing.
#[tokio::test]
async fn a_value_that_is_no_text_is_refused() {
    for surface in SURFACES {
        with_fixture(metadata("a", None), async |fixture| {
            for (value, kind) in [
                (&b"\xff\xfe"[..], MetadataType::String),
                (&b"psd"[..], MetadataType::Binary),
            ] {
                let mut proposed = metadata("a", None);
                proposed
                    .set_typed(UNMERGEABLE, value, kind)
                    .expect("the value sets");
                fixture
                    .refused(surface, None, &proposed, Code::InvalidArgument)
                    .await;
            }
        })
        .await;
    }
}

/// A value under the unmergeable key that isn't text, stored without the handlers' checks, is
/// carried over by a write of another key, which a write-only caller makes; the caller is refused a
/// change of it as any change of the key, before its value is read.
#[tokio::test]
async fn a_stored_value_that_is_no_text_leaves_the_other_keys_writable() {
    for surface in SURFACES {
        for writer in WRITERS {
            with_fixture(metadata("a", None), async |fixture| {
                let binary = |description| {
                    let mut metadata = metadata(description, None);
                    metadata
                        .set_typed(UNMERGEABLE, b"psd", MetadataType::Binary)
                        .expect("the value sets");
                    metadata
                };
                store_repository_metadata(&fixture.context(), &binary("a")).await;
                fixture
                    .write(surface, Some(writer), &binary("b"))
                    .await
                    .unwrap_or_else(|err| panic!("{surface:?} {writer:?}: {err}"));
                let mut changed = metadata("b", None);
                changed
                    .set_typed(UNMERGEABLE, b"fbx", MetadataType::Binary)
                    .expect("the value sets");
                fixture
                    .refused(surface, Some(writer), &changed, Code::PermissionDenied)
                    .await;
            })
            .await;
        }
    }
}

/// `metadata` with a second entry of `key` holding `value` under the type tag `tag` after its
/// others.
fn with_second_entry(mut metadata: Metadata, key: &str, value: &str, tag: u32) -> Metadata {
    metadata.append_raw_entry(key.as_bytes(), value.as_bytes(), tag);
    metadata
}

/// A write that leaves the unmergeable key held more than once is refused as an invalid argument,
/// from a caller who may change the key and from a write-only one, and changes nothing.
#[tokio::test]
async fn the_list_held_twice_is_refused() {
    for surface in SURFACES {
        for caller in std::iter::once(None).chain(WRITERS.map(Some)) {
            with_fixture(metadata("a", Some("psd")), async |fixture| {
                let twice = with_second_entry(
                    metadata("a", Some("psd")),
                    UNMERGEABLE,
                    "fbx",
                    MetadataType::String as u32,
                );
                fixture
                    .refused(surface, caller, &twice, Code::InvalidArgument)
                    .await;
            })
            .await;
        }
    }
}

/// A write that holds any key more than once, under a known type tag or one no build knows, is
/// refused as an invalid argument and changes nothing, whatever the key's entries hold.
#[tokio::test]
async fn a_key_held_twice_is_refused() {
    for surface in SURFACES {
        for key in [repository::NAME, repository::DESCRIPTION, "custom"] {
            for tag in [MetadataType::String as u32, 99] {
                with_fixture(metadata("a", Some("psd")), async |fixture| {
                    let mut proposed = metadata("a", Some("psd"));
                    proposed
                        .set_string("custom", "a")
                        .expect("the custom key sets");
                    let twice = with_second_entry(proposed, key, "a", tag);
                    fixture
                        .refused(surface, None, &twice, Code::InvalidArgument)
                        .await;
                })
                .await;
            }
        }
    }
}

/// Stored metadata that holds a key twice, stored without the handlers' checks, takes a write
/// that holds the key once with the value of its first entry, from a write-only caller as well,
/// and refuses one that still holds it twice.
#[tokio::test]
async fn a_stored_key_held_twice_takes_a_write_that_holds_it_once() {
    let string = MetadataType::String as u32;
    for surface in SURFACES {
        for key in [UNMERGEABLE, repository::NAME, repository::DESCRIPTION] {
            for caller in std::iter::once(None).chain(WRITERS.map(Some)) {
                with_fixture(metadata("a", Some("psd")), async |fixture| {
                    let twice = |description| {
                        with_second_entry(
                            metadata(description, Some("psd")),
                            key,
                            "planted",
                            string,
                        )
                    };
                    store_repository_metadata(&fixture.context(), &twice("a")).await;
                    fixture
                        .refused(surface, caller, &twice("b"), Code::InvalidArgument)
                        .await;
                    fixture
                        .write(surface, caller, &metadata("a", Some("psd")))
                        .await
                        .unwrap_or_else(|err| panic!("{surface:?} {caller:?} `{key}`: {err}"));
                })
                .await;
            }
        }
    }
}

/// The repository's creator with write access alone is refused a change of the unmergeable key,
/// as any write-only caller is: the key takes a role, not the record of who created the
/// repository.
#[tokio::test]
async fn the_creator_with_write_alone_changes_no_unmergeable_key() {
    let created = |list| {
        let mut metadata = metadata("a", list);
        metadata
            .set_string(repository::CREATOR, CALLER)
            .expect("the creator sets");
        metadata
    };
    for surface in SURFACES {
        for writer in WRITERS {
            with_fixture(created(None), async |fixture| {
                fixture
                    .refused(
                        surface,
                        Some(writer),
                        &created(Some("psd")),
                        Code::PermissionDenied,
                    )
                    .await;
            })
            .await;
        }
    }
}

/// Metadata whose description a write-only caller dropped still reads as the repository's, so a
/// create of its id under another name is refused as one that exists, on both create paths, and
/// leaves the stored metadata, the unmergeable key and the creator included, as it was.
#[tokio::test]
async fn a_create_over_metadata_without_a_description_keeps_it() {
    for surface in SURFACES {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let fixture = Fixture {
            immutable_store,
            mutable_store,
            repository: random::<RepositoryId>(),
        };
        Box::pin(LORE_CONTEXT.scope(execution, async move {
            fixture
                .create(surface, "the-repository")
                .await
                .expect("the repository creates");
            let mut listed = fixture.stored().await;
            listed
                .set_string(UNMERGEABLE, "psd")
                .expect("the list sets");
            fixture
                .write(surface, None, &listed)
                .await
                .expect("the list writes");
            let mut dropped = fixture.stored().await;
            assert!(dropped.remove_key(repository::DESCRIPTION));
            fixture
                .write(surface, Some(WRITERS[0]), &dropped)
                .await
                .expect("a write-only caller drops the description");
            let before = fixture.pointer().await;
            let refused = fixture.create(surface, "another-name").await;
            assert_eq!(
                refused.map_err(|status| status.code()),
                Err(Code::AlreadyExists),
                "{surface:?}"
            );
            assert_eq!(fixture.pointer().await, before, "{surface:?}");
        }))
        .await;
    }
}

/// A write over no stored metadata, on both services, is refused with `invalid_argument` where
/// it sets a read-only key, and takes the other keys.
#[tokio::test]
async fn a_write_over_no_metadata_sets_no_read_only_key() {
    for surface in SURFACES {
        for key in READ_ONLY_KEYS {
            with_bare_fixture(async |fixture| {
                let mut proposed = Metadata::new();
                proposed.set_string(key, "value").expect("the key sets");
                fixture
                    .refused(surface, None, &proposed, Code::InvalidArgument)
                    .await;
            })
            .await;
        }
        with_bare_fixture(async |fixture| {
            let mut proposed = Metadata::new();
            proposed
                .set_string(repository::DESCRIPTION, "a")
                .expect("the description sets");
            fixture
                .write(surface, None, &proposed)
                .await
                .unwrap_or_else(|err| panic!("{surface:?}: {err}"));
        })
        .await;
    }
}

/// A write over the metadata of a deleted repository, which holds none, is refused where it sets
/// the name, on both services.
#[tokio::test]
async fn a_write_over_a_deleted_repository_sets_no_name() {
    for surface in SURFACES {
        with_bare_fixture(async |fixture| {
            fixture
                .create(surface, "the-repository")
                .await
                .expect("the repository creates");
            fixture
                .delete(surface)
                .await
                .expect("the repository deletes");
            assert!(fixture.pointer().await.is_zero(), "{surface:?}");
            let mut proposed = Metadata::new();
            proposed
                .set_string(repository::NAME, "another-name")
                .expect("the name sets");
            fixture
                .refused(surface, None, &proposed, Code::InvalidArgument)
                .await;
        })
        .await;
    }
}

/// A write over no stored metadata that holds the name under a type tag that is no
/// [`MetadataType`] is refused, on both services.
#[tokio::test]
async fn a_write_over_no_metadata_sets_no_name_under_an_unknown_type_tag() {
    for surface in SURFACES {
        with_bare_fixture(async |fixture| {
            let mut proposed = Metadata::new();
            proposed
                .set_string(repository::DESCRIPTION, "a")
                .expect("the description sets");
            proposed.append_raw_entry(repository::NAME.as_bytes(), b"a-name", 99);
            fixture
                .refused(surface, None, &proposed, Code::InvalidArgument)
                .await;
        })
        .await;
    }
}

/// Metadata holding every read-only key, each as text, and `description`.
fn created_metadata(description: &str) -> Metadata {
    let mut metadata = Metadata::new();
    for key in READ_ONLY_KEYS {
        metadata.set_string(key, "value").expect("the key sets");
    }
    metadata
        .set_string(repository::DESCRIPTION, description)
        .expect("the description sets");
    metadata
}

/// A write over stored metadata that lacks a read-only key is refused with `invalid_argument`
/// where it adds that key, for each key, on both services.
#[tokio::test]
async fn a_write_adds_no_read_only_key_the_stored_metadata_lacks() {
    for surface in SURFACES {
        for key in READ_ONLY_KEYS {
            let mut stored = created_metadata("a");
            assert!(stored.remove_key(key));
            let proposed = created_metadata("a");
            with_fixture(stored, async |fixture| {
                fixture
                    .refused(surface, None, &proposed, Code::InvalidArgument)
                    .await;
            })
            .await;
        }
    }
}

/// After a write without read-only keys over no stored metadata, a write that adds the name is
/// refused, on both services.
#[tokio::test]
async fn a_write_after_one_without_read_only_keys_adds_no_name() {
    for surface in SURFACES {
        with_bare_fixture(async |fixture| {
            let mut first = Metadata::new();
            first
                .set_string(repository::DESCRIPTION, "a")
                .expect("the description sets");
            fixture
                .write(surface, None, &first)
                .await
                .unwrap_or_else(|err| panic!("{surface:?}: {err}"));
            let mut named = first;
            named
                .set_string(repository::NAME, "a-name")
                .expect("the name sets");
            fixture
                .refused(surface, None, &named, Code::InvalidArgument)
                .await;
        })
        .await;
    }
}

/// A write that keeps every read-only key and changes another key is taken, on both services.
#[tokio::test]
async fn a_write_beside_unchanged_read_only_keys_changes_the_other_keys() {
    for surface in SURFACES {
        with_fixture(created_metadata("a"), async |fixture| {
            let proposed = created_metadata("b");
            fixture
                .write(surface, None, &proposed)
                .await
                .unwrap_or_else(|err| panic!("{surface:?}: {err}"));
            assert_eq!(
                fixture
                    .stored()
                    .await
                    .get_string(repository::DESCRIPTION)
                    .ok(),
                Some("b"),
                "{surface:?}"
            );
        })
        .await;
    }
}

/// Fails every check it is asked, rather than denying, as an authorization service that can't be
/// reached does, but permits `read` and `write` where `write` holds.
struct FailsBeyond {
    write: bool,
}

#[async_trait::async_trait]
impl RepositoryAuthorizer for FailsBeyond {
    async fn check_repository_access(
        &self,
        _token: Option<&VerifiedToken<'_>>,
        _repository_id: RepositoryId,
        action: Action,
    ) -> Result<(), Status> {
        if self.write && matches!(action, Action::Read | Action::Write) {
            Ok(())
        } else {
            Err(Status::resource_exhausted("the check can't be made"))
        }
    }
}

/// A check the authorizer fails to make, rather than denies, fails the write with its status on
/// both services, whether it is the first check or the one a change of the list adds, and the
/// write changes nothing.
#[tokio::test]
async fn a_check_that_fails_fails_the_write() {
    for surface in SURFACES {
        for write in [false, true] {
            with_fixture(metadata("a", None), async |fixture| {
                let before = fixture.pointer().await;
                let failed = fixture
                    .write_with(
                        surface,
                        None,
                        Arc::new(FailsBeyond { write }),
                        &metadata("a", Some("psd")),
                    )
                    .await;
                assert_eq!(
                    failed.map_err(|status| status.code()),
                    Err(Code::ResourceExhausted),
                    "{surface:?}, write checked: {write}"
                );
                assert_eq!(
                    fixture.pointer().await,
                    before,
                    "a failed write changes nothing"
                );
            })
            .await;
        }
    }
}

/// A write changes the unmergeable key where its entry differs, apart from the other keys, so a
/// write that moves other keys around the list, as `Metadata::set` moves a key whose value changes
/// length to the end, leaves it unchanged.
#[test]
fn a_write_changes_the_list_where_its_entry_differs() {
    let mut binary = metadata("a", None);
    binary
        .set_typed(UNMERGEABLE, b"psd", MetadataType::Binary)
        .expect("the value sets");
    let mut reordered = Metadata::new();
    reordered
        .set_string(repository::DESCRIPTION, "a")
        .expect("the description sets");
    reordered
        .set_string(repository::NAME, "repo")
        .expect("the name sets");
    reordered
        .set_string(UNMERGEABLE, "psd")
        .expect("the list sets");
    let mut added = metadata("a", Some("psd"));
    added.set_string("other", "x").expect("the key sets");
    let mut longer = metadata("a", Some("psd"));
    longer
        .set_string(repository::DESCRIPTION, "longer")
        .expect("the description sets");
    let with_other = || {
        let mut metadata = metadata("a", Some("psd"));
        metadata.set_string("other", "x").expect("the key sets");
        metadata
    };
    let mut moved_list = with_other();
    moved_list
        .set_string(UNMERGEABLE, "psd,fbx")
        .expect("the list sets");
    for (current, proposed, unmergeable) in [
        (
            metadata("a", Some("psd")),
            metadata("a", Some("psd")),
            false,
        ),
        (metadata("a", Some("psd")), metadata("a", Some("fbx")), true),
        (metadata("a", Some("psd")), metadata("a", None), true),
        (metadata("a", Some("psd")), binary, true),
        (
            metadata("a", Some("psd")),
            metadata("b", Some("psd")),
            false,
        ),
        (metadata("a", Some("psd")), reordered, false),
        (metadata("a", Some("psd")), added, false),
        (metadata("a", Some("psd")), longer, false),
        (with_other(), moved_list, true),
    ] {
        assert_eq!(
            changed_keys(&current, &proposed),
            [unmergeable, false, false]
        );
    }
    let enforced = |key: &str, value: &str| {
        let mut metadata = metadata("a", Some("psd"));
        metadata.set_string(key, value).expect("the key sets");
        metadata
    };
    for (key, expected) in [
        (LOCK_ENFORCEMENT, [false, true, false]),
        (CHAIN_ENFORCEMENT, [false, false, true]),
    ] {
        assert_eq!(
            changed_keys(&metadata("a", Some("psd")), &enforced(key, "advisory")),
            expected,
            "{key} added"
        );
        assert_eq!(
            changed_keys(&enforced(key, "strict"), &enforced(key, "advisory")),
            expected,
            "{key} changed"
        );
        assert_eq!(
            changed_keys(&enforced(key, "advisory"), &enforced(key, "advisory")),
            [false; 3],
            "{key} kept"
        );
    }
}
