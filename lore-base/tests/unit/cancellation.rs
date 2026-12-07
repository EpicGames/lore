// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore_base::cancellation::Cancellation;

mod child {
    use super::*;

    #[test]
    fn a_child_is_cancelled_with_its_parent_and_not_the_other_way() {
        let parent = Cancellation::new();
        let child = parent.child();
        child.cancel();
        assert!(child.is_cancelled());
        assert!(!parent.is_cancelled());

        let other = parent.child();
        parent.cancel();
        assert!(other.is_cancelled());
    }
}

mod cancel_on_drop {
    use super::*;

    #[test]
    fn dropping_the_guard_cancels() {
        let cancellation = Cancellation::new();
        drop(cancellation.clone().cancel_on_drop());
        assert!(cancellation.is_cancelled());
    }
}

mod cancelled {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn waiting_on_a_child_ends_when_its_parent_is_cancelled() {
        let parent = Cancellation::new();
        let waiting = parent.child().cancelled();
        parent.cancel();
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("the wait ends once the parent is cancelled");
    }

    #[tokio::test]
    async fn waiting_after_a_cancel_ends_at_once() {
        let cancellation = Cancellation::new();
        cancellation.cancel();
        tokio::time::timeout(Duration::from_secs(5), cancellation.cancelled())
            .await
            .expect("the wait ends at once");
    }

    #[tokio::test]
    async fn waiting_on_a_child_after_its_parent_is_cancelled_ends_at_once() {
        let parent = Cancellation::new();
        let child = parent.child();
        parent.cancel();
        tokio::time::timeout(Duration::from_secs(5), child.cancelled())
            .await
            .expect("the wait ends at once");
    }
}
