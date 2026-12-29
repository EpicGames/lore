// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
pub mod repository_create;
pub mod repository_delete;
pub mod repository_get;
pub mod repository_list;
pub mod repository_metadata_get;
pub mod repository_metadata_set;
pub mod repository_rename;
pub mod scope_archive;
pub mod scope_create;
pub mod scope_get;
pub mod scope_purge;
pub mod scope_rename;
pub mod service;

mod record;
#[cfg(not(feature = "test-util"))]
pub(crate) mod scope;
#[cfg(feature = "test-util")]
pub mod scope;
