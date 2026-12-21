// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The crate exists for its dependencies' features: see its `Cargo.toml` and
//! `scripts/workspace-hack/generate.py`. It names each target dependency of its generated section,
//! so that the dependency counts as used.

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use num_traits as _;
