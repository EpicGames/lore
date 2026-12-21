// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A sweep that stops a sync at each place it checks, for the sync tests whose fixtures live in
//! this binary.

use std::collections::BTreeMap;
use std::panic::Location;

use lore_base::cancellation::test_util;
use lore_base::runtime::LORE_CONTEXT;
use lore_revision::revision::sync::SyncError;
use lore_revision::runtime::Cancellation;

use crate::helper::cancellable_test_execution;

/// How many times the sweep tries to stop the sync at a site it has not stopped it at.
const PASSES: usize = 3;

/// Sweeps the sync `run` makes: counts where it checks run to its end, then stops it once at each
/// of those sites, with `setup` before every run. A run the cancel stops is handed to `stopped`
/// with the name of its site, and a run the cancel did not stop, its site in a stretch that takes
/// no cancel, to `finished`. Answers each site with whether the cancel there stopped the sync, and
/// fails where a site never took the cancel, or the sync fails otherwise.
pub(crate) async fn sweep_sync(
    setup: impl AsyncFn(),
    run: impl AsyncFn() -> Result<(), SyncError>,
    stopped: impl AsyncFn(String),
    finished: impl AsyncFn(String),
) -> BTreeMap<String, bool> {
    setup().await;
    let counted = Cancellation::new();
    let counting = test_util::start_sweep(&counted, 0);
    let ran = LORE_CONTEXT
        .scope(cancellable_test_execution(counted), run())
        .await;
    test_util::end_sweep(&counting);
    ran.expect("the sync succeeds");
    let sites: BTreeMap<String, &'static Location<'static>> = counting
        .sites()
        .into_iter()
        .map(|site| (site.to_string(), site))
        .collect();
    assert!(!sites.is_empty(), "the sync checks");

    let mut took = BTreeMap::new();
    for _ in 0..PASSES {
        for (name, &site) in &sites {
            if took.contains_key(name) {
                continue;
            }
            setup().await;
            let call = Cancellation::new();
            let sweep = test_util::start_sweep_at(&call, site);
            let ran = LORE_CONTEXT
                .scope(cancellable_test_execution(call), run())
                .await;
            test_util::end_sweep(&sweep);
            if sweep.stopped_at().is_none() {
                ran.expect("a sync not stopped succeeds");
                continue;
            }
            match ran {
                Err(err) if err.is_cancelled() => {
                    stopped(name.clone()).await;
                    took.insert(name.clone(), true);
                }
                Ok(()) => {
                    finished(name.clone()).await;
                    took.insert(name.clone(), false);
                }
                Err(err) => panic!("the sync stopped at {name} fails otherwise: {err:?}"),
            }
        }
        if took.len() == sites.len() {
            break;
        }
    }
    let never: Vec<&String> = sites
        .keys()
        .filter(|name| !took.contains_key(*name))
        .collect();
    assert!(never.is_empty(), "never stopped at {never:#?}");
    took
}
