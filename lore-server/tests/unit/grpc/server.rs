// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod accepted_connections;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use lore_revision::environment::EnvironmentConfig;
use lore_server::auth::jwt::TokenVerification;
use lore_server::authnz::repository_authorizer::AllowAllRepositoryAuthorizer;
use lore_server::authnz::repository_catalog::BaselineRepositoryCatalog;
use lore_server::authnz::repository_registry::RepositoryRegistry;
use lore_server::grpc::causal_lock::AcquireLimits;
use lore_server::grpc::causal_lock::DEFAULT_MAX_ACQUIRE_STREAMS;
use lore_server::grpc::revision::v1::branch_list::BranchListReads;
use lore_server::grpc::revision::v1::branch_list::DEFAULT_BRANCH_LIST_SHARE_WINDOW;
use lore_server::grpc::revision::v1::service::RevisionServiceInstrumentProvider;
use lore_server::grpc::server::*;
use lore_server::hooks::HookDispatcher;
use lore_server::lock::LockStores;
use lore_server::settings::BaselineAccess;
use tonic::transport::server::Server;

/// Every service's table key paired with its settings block.
fn all_service_blocks(
    settings: &GrpcPublicServicesSettings,
) -> [(&'static str, &dyn GrpcServiceSettings); 9] {
    [
        ("admin_service", &settings.admin_service),
        ("storage_service", &settings.storage_service),
        ("revision_service", &settings.revision_service),
        ("repository_service", &settings.repository_service),
        ("environment_service", &settings.environment_service),
        ("thin_client_service", &settings.thin_client_service),
        ("lock_service", &settings.lock_service),
        ("causal_lock_service", &settings.causal_lock_service),
        ("notification_service", &settings.notification_service),
    ]
}

/// The causal lock service's block sets each bound of its `Acquire` streams, and leaves each
/// bound it doesn't name at its default.
#[test]
fn the_causal_lock_service_block_sets_the_acquire_bounds_it_names() {
    let unset: GrpcPublicServicesSettings =
        serde_json::from_str(r#"{"causal_lock_service": {}}"#).expect("an empty block is valid");
    let defaults = AcquireLimits::default();
    let limits = unset.causal_lock_service.acquire_limits();
    assert_eq!(limits.max_entries, defaults.max_entries);
    assert_eq!(limits.idle_timeout, defaults.idle_timeout);
    assert_eq!(
        unset.causal_lock_service.max_acquire_streams(),
        DEFAULT_MAX_ACQUIRE_STREAMS
    );

    let set: GrpcPublicServicesSettings = serde_json::from_str(
        r#"{"causal_lock_service": {"max_acquire_entries": 5, "max_acquire_streams": 3,
            "acquire_idle_timeout_seconds": 7}}"#,
    )
    .expect("a block naming every bound is valid");
    let limits = set.causal_lock_service.acquire_limits();
    assert_eq!(limits.max_entries.get(), 5);
    assert_eq!(limits.idle_timeout, Duration::from_secs(7));
    assert_eq!(set.causal_lock_service.max_acquire_streams().get(), 3);
}

/// An absent block means enabled.
#[test]
fn an_absent_block_enables_the_service() {
    let settings: GrpcPublicServicesSettings =
        serde_json::from_str("{}").expect("an empty table is valid");

    for (name, service) in all_service_blocks(&settings) {
        assert!(
            service.enabled(),
            "{name} must register when its block is absent"
        );
    }
}

/// A present block with an absent `enabled` key means enabled.
#[test]
fn an_absent_enabled_key_enables_the_service() {
    let settings: GrpcPublicServicesSettings =
        serde_json::from_str(r#"{"lock_service": {"general": {}}}"#)
            .expect("a block without `enabled` is valid");

    assert!(settings.lock_service.enabled());
}

#[test]
fn a_disabled_service_reports_disabled_and_leaves_the_rest_alone() {
    let settings: GrpcPublicServicesSettings =
        serde_json::from_str(r#"{"storage_service": {"enabled": false}}"#)
            .expect("a disabled block is valid");

    assert!(!settings.storage_service.enabled());
    assert!(settings.thin_client_service.enabled());
}

#[test]
fn general_settings_nest_under_the_service_block() {
    let settings: GrpcPublicServicesSettings = serde_json::from_str(
        r#"{"lock_service": {"general": {"max_encoding_message_size": 16777216}}}"#,
    )
    .expect("a nested general block is valid");

    assert_eq!(
        settings.lock_service.general().max_encoding_message_size,
        Some(16_777_216)
    );
}

/// Unknown keys are ignored, so a misspelled disable leaves the service
/// registered.
#[test]
fn a_misspelled_disable_leaves_the_service_registered() {
    let misspelled_block: GrpcPublicServicesSettings =
        serde_json::from_str(r#"{"storage_servce": {"enabled": false}}"#)
            .expect("an unknown block is ignored");
    let misspelled_key: GrpcPublicServicesSettings =
        serde_json::from_str(r#"{"storage_service": {"enabld": false}}"#)
            .expect("an unknown key is ignored");

    assert!(misspelled_block.storage_service.enabled());
    assert!(misspelled_key.storage_service.enabled());
}

/// Every service's table key is distinct and addresses its own block.
#[test]
fn every_service_has_its_own_block_under_the_key_it_renders() {
    let default_settings = GrpcPublicServicesSettings::default();
    let all = all_service_blocks(&default_settings);
    let mut names: Vec<&str> = all.iter().map(|(name, _)| *name).collect();
    names.sort_unstable();
    names.dedup();

    assert_eq!(names.len(), all.len(), "{names:?}");

    for (key, _) in all {
        let settings: GrpcPublicServicesSettings =
            serde_json::from_str(&format!(r#"{{"{key}": {{"enabled": false}}}}"#))
                .unwrap_or_else(|error| panic!("{key} must be a settings key: {error}"));

        let (_, disabled_service) = all_service_blocks(&settings)
            .into_iter()
            .find(|(name, _)| *name == key)
            .expect("every rendered key must resolve back to its own block");

        assert!(
            !disabled_service.enabled(),
            "{key} must address its own block"
        );
    }
}

/// A configuration disabling every service still deserializes.
#[test]
fn all_disabled_still_deserializes() {
    let disabled = all_service_blocks(&GrpcPublicServicesSettings::default())
        .iter()
        .map(|(name, _)| format!(r#""{name}": {{"enabled": false}}"#))
        .collect::<Vec<_>>()
        .join(", ");
    let settings: GrpcPublicServicesSettings =
        serde_json::from_str(&format!("{{{disabled}}}")).expect("must still deserialize");

    for (name, service) in all_service_blocks(&settings) {
        assert!(!service.enabled(), "{name} must read as disabled");
    }
}

/// Generate a CA and a matching server cert+key using rcgen, writing the cert
/// and key to a tempdir (the server takes file paths, not PEM bytes).
///
/// Returns `(ca_pem, cert_path, key_path, _dir)`.  The caller must keep
/// `_dir` alive for as long as the paths are needed; dropping it removes the
/// files.
fn generate_test_certs() -> (
    String,
    std::path::PathBuf,
    std::path::PathBuf,
    lore_base::test_util::TempDir,
) {
    use rcgen::BasicConstraints;
    use rcgen::CertificateParams;
    use rcgen::IsCa;
    use rcgen::Issuer;
    use rcgen::KeyPair;
    use rcgen::KeyUsagePurpose;

    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let ca_pem = ca_cert.pem();
    let issuer = Issuer::new(ca_params, ca_key);

    let server_key = KeyPair::generate().unwrap();
    let server_params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    let server_cert = server_params.signed_by(&server_key, &issuer).unwrap();

    let dir = lore_base::test_util::TempDir::new("lore-server-tls-test-");
    let cert_path = dir.path().join("server.crt");
    let key_path = dir.path().join("server.key");
    std::fs::write(&cert_path, server_cert.pem()).unwrap();
    std::fs::write(&key_path, server_key.serialize_pem()).unwrap();

    (ca_pem, cert_path, key_path, dir)
}

#[test]
fn build_server_tls_config_valid_cert_and_key_succeeds() {
    let (_ca_pem, cert_path, key_path, _dir) = generate_test_certs();
    let config = build_server_tls_config(cert_path, key_path, None)
        .expect("build_server_tls_config should not fail for a matched cert+key");

    // Applying to a server builder is what actually validates the cert+key pair —
    // rustls rejects a mismatch here with KeyMismatch.
    Server::builder()
        .tls_config(config)
        .expect("server builder should accept a matched cert+key");
}

#[test]
fn build_server_tls_config_with_ca_cert_succeeds() {
    let (ca_pem, cert_path, key_path, dir) = generate_test_certs();
    let ca_path = dir.path().join("ca.crt");
    std::fs::write(&ca_path, &ca_pem).unwrap();

    let config = build_server_tls_config(cert_path, key_path, Some(ca_path))
        .expect("build_server_tls_config should not fail for a matched cert+key with CA");

    // Applying to a server builder validates both the cert+key pair and that
    // the CA cert is valid PEM accepted by the TLS stack.
    Server::builder()
        .tls_config(config)
        .expect("server builder should accept a matched cert+key with a valid CA cert");
}

#[test]
fn build_server_tls_config_mismatched_cert_and_key_is_rejected_by_server_builder() {
    // Generate two independent chains; their certs and keys are not interchangeable.
    let (_ca_a, cert_path_a, _key_a, _dir_a) = generate_test_certs();
    let (_ca_b, _cert_b, key_path_b, _dir_b) = generate_test_certs();

    // build_server_tls_config itself succeeds — it only reads bytes.
    let config = build_server_tls_config(cert_path_a, key_path_b, None)
        .expect("build_server_tls_config should not fail reading files");

    // The mismatch is caught when the config is applied to a server builder;
    // rustls validates that the cert and key form a consistent pair at this point.
    let result = Server::builder().tls_config(config);
    assert!(
        result.is_err(),
        "expected Err when applying a mismatched cert+key to a server builder"
    );
    let err = format!("{:?}", result.unwrap_err());
    assert!(
        err.contains("KeyMismatch") || err.contains("key"),
        "expected a key-mismatch error, got: {err}"
    );
}

/// The public gRPC server over `immutable`, `mutable` and `lock_stores`, verifying no token, with
/// every other setting at its default.
pub(crate) fn public_server(
    immutable: Arc<dyn lore_storage::ImmutableStore>,
    mutable: Arc<dyn lore_storage::MutableStore>,
    lock_stores: LockStores,
) -> GrpcServerBuilder<WantsAddress> {
    let catalog = Arc::new(BaselineRepositoryCatalog::new(
        BaselineAccess::Reachable,
        immutable.clone(),
        mutable.clone(),
    ));
    GrpcServerBuilder::new()
        .with_environment(EnvironmentConfig::default())
        .with_feature(
            FeatureSettings::default(),
            BranchListReads::new(
                DEFAULT_BRANCH_LIST_SHARE_WINDOW,
                &RevisionServiceInstrumentProvider,
            )
            .expect("the default window is below the maximum"),
        )
        .with_immutable_store(immutable.clone(), immutable, None)
        .with_mutable_store(mutable)
        .with_lock_stores(lock_stores)
        .with_notification(
            Arc::new(lore_server::notification::local::NotificationSender::default()),
            None,
        )
        .with_hook_dispatcher(Arc::new(HookDispatcher::empty()))
        .with_tls_config(None, None, None)
        .expect("serves without TLS")
        .with_admin_endpoints(HashMap::new(), vec![])
        .with_http2_config(
            None,
            None,
            GrpcTimeouts {
                request_handler: Duration::from_secs(30),
                authorization: Duration::from_secs(30),
            },
            Default::default(),
            Default::default(),
            None,
        )
        .with_token_verification(
            TokenVerification::Ignore,
            Arc::new(AllowAllRepositoryAuthorizer),
            catalog,
            RepositoryRegistry::Unregistered,
        )
        .expect("verifies no token")
}
