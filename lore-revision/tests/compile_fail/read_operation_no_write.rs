// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#![allow(unreachable_code, unused_imports)]

use lore_revision::fs::filesystem_provider::InstanceReadOperationImpl;

// A read operation has no method that writes: `InstanceWriteOperationImpl` has those.
async fn read_operation_cannot_write(operation: &InstanceReadOperationImpl) {
    let _ = operation.write_file(todo!(), todo!()).await;
}

fn main() {}
