// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

// `fuse` is the module of its own unit test binary, `unit_fuse`, whose root declares it.

mod created_directory;
pub(crate) mod filesystem_provider;
mod hold;
mod linked;
mod mount_manager;
mod os;
mod os_clone;
pub(crate) mod prefetch;
mod realize;
pub(crate) mod swfs;
mod walk;
