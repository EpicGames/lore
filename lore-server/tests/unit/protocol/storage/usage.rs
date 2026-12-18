// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::time::Duration;

use lore_base::types::Fragment;
use lore_base::types::FragmentFlags;
use lore_revision::lore::RepositoryId;
use lore_server::hooks::HookContext;
use lore_server::hooks::HookDispatcher;
use lore_server::hooks::HookPoint;
use lore_server::hooks::context::*;
use lore_server::protocol::storage::usage::*;
use rand::random;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::util::hook_recorder::next_context;
use crate::util::hook_recorder::post_recording_dispatcher;
use crate::util::hook_recorder::usage_recording_dispatcher;

/// The report interval of the windows these tests open, longer than any test runs unless it
/// waits for a periodic report.
const HOUR: Duration = Duration::from_secs(3600);

fn identity(repository: RepositoryId, correlation_id: &str) -> UsageWindowIdentity {
    UsageWindowIdentity {
        repository,
        user: "alice".into(),
        user_agent: Some(Arc::from("lore-test/1.0")),
        correlation_id: correlation_id.into(),
        protocol: STORAGE_PROTOCOL_LORE_STORAGE,
    }
}

fn open(dispatcher: &Arc<HookDispatcher>, correlation_id: &str) -> OpenUsageWindow {
    UsageWindow::open(dispatcher, || identity(random(), correlation_id))
        .expect("a StorageUsage hook is registered")
}

fn leaf(size_content: u64) -> Fragment {
    Fragment {
        size_content,
        ..Fragment::default()
    }
}

fn fragment_list(size_content: u64) -> Fragment {
    Fragment {
        size_content,
        flags: FragmentFlags::PayloadFragmented.bits(),
        ..Fragment::default()
    }
}

/// The eight totals of a report, in the order of the `StorageUsage` totals table.
fn totals(ctx: &HookContext) -> [Option<&str>; 8] {
    [
        METADATA_GET_COUNT,
        METADATA_GET_PAYLOAD_BYTES,
        METADATA_GET_LEAF_CONTENT_BYTES,
        METADATA_PUT_COUNT,
        METADATA_PUT_PAYLOAD_BYTES,
        METADATA_PUT_LEAF_CONTENT_BYTES,
        METADATA_LEAF_PUT_COUNT,
        METADATA_COPY_COUNT,
    ]
    .map(|key| ctx.get_metadata(key))
}

async fn report(contexts: &mut UnboundedReceiver<HookContext>) -> HookContext {
    next_context(contexts).await
}

mod open {
    use super::*;

    #[tokio::test]
    async fn opens_nothing_without_a_storage_usage_hook() {
        let (dispatcher, _received) = post_recording_dispatcher(&[HookPoint::Lock]);
        let mut identified = false;

        let window = UsageWindow::open(&dispatcher, || {
            identified = true;
            identity(random(), "corr")
        });

        assert!(window.is_none());
        assert!(!identified, "no identity is built without a hook");
    }
}

mod drop {
    use super::*;

    #[tokio::test]
    async fn reports_the_totals_once_the_window_drops() {
        let (dispatcher, mut contexts) = usage_recording_dispatcher(HOUR);
        let repository = random::<RepositoryId>();
        let open = UsageWindow::open(&dispatcher, || identity(repository, "corr"))
            .expect("a StorageUsage hook is registered");
        let window = open.window();

        window.record_get(&leaf(100), 40);
        window.record_get(&fragment_list(5000), 64);
        window.record_put(PutCounts::of(&leaf(300), 120));
        window.record_put(PutCounts::of(&leaf(10), 10));
        window.record_put(PutCounts::of(&fragment_list(9000), 96));
        window.record_copy();
        window.record_copy();
        drop(open);

        let ctx = report(&mut contexts).await;
        assert_eq!(ctx.hook_point(), HookPoint::StorageUsage);
        assert_eq!(ctx.repository(), repository);
        assert_eq!(ctx.user(), Some("alice"));
        assert_eq!(ctx.user_agent(), Some("lore-test/1.0"));
        assert_eq!(ctx.correlation_id(), "corr");
        assert_eq!(ctx.branch(), None);
        assert_eq!(
            ctx.get_metadata(METADATA_STORAGE_PROTOCOL),
            Some(STORAGE_PROTOCOL_LORE_STORAGE)
        );
        // Content bytes count leaves only: a fragment list's content spans its leaves.
        assert_eq!(
            totals(&ctx),
            [
                Some("2"),
                Some("104"),
                Some("100"),
                Some("3"),
                Some("226"),
                Some("310"),
                Some("2"),
                Some("2"),
            ]
        );
    }

    #[tokio::test]
    async fn a_window_that_counted_nothing_reports_nothing() {
        let (dispatcher, mut contexts) = usage_recording_dispatcher(HOUR);

        drop(open(&dispatcher, "empty"));
        let counted = open(&dispatcher, "counted");
        counted.window().record_copy();
        drop(counted);

        assert_eq!(report(&mut contexts).await.correlation_id(), "counted");
    }

    #[tokio::test]
    async fn an_operation_holding_the_window_counts_in_the_final_report() {
        let (dispatcher, mut contexts) = usage_recording_dispatcher(HOUR);
        let window = open(&dispatcher, "corr");
        let in_flight = window.window().clone();

        drop(window);
        in_flight.record_copy();
        drop(in_flight);

        let ctx = report(&mut contexts).await;
        assert_eq!(ctx.get_metadata(METADATA_COPY_COUNT), Some("1"));
    }
}

mod report_periodically {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn reports_each_interval_what_it_counted_since_the_previous_report() {
        let (dispatcher, mut contexts) = usage_recording_dispatcher(Duration::from_secs(10));
        let window = open(&dispatcher, "corr");

        window.window().record_copy();
        window.window().record_copy();
        let first = report(&mut contexts).await;
        window.window().record_put(PutCounts::of(&leaf(7), 7));
        // The final report runs on the core runtime, whose clock the paused one doesn't drive.
        tokio::time::resume();
        drop(window);
        let last = report(&mut contexts).await;

        assert_eq!(first.get_metadata(METADATA_COPY_COUNT), Some("2"));
        assert_eq!(first.get_metadata(METADATA_PUT_COUNT), Some("0"));
        assert_eq!(last.get_metadata(METADATA_COPY_COUNT), Some("0"));
        assert_eq!(last.get_metadata(METADATA_PUT_COUNT), Some("1"));
    }

    #[tokio::test(start_paused = true)]
    async fn skips_an_interval_that_counted_nothing() {
        let (dispatcher, mut contexts) = usage_recording_dispatcher(Duration::from_secs(10));
        let window = open(&dispatcher, "corr");

        tokio::time::sleep(Duration::from_secs(25)).await;
        window.window().record_copy();
        let ctx = report(&mut contexts).await;

        // The first two intervals counted nothing, so the first report is the third's.
        assert_eq!(ctx.get_metadata(METADATA_COPY_COUNT), Some("1"));
        drop(window);
    }

    #[tokio::test(start_paused = true)]
    async fn stops_as_the_window_ends_while_an_operation_still_holds_it() {
        let (dispatcher, mut contexts) = usage_recording_dispatcher(Duration::from_secs(10));
        let window = open(&dispatcher, "corr");
        let in_flight = window.window().clone();

        in_flight.record_copy();
        drop(window);
        tokio::time::sleep(Duration::from_secs(25)).await;
        in_flight.record_copy();
        // The final report runs on the core runtime, whose clock the paused one doesn't drive.
        tokio::time::resume();
        drop(in_flight);

        // One report holds both copies: no interval reported after the window ended.
        let ctx = report(&mut contexts).await;
        assert_eq!(ctx.get_metadata(METADATA_COPY_COUNT), Some("2"));
    }
}
