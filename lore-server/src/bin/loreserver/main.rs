// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
// Copyright Epic Games, Inc. All Rights Reserved.

use anyhow::Result;
use lore_server::server::server_main;
use lore_server::server_config::ServerConfig;

lore_server::rpmalloc_enable_thp!();

fn main() -> Result<()> {
    server_main(ServerConfig::default())
}
