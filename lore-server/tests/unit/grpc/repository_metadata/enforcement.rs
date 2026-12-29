// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The enforcement keys of a repository's lock policy: a change of either takes repository
//! administration beside write access, with authentication on, and write access alone without
//! it; each takes `strict` or `advisory` only; and a request reads both, beside the extension
//! list, from one read of the stored metadata, absent keys as strict.
use lore_revision::lock::enforcement::LoreEnforcement;
use lore_revision::metadata::Metadata;
use lore_revision::metadata::MetadataType;
use lore_revision::metadata::repository::CHAIN_ENFORCEMENT;
use lore_revision::metadata::repository::LOCK_ENFORCEMENT;
use lore_revision::metadata::repository::UNMERGEABLE;
use lore_revision::unmergeable::UnmergeableExtensions;
use lore_server::grpc::repository_metadata::LockPolicy;
use lore_server::grpc::repository_metadata::lock_policy;
use tonic::Code;

use super::SURFACES;
use super::WRITERS;
use super::metadata;
use super::with_fixture;
use crate::grpc::push_protected::TIERS;
use crate::store::test_support::store_repository_metadata;

/// The two enforcement keys.
const KEYS: [&str; 2] = [LOCK_ENFORCEMENT, CHAIN_ENFORCEMENT];

/// Metadata holding a name and `description`, and `value` under `key` where given.
fn with_key(description: &str, key: &str, value: Option<&str>) -> Metadata {
    let mut metadata = metadata(description, None);
    if let Some(value) = value {
        metadata.set_string(key, value).expect("the key sets");
    }
    metadata
}

/// A write-only caller of each tier is refused setting, changing and removing either key, alone
/// or beside another key, on both services, and the refusal changes nothing.
#[tokio::test]
async fn write_alone_changes_no_enforcement_key() {
    let denied = Code::PermissionDenied;
    for surface in SURFACES {
        for writer in WRITERS {
            for key in KEYS {
                with_fixture(metadata("a", None), async |fixture| {
                    let caller = Some(writer);
                    for value in ["advisory", "strict"] {
                        fixture
                            .refused(surface, caller, &with_key("a", key, Some(value)), denied)
                            .await;
                    }
                    fixture
                        .refused(
                            surface,
                            caller,
                            &with_key("b", key, Some("advisory")),
                            denied,
                        )
                        .await;
                    fixture
                        .write(surface, None, &with_key("a", key, Some("advisory")))
                        .await
                        .expect("a write without authentication sets the key");
                    fixture
                        .refused(surface, caller, &with_key("a", key, Some("strict")), denied)
                        .await;
                    fixture
                        .refused(surface, caller, &with_key("a", key, None), denied)
                        .await;
                    fixture
                        .write(surface, caller, &with_key("b", key, Some("advisory")))
                        .await
                        .unwrap_or_else(|err| {
                            panic!("{surface:?} {writer:?} `{key}`: another key changes: {err}")
                        });
                })
                .await;
            }
        }
    }
}

/// An owner or an admin with write access sets, changes and removes either key, on each tier and
/// both services.
#[tokio::test]
async fn owner_or_admin_changes_an_enforcement_key() {
    for surface in SURFACES {
        for tier in TIERS {
            for actions in [&["owner", "write"][..], &["admin", "write"][..]] {
                for key in KEYS {
                    with_fixture(metadata("a", None), async |fixture| {
                        let caller = Some((tier, actions));
                        for proposed in [
                            with_key("a", key, Some("advisory")),
                            with_key("b", key, Some("strict")),
                            with_key("b", key, None),
                        ] {
                            fixture
                                .write(surface, caller, &proposed)
                                .await
                                .unwrap_or_else(|err| {
                                    panic!("{surface:?} {tier:?} {actions:?} `{key}`: {err}")
                                });
                        }
                    })
                    .await;
                }
            }
        }
    }
}

/// Without authentication every caller has write access and no token, which sets, changes and
/// removes either key.
#[tokio::test]
async fn without_authentication_any_caller_changes_an_enforcement_key() {
    for surface in SURFACES {
        for key in KEYS {
            with_fixture(metadata("a", None), async |fixture| {
                for value in [Some("advisory"), Some("strict"), None] {
                    fixture
                        .write(surface, None, &with_key("a", key, value))
                        .await
                        .unwrap_or_else(|err| panic!("{surface:?} `{key}` {value:?}: {err}"));
                }
            })
            .await;
        }
    }
}

/// A value under either key other than the text `strict` or `advisory` is refused as an invalid
/// argument, from a caller without authentication and from an owner, and changes nothing.
#[tokio::test]
async fn a_value_other_than_strict_or_advisory_is_refused() {
    for surface in SURFACES {
        for caller in [None, Some((TIERS[0], &["owner", "write"][..]))] {
            for key in KEYS {
                with_fixture(metadata("a", None), async |fixture| {
                    for (value, kind) in [
                        (&b"Strict"[..], MetadataType::String),
                        (&b"off"[..], MetadataType::String),
                        (&b""[..], MetadataType::String),
                        (&b"advisory"[..], MetadataType::Binary),
                    ] {
                        let mut proposed = metadata("a", None);
                        proposed
                            .set_typed(key, value, kind)
                            .expect("the value sets");
                        fixture
                            .refused(surface, caller, &proposed, Code::InvalidArgument)
                            .await;
                    }
                })
                .await;
            }
        }
    }
}

/// A write-only caller proposing a value under either key other than `strict` or `advisory` is
/// refused as without permission, not as an invalid argument: the caller's permission is checked
/// before the value.
#[tokio::test]
async fn write_alone_proposing_an_invalid_value_is_refused_as_without_permission() {
    for surface in SURFACES {
        for writer in WRITERS {
            for key in KEYS {
                with_fixture(metadata("a", None), async |fixture| {
                    fixture
                        .refused(
                            surface,
                            Some(writer),
                            &with_key("a", key, Some("off")),
                            Code::PermissionDenied,
                        )
                        .await;
                })
                .await;
            }
        }
    }
}

/// A write that changes several administered keys checks the value of each, so a refused value
/// under a later key is refused beside a valid change of an earlier one.
#[tokio::test]
async fn a_write_changing_several_keys_checks_each() {
    for surface in SURFACES {
        for caller in [None, Some((TIERS[0], &["owner", "write"][..]))] {
            with_fixture(metadata("a", None), async |fixture| {
                for key in KEYS {
                    let mut proposed = metadata("a", Some("psd"));
                    proposed.set_string(key, "off").expect("the key sets");
                    fixture
                        .refused(surface, caller, &proposed, Code::InvalidArgument)
                        .await;
                }
                let mut proposed = with_key("a", LOCK_ENFORCEMENT, Some("advisory"));
                proposed
                    .set_string(CHAIN_ENFORCEMENT, "off")
                    .expect("the key sets");
                fixture
                    .refused(surface, caller, &proposed, Code::InvalidArgument)
                    .await;
            })
            .await;
        }
    }
}

/// A value under either key other than `strict` or `advisory`, stored without the handlers'
/// checks, is carried over by a write of another key, which a write-only caller makes.
#[tokio::test]
async fn a_stored_unknown_value_leaves_the_other_keys_writable() {
    for surface in SURFACES {
        for writer in WRITERS {
            for key in KEYS {
                with_fixture(with_key("a", key, Some("off")), async |fixture| {
                    fixture
                        .write(surface, Some(writer), &with_key("b", key, Some("off")))
                        .await
                        .unwrap_or_else(|err| panic!("{surface:?} {writer:?} `{key}`: {err}"));
                })
                .await;
            }
        }
    }
}

/// A request reads a value stored under a type tag this build doesn't know as refused, whatever its
/// bytes: each axis as strict and the extension list as empty, from its one scan of the entries.
#[tokio::test]
async fn a_request_reads_values_of_an_unknown_type_as_refused() {
    with_fixture(metadata("a", None), async |fixture| {
        let repository = fixture.context();
        let mut stored = metadata("a", None);
        for (key, value) in [
            (UNMERGEABLE, "psd"),
            (LOCK_ENFORCEMENT, "advisory"),
            (CHAIN_ENFORCEMENT, "advisory"),
        ] {
            stored.append_raw_entry(key.as_bytes(), value.as_bytes(), 99);
        }
        store_repository_metadata(&repository, &stored).await;
        assert_eq!(
            lock_policy(repository.clone())
                .await
                .expect("the policy reads"),
            LockPolicy {
                extensions: UnmergeableExtensions::default(),
                lock: LoreEnforcement::Strict,
                chain: LoreEnforcement::Strict,
            }
        );
    })
    .await;
}

/// A request reads each axis as stored, beside the extension list: absent as strict, and a value
/// other than `strict` or `advisory`, stored without the handlers' checks, as strict.
#[tokio::test]
async fn a_request_reads_both_axes_beside_the_extension_list() {
    use LoreEnforcement::Advisory;
    use LoreEnforcement::Strict;
    with_fixture(metadata("a", None), async |fixture| {
        let repository = fixture.context();
        for (lock, chain, expected) in [
            (None, None, (Strict, Strict)),
            (Some("advisory"), None, (Advisory, Strict)),
            (None, Some("advisory"), (Strict, Advisory)),
            (Some("advisory"), Some("advisory"), (Advisory, Advisory)),
            (Some("strict"), Some("advisory"), (Strict, Advisory)),
            (Some("off"), Some("Advisory"), (Strict, Strict)),
        ] {
            let mut stored = metadata("a", Some("psd"));
            for (key, value) in [(LOCK_ENFORCEMENT, lock), (CHAIN_ENFORCEMENT, chain)] {
                if let Some(value) = value {
                    stored.set_string(key, value).expect("the key sets");
                }
            }
            store_repository_metadata(&repository, &stored).await;
            assert_eq!(
                lock_policy(repository.clone())
                    .await
                    .expect("the policy reads"),
                LockPolicy {
                    extensions: UnmergeableExtensions::parse("psd"),
                    lock: expected.0,
                    chain: expected.1,
                },
                "lock {lock:?}, chain {chain:?}"
            );
        }
    })
    .await;
}
