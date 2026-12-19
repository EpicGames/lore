// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `instance delete` must not act on the SWFS instance a checkout's `.lore/instance` file names
//! unless the service holds that checkout's path as the instance's mount. In the service,
//! `instance list` reports a virtual instance that has no mount as not mounted, and so does the
//! report of a registration that nothing has classified.
//!
//! Each test here runs in a process of its own because it installs the process-global mount manager.
#![allow(clippy::disallowed_methods)]

use std::sync::Arc;
use std::sync::Mutex;

use lore_base::env::CallEnvironment;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::test_util::TempDir;
use lore_revision::event::LoreEvent;
use lore_revision::fs::mount_manager_state::MountManagerState;
use lore_revision::global::SwfsSettings;
use lore_revision::global::external_dir::external_dir_for_instance;
use lore_revision::global::external_dir::resolve::resolve;
use lore_revision::instance::InstanceId;
use lore_revision::instance::InstanceMetadata;
use lore_revision::instance::LoreRepositoryInstanceMountState;
use lore_revision::instance::LoreRepositoryInstanceVfs;
use lore_revision::instance::UnreadableInRoot;
use lore_revision::instance::instance_delete;
use lore_revision::instance::instance_list;
use lore_revision::instance::path_examined_report;
use lore_revision::instance::register_instance;
use lore_revision::instance::unclassified_vfs_report;
use lore_revision::instance::vfs_sources;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreEventCallback;
use lore_revision::lore::RepositoryId;
use lore_revision::relay::EventDispatcher;
use lore_revision::repository::DOT_LORE;
use lore_revision::repository::RepositoryConfig;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryContextCreationArgs;
use lore_revision::repository::RepositoryPaths;
use lore_revision::repository::RepositoryWriteToken;

/// A call whose global data directory is `global`, so no test touches the real one.
fn execution_in(global: &std::path::Path) -> Arc<ExecutionContext> {
    execution_with(global, EventDispatcher::no_dispatch())
}

/// [`execution_in`] sending its events through `dispatcher`.
fn execution_with(global: &std::path::Path, dispatcher: EventDispatcher) -> Arc<ExecutionContext> {
    let environment = CallEnvironment {
        values: [Some(global.display().to_string()), None, None],
    };
    Arc::new(
        ExecutionContext::new_client_with_user_id(
            Default::default(),
            dispatcher,
            "test-user".to_string(),
        )
        .with_environment(environment),
    )
}

/// Installs the process-global mount manager, once per process. The manager
/// holds no mounts, because the global data directory of the first caller holds no shared store
/// registry.
async fn install_empty_mount_manager() {
    static INSTALLED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    INSTALLED
        .get_or_init(|| async {
            MountManagerState::initialize(Some(SwfsSettings::default()))
                .await
                .expect("an empty mount manager initializes");
        })
        .await;
}

/// The external `.lore` directory of `instance_id` in the global data directory of the call in
/// scope, created.
fn make_external_dot_lore(instance_id: InstanceId) -> std::path::PathBuf {
    let external = external_dir_for_instance(
        &lore_revision::global::external_dir::resolve::resolve()
            .expect("resolve the external root"),
        instance_id,
    )
    .expect("global data directory")
    .join(DOT_LORE);
    std::fs::create_dir_all(&external).expect("create the external directory");
    external
}

/// A checkout at `checkout` over in-memory stores, whose instance is `instance_id`, holding the
/// write token of its path.
async fn checkout_of(
    checkout: &std::path::Path,
    instance_id: InstanceId,
) -> Arc<RepositoryContext> {
    let dot_path = checkout.join(DOT_LORE);
    std::fs::create_dir_all(&dot_path).expect("create the checkout's dot directory");
    std::fs::write(
        dot_path.join(lore_revision::repository::CONFIG),
        toml::to_string(&RepositoryConfig::default()).expect("serialize the config"),
    )
    .expect("write the config");
    let (immutable_store, mutable_store) = lore_revision::repository::create_client_memory_stores()
        .await
        .expect("in-memory stores");
    Arc::new(
        RepositoryContext::new(RepositoryContextCreationArgs {
            paths: Some(RepositoryPaths::new(checkout.to_path_buf(), dot_path)),
            immutable_store,
            mutable_store,
            id: RepositoryId::default(),
            instance_id,
            remote: Err(lore_transport::ProtocolError::from(
                lore_base::error::NoRemote,
            )),
            filter: Arc::default(),
            filesystem_provider: None,
        })
        .with_write_token(RepositoryWriteToken::acquire(checkout).await),
    )
}

#[tokio::test]
async fn delete_refuses_a_checkout_that_names_an_swfs_instance_it_is_not_mounted_as() {
    lore_base::own_process!();
    let global = TempDir::new("lore-swfs-guard-global-");
    let checkout = TempDir::new("lore-swfs-guard-checkout-");

    LORE_CONTEXT
        .scope(execution_in(global.path()), async {
            // An SWFS instance exists: its external `.lore` is in the global data directory.
            let swfs_instance = InstanceId::generate();
            let external = make_external_dot_lore(swfs_instance);

            // The service runs but holds no mounts, so the checkout's path is not one.
            install_empty_mount_manager().await;

            // A regular checkout whose instance id is the SWFS instance's.
            let dot_path = checkout.path().join(DOT_LORE);
            let repository = checkout_of(checkout.path(), swfs_instance).await;

            let result = instance_delete(repository).await;

            assert!(
                result.is_err(),
                "a checkout the service does not hold as a mount is not an SWFS instance to delete"
            );
            assert!(
                external.exists(),
                "the SWFS instance's external directory must be left alone"
            );
            assert!(
                dot_path.exists(),
                "nothing of the checkout should have been deleted"
            );
        })
        .await;
}

/// In the service, a virtual instance with no mount is listed with the VFS that its external
/// config names, and as not mounted.
#[tokio::test]
async fn listing_reports_a_virtual_instance_the_service_does_not_mount_as_not_mounted() {
    lore_base::own_process!();
    let global = TempDir::new("lore-swfs-guard-list-global-");
    let checkout = TempDir::new("lore-swfs-guard-list-checkout-");
    let listed = Arc::new(Mutex::new(Vec::new()));
    let sink = listed.clone();
    let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| {
        if let LoreEvent::RepositoryInstance(data) = event {
            sink.lock().expect("the listed instances").push((
                data.instance_id,
                data.vfs_type,
                data.mount_state,
            ));
        }
    }));
    let execution = execution_with(global.path(), EventDispatcher::new(callback));

    let virtual_instance = LORE_CONTEXT
        .scope(execution.clone(), async {
            let virtual_instance = InstanceId::generate();
            std::fs::write(
                make_external_dot_lore(virtual_instance).join(lore_revision::repository::CONFIG),
                b"[vfs]\nvfs_type = \"Swfs\"\n",
            )
            .expect("write the virtual instance's config");
            install_empty_mount_manager().await;

            let repository = checkout_of(checkout.path(), InstanceId::generate()).await;
            register_instance(
                &repository,
                virtual_instance,
                &checkout.path().join("mount").display().to_string(),
            )
            .await
            .expect("register the virtual instance");
            instance_list(repository).await.expect("list the instances");
            virtual_instance
        })
        .await;
    execution.dispatcher.drain().await;

    assert_eq!(
        *listed.lock().expect("the listed instances"),
        [(
            virtual_instance,
            LoreRepositoryInstanceVfs::Swfs,
            LoreRepositoryInstanceMountState::NotMounted,
        )]
    );
}

/// In a service whose mount manager holds no mount, a registration that nothing has classified
/// reports as not mounted: a virtual instance with the VFS its external config names, an ordinary
/// instance with no VFS, and a registration with no external directory whose path is gone with an
/// unknown VFS.
#[tokio::test]
async fn an_unclassified_registration_the_service_does_not_mount_reports_not_mounted() {
    lore_base::own_process!();
    use LoreRepositoryInstanceMountState as Mount;
    use LoreRepositoryInstanceVfs as Vfs;

    let global = TempDir::new("lore-swfs-guard-report-global-");
    let checkout = TempDir::new("lore-swfs-guard-report-checkout-");
    LORE_CONTEXT
        .scope(execution_in(global.path()), async {
            let virtual_instance = InstanceId::generate();
            std::fs::write(
                make_external_dot_lore(virtual_instance).join(lore_revision::repository::CONFIG),
                b"[vfs]\nvfs_type = \"Swfs\"\n",
            )
            .expect("write the virtual instance's config");
            install_empty_mount_manager().await;

            let state = resolve().expect("resolve the external root");
            let sources = vfs_sources(&state);
            let mut unreadable = UnreadableInRoot::default();
            for (instance_id, path, expected) in [
                (
                    virtual_instance,
                    checkout.path().join("mount"),
                    (Vfs::Swfs, Mount::NotMounted),
                ),
                (
                    InstanceId::generate(),
                    checkout.path().to_path_buf(),
                    (Vfs::None, Mount::NotMounted),
                ),
                (
                    InstanceId::generate(),
                    checkout.path().join("gone"),
                    (Vfs::Unknown, Mount::NotMounted),
                ),
            ] {
                let registration = InstanceMetadata {
                    instance_id,
                    path: path.display().to_string(),
                    created: 0,
                };
                let report =
                    unclassified_vfs_report(&sources, &mut unreadable, &registration).await;
                assert_eq!(
                    path_examined_report(&sources, &registration, report).await,
                    expected,
                    "{}",
                    path.display()
                );
            }
        })
        .await;
}
