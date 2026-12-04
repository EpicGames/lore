// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use std::sync::Arc;
use std::sync::LazyLock;

use parking_lot::RwLock;

use crate::fs::mount_manager::MountManager;
use crate::fs::mount_manager::MountManagerError;
use crate::global::SwfsSettings;

static MOUNT_MANAGER_STATE: LazyLock<RwLock<MountManagerState>> =
    LazyLock::new(|| RwLock::new(MountManagerState::make_global()));

pub struct MountManagerState {
    manager: Option<Arc<MountManager>>,
}

impl MountManagerState {
    fn make_global() -> Self {
        Self { manager: None }
    }

    /// Only meant to be called from a single place during startup so that `MountManager` isn't
    /// created twice if two threads run this concurrently. With no `swfs_settings`, where the
    /// start could not read them, no registered SWFS instance is mounted.
    pub async fn initialize(swfs_settings: Option<SwfsSettings>) -> Result<(), MountManagerError> {
        {
            let manager = MOUNT_MANAGER_STATE.read();
            if manager.manager.is_some() {
                return Err(MountManagerError::internal(
                    "Double-initializing the mount manager",
                ));
            }
        }
        let manager = match swfs_settings {
            Some(swfs_settings) => MountManager::initialize(swfs_settings).await?,
            None => MountManager::initialize_without_swfs_settings().await?,
        };
        MOUNT_MANAGER_STATE.write().manager = Some(manager);
        Ok(())
    }

    pub fn mount_manager() -> Option<Arc<MountManager>> {
        MOUNT_MANAGER_STATE.read().manager.clone()
    }
}
