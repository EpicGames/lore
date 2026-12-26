// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The SWFS provider's part of the background warm-up ([`crate::fs::prefetch`]): what its mount
//! serves, and a recorded path resolved through the tree the mount's callbacks answer from.

use std::sync::Arc;

use crate::fs::prefetch;
use crate::fs::prefetch::PrefetchHost;
use crate::fs::prefetch::PrefetchServed;
use crate::fs::prefetch::PrefetchTasks;
use crate::fs::prefetch::ReadContext;
use crate::fs::prefetch::Resolved;
use crate::fs::swfs::api_interface::SwfsInterface;
use crate::fs::swfs::filesystem::cache_contents;
use crate::fs::swfs::served_tree::Served;
use crate::fs::swfs::served_tree::ServedTree;
use crate::lore_debug;
use crate::repository::RepositoryContext;
use crate::repository::prefetch::PrefetchPlan;
use crate::repository::prefetch::RecordedPath;
use crate::state::State;

/// What an SWFS mount served when a warm-up of it started: the tree its callbacks answer from,
/// and the parent's revision in it.
pub struct ServedRevision {
    mount: Arc<SwfsInterface>,
    tree: Arc<ServedTree>,
    state: Arc<State>,
    /// Answers whether something has superseded the warm-up
    /// ([`PrefetchServed::superseded`]).
    superseded: fn(&ServedRevision) -> bool,
}

impl ServedRevision {
    /// Whether the mount has since come to serve another revision. A thaw that loads the same
    /// revision again, as a status ends with, supersedes nothing.
    fn swapped_out(&self) -> bool {
        self.mount
            .resources()
            .current_read_state()
            .is_none_or(|current| current.revision() != self.state.revision())
    }
}

impl PrefetchServed for ServedRevision {
    fn repository(&self) -> &Arc<RepositoryContext> {
        self.tree.repository()
    }

    fn state(&self) -> &Arc<State> {
        &self.state
    }

    fn superseded(&self) -> bool {
        (self.superseded)(self)
    }
}

/// A warm-up of one SWFS mount, of what it served when the warm-up started.
pub struct SwfsPrefetch {
    served: Arc<ServedRevision>,
}

impl PrefetchHost for SwfsPrefetch {
    type Served = ServedRevision;

    fn prefetch_tasks(&self) -> &PrefetchTasks {
        self.served.mount.prefetch_tasks()
    }

    fn prefetch_served(&self) -> Arc<ServedRevision> {
        self.served.clone()
    }

    fn read_context(&self) -> ReadContext<'_> {
        ReadContext::Replacing(self.served.mount.resources().context())
    }
}

impl SwfsPrefetch {
    /// Resolves the path as the mount's callbacks do, across links and layers, leaving out what
    /// the view excludes and what the working tree leaves absent. A recorded directory is listed,
    /// as `fill_dir_begin` lists it. A file a link or layer serves is fetched here, through the
    /// repository that serves it, as the task fetches through the parent's alone.
    pub async fn resolve_recorded(
        &self,
        served: &ServedRevision,
        recorded: &RecordedPath,
    ) -> Resolved {
        let resources = served.mount.resources();
        let path = &recorded.path;
        let at_path = match served.tree.resolve(path).await {
            Ok(Some(at_path)) => at_path,
            Ok(None) => return Resolved::Skipped,
            Err(error) => return Resolved::Failed(Box::new(error)),
        };
        if at_path.is_directory() != recorded.directory || resources.hides(path, recorded.directory)
        {
            return Resolved::Skipped;
        }
        if recorded.directory {
            return match served.tree.children(path).await {
                Ok(Some(_)) => Resolved::Directory,
                Ok(None) => Resolved::Skipped,
                Err(error) => Resolved::Failed(Box::new(error)),
            };
        }
        match at_path {
            Served::Node {
                node, mount: None, ..
            } => Resolved::File(node.address),
            Served::Node {
                repository, node, ..
            } => match cache_contents(&repository, node.address).await {
                Ok(bytes) => Resolved::Fetched(bytes),
                Err(error) => Resolved::FetchFailed(Box::new(error)),
            },
            Served::Leading => Resolved::Skipped,
        }
    }
}

impl SwfsInterface {
    /// Warms what `plan` names of what the mount serves, in one background task, and returns at
    /// once ([`prefetch::start_in_background`]). Closing the mount cancels the task. A mount that
    /// serves no revision starts none.
    pub fn start_prefetch(self: &Arc<Self>, plan: PrefetchPlan) {
        match self.prefetch_host() {
            Some(host) => {
                prefetch::start_in_background(&host, plan, SwfsPrefetch::resolve_recorded);
            }
            None => lore_debug!("SWFS mount serves no revision to prefetch"),
        }
    }

    /// A warm-up of what the mount serves at the call, or `None` where it serves no revision.
    #[lore_macro::test_pub]
    fn prefetch_host(self: &Arc<Self>) -> Option<Arc<SwfsPrefetch>> {
        self.prefetch_host_of(ServedRevision::swapped_out)
    }

    /// A warm-up of the revision `revision` that goes on once the mount serves another, or
    /// `None` where the mount does not serve `revision` at the call. Closing the mount cancels
    /// it.
    pub fn prefetch_host_serving(
        self: &Arc<Self>,
        revision: lore_base::types::Hash,
    ) -> Option<Arc<SwfsPrefetch>> {
        self.prefetch_host_of(|_| false)
            .filter(|host| host.served.state.revision() == revision)
    }

    /// A warm-up of what the mount serves at the call, which `superseded` answers for whether
    /// something has superseded.
    fn prefetch_host_of(
        self: &Arc<Self>,
        superseded: fn(&ServedRevision) -> bool,
    ) -> Option<Arc<SwfsPrefetch>> {
        let tree = self.resources().served_tree();
        let state = tree.current().cloned()?;
        let served = Arc::new(ServedRevision {
            mount: self.clone(),
            tree,
            state,
            superseded,
        });
        Some(Arc::new(SwfsPrefetch { served }))
    }
}
