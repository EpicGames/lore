// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

mod attribute_map;
mod client_identify;
// Follows the server's `oodle`, whichever package turns it on.
lore_server::cfg_oodle! {
    mod oodle_ingress;
}
mod replication_store;
mod storage;
