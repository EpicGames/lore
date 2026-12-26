// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The FUSE provider's part of the background warm-up ([`crate::fs::prefetch`]): what it serves,
//! and a recorded path resolved through the lookups its mount answers.

use std::sync::Arc;

use crate::fs::fuse::filesystem::FuseFilesystem;
use crate::fs::fuse::listing::entry_flags;
use crate::fs::fuse::served::Served;
use crate::fs::prefetch;
use crate::fs::prefetch::PrefetchHost;
use crate::fs::prefetch::PrefetchServed;
use crate::fs::prefetch::PrefetchTasks;
use crate::fs::prefetch::ReadContext;
use crate::fs::prefetch::Resolved;
use crate::repository::RepositoryContext;
use crate::repository::prefetch::PrefetchPlan;
use crate::repository::prefetch::RecordedPath;
use crate::state::State;
use crate::state::StateError;
use crate::util::path::RelativePath;

/// The lookup of `path` that the mount answered with `errno`, as a warm-up reports it.
fn lookup_failed(path: &RelativePath, errno: impl std::fmt::Debug) -> Resolved {
    Resolved::Failed(Box::new(StateError::internal(format!(
        "looking up '{path}': {errno:?}"
    ))))
}

impl PrefetchServed for Served {
    fn repository(&self) -> &Arc<RepositoryContext> {
        &self.repository
    }

    fn state(&self) -> &Arc<State> {
        &self.state
    }

    fn superseded(&self) -> bool {
        Served::superseded(self)
    }
}

impl PrefetchHost for FuseFilesystem {
    type Served = Served;

    fn prefetch_tasks(&self) -> &PrefetchTasks {
        &self.prefetch
    }

    fn prefetch_served(&self) -> Arc<Served> {
        self.served()
    }

    fn read_context(&self) -> ReadContext<'_> {
        ReadContext::WhereNone(self.captured_context())
    }
}

impl FuseFilesystem {
    /// Builds the listing of a recorded directory, or of a recorded file's ancestors, as a
    /// lookup would, to resolve `recorded` as the mount serving `served` would.
    pub async fn resolve_recorded(&self, served: &Served, recorded: &RecordedPath) -> Resolved {
        if recorded.directory {
            return match self.listing_at_path(served, &recorded.path).await {
                Ok(Some(_)) => Resolved::Directory,
                Ok(None) => Resolved::Skipped,
                Err(errno) => lookup_failed(&recorded.path, errno),
            };
        }
        match self.entry_at_path(served, &recorded.path).await {
            Ok(Some(entry)) => {
                if entry.flags & entry_flags::IS_DIR == 0 {
                    Resolved::File(entry.address)
                } else {
                    Resolved::Skipped
                }
            }
            Ok(None) => Resolved::Skipped,
            Err(errno) => lookup_failed(&recorded.path, errno),
        }
    }
}

impl FuseFilesystem {
    /// Warms what `plan` names in one background task and returns at once
    /// ([`prefetch::start_in_background`]). [`Self::stop_prefetch`] cancels the task.
    pub fn start_prefetch(self: &Arc<Self>, plan: PrefetchPlan) {
        prefetch::start_in_background(self, plan, FuseFilesystem::resolve_recorded);
    }

    /// Cancels every warm-up running on this provider, as an unmount does.
    pub fn stop_prefetch(&self) {
        self.prefetch.stop();
    }

    /// Whether a warm-up started by [`Self::start_prefetch`] is still running.
    pub fn prefetch_running(&self) -> bool {
        self.prefetch.running()
    }

    /// Returns once no warm-up is running.
    pub async fn prefetch_finished(&self) {
        self.prefetch.finished().await;
    }
}
