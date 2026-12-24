// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#![allow(unreachable_code, unused_imports)]

use lore_revision::fs::filesystem_provider::InstanceOperation;
use lore_revision::fs::filesystem_provider::InstanceReadOperation;
use lore_revision::fs::filesystem_provider::InstanceWriteOperation;

// Both operation traits are in scope. The call fails because neither provides `write_file`
// for `InstanceReadOperation`, not because a trait is out of scope.
async fn read_operation_cannot_write(operation: &InstanceReadOperation) {
    let _ = operation.write_file(todo!(), todo!()).await;
}

fn main() {}
