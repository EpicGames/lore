use std::sync::Arc;

use crate::fs::filesystem_provider::FilesystemProvider;
use crate::fs::filesystem_provider::FsError;
use crate::fs::filesystem_provider::InstanceWriteOperationImpl;

pub struct InvalidFilesystemProvider {}

impl InvalidFilesystemProvider {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {})
    }
}

#[lore_macro::async_trait_impl]
impl FilesystemProvider for InvalidFilesystemProvider {
    async fn begin_operation(&self) -> Result<Arc<InstanceWriteOperationImpl>, FsError> {
        Err(FsError::internal(
            "Attempting a filesystem operation on an invalid filesystem provider",
        ))
    }
}
