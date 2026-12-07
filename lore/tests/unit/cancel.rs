// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
mod token_table {
    use lore::cancel::MAX_TOKENS;
    use lore::cancel::TokenTable;
    use lore_base::cancellation::Cancellation;

    #[test]
    fn zero_is_never_a_token() {
        let mut table = TokenTable::default();
        let library = Cancellation::new();
        assert!(table.find(0).is_none());
        for _ in 0..3 {
            assert_ne!(table.create(&library), 0);
        }
        assert!(table.find(0).is_none());
    }

    #[test]
    fn cancelling_a_token_cancels_it_alone() {
        let mut table = TokenTable::default();
        let library = Cancellation::new();
        let first = table.create(&library);
        let second = table.create(&library);
        table.find(first).expect("the token exists").cancel();
        assert!(table.find(first).expect("the token exists").is_cancelled());
        assert!(!table.find(second).expect("the token exists").is_cancelled());
        assert!(!library.is_cancelled());
    }

    #[test]
    fn cancelling_the_library_cancels_every_token() {
        let mut table = TokenTable::default();
        let library = Cancellation::new();
        let token = table.create(&library);
        library.cancel();
        assert!(table.find(token).expect("the token exists").is_cancelled());
    }

    #[test]
    fn a_destroyed_token_matches_nothing() {
        let mut table = TokenTable::default();
        let library = Cancellation::new();
        let token = table.create(&library);
        let held = table.find(token).expect("the token exists").clone();
        table.destroy(token);
        assert!(table.find(token).is_none());
        table.destroy(token);
        let newer = table.create(&library);
        assert_ne!(newer, token, "the slot comes back with a newer generation");
        assert!(table.find(token).is_none());
        table.find(newer).expect("the token exists").cancel();
        assert!(
            !held.is_cancelled(),
            "the destroyed token's calls are not reached"
        );
    }

    #[test]
    fn a_value_never_created_matches_nothing() {
        let mut table = TokenTable::default();
        let library = Cancellation::new();
        assert!(table.find(1).is_none());
        let token = table.create(&library);
        assert!(table.find(token + 1).is_none());
        assert!(table.find(token + (1 << 16)).is_none());
        table.destroy(token + 1);
        assert!(table.find(token).is_some());
    }

    #[test]
    fn a_freed_slot_comes_back_after_every_slot_freed_before_it() {
        let mut table = TokenTable::default();
        let library = Cancellation::new();
        let first = table.create(&library);
        let second = table.create(&library);
        table.destroy(first);
        table.destroy(second);
        let reused = table.create(&library);
        assert_eq!(reused & 0xffff, first & 0xffff);
    }

    #[test]
    fn a_destroyed_handle_matches_again_only_after_its_slot_wraps() {
        let mut table = TokenTable::default();
        let library = Cancellation::new();
        let destroyed = table.create(&library);
        table.destroy(destroyed);
        for _ in 1..(1 << 16) {
            let token = table.create(&library);
            assert_ne!(token, destroyed);
            table.destroy(token);
        }
        assert_eq!(table.create(&library), destroyed);
    }

    #[test]
    fn creating_past_the_most_tokens_returns_zero() {
        let mut table = TokenTable::default();
        let library = Cancellation::new();
        for _ in 0..MAX_TOKENS {
            assert_ne!(table.create(&library), 0);
        }
        assert_eq!(table.create(&library), 0);
    }
}

mod api {
    use std::thread;

    use lore::cancel;

    #[test]
    fn cancel_and_destroy_in_every_order() {
        let cancelled_then_destroyed = cancel::create();
        cancel::cancel(cancelled_then_destroyed);
        let held = cancel::find(cancelled_then_destroyed).expect("the token exists");
        assert!(held.is_cancelled());
        cancel::destroy(cancelled_then_destroyed);
        assert!(cancel::find(cancelled_then_destroyed).is_none());

        let destroyed_then_cancelled = cancel::create();
        let held = cancel::find(destroyed_then_cancelled).expect("the token exists");
        cancel::destroy(destroyed_then_cancelled);
        cancel::cancel(destroyed_then_cancelled);
        assert!(!held.is_cancelled());

        let cancelled_twice = cancel::create();
        cancel::cancel(cancelled_twice);
        cancel::cancel(cancelled_twice);
        assert!(
            cancel::find(cancelled_twice)
                .expect("the token exists")
                .is_cancelled()
        );
        cancel::destroy(cancelled_twice);

        cancel::cancel(0);
        cancel::destroy(0);
    }

    #[test]
    fn tokens_are_created_cancelled_and_destroyed_from_several_threads() {
        let threads: Vec<_> = (0..8)
            .map(|_| {
                thread::spawn(|| {
                    for _ in 0..1000 {
                        let token = cancel::create();
                        assert_ne!(token, 0);
                        let held = cancel::find(token).expect("the token exists");
                        cancel::cancel(token);
                        assert!(held.is_cancelled());
                        cancel::destroy(token);
                        assert!(cancel::find(token).is_none());
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().expect("the thread runs to its end");
        }
    }

    /// A subscription's stop is a child token of what [`cancel::stopping`] gives for its call's
    /// token, so cancelling the token stops it.
    #[test]
    fn cancelling_a_token_stops_what_its_calls_stop_on() {
        let token = cancel::create();
        let stop = cancel::stopping(token).child_token();
        assert!(!stop.is_cancelled());
        cancel::cancel(token);
        assert!(stop.is_cancelled());
        cancel::destroy(token);
        assert!(
            !cancel::stopping(token).is_cancelled(),
            "a destroyed token gives the library's"
        );
    }

    #[test]
    fn a_token_cancelled_on_one_thread_is_cancelled_on_another() {
        let token = cancel::create();
        thread::spawn(move || cancel::cancel(token))
            .join()
            .expect("the thread runs to its end");
        assert!(
            cancel::find(token)
                .expect("the token exists")
                .is_cancelled()
        );
        cancel::destroy(token);
    }
}

mod c_api {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicU32;
    use std::sync::atomic::Ordering;

    use lore::interface::LoreStorageGetArgs;
    use lore::interface::lore_cancel;
    use lore::interface::lore_cancel_token_create;
    use lore::interface::lore_cancel_token_destroy;
    use lore::interface::lore_storage_get;
    use lore_base::error::Cancelled;
    use lore_base::error::InvalidArguments;
    use lore_error_set::FfiError;
    use lore_revision::event::LoreEvent;
    use lore_revision::interface::LoreEventCallbackConfig;
    use lore_revision::interface::LoreGlobalArgs;

    fn with_token(token: u32) -> LoreGlobalArgs {
        LoreGlobalArgs {
            cancel_token: token,
            ..Default::default()
        }
    }

    fn no_callback() -> LoreEventCallbackConfig {
        LoreEventCallbackConfig {
            user_context: 0,
            func: None,
        }
    }

    fn not_open() -> i32 {
        InvalidArguments {
            reason: String::new(),
        }
        .ffi_code()
    }

    #[test]
    fn a_token_cancelled_before_the_call_completes_it_as_cancelled() {
        let token = lore_cancel_token_create();
        lore_cancel(token);
        let args = LoreStorageGetArgs::default();
        assert_eq!(
            lore_storage_get(&with_token(token), &args, no_callback()),
            Cancelled.ffi_code()
        );
        assert_eq!(
            lore_storage_get(&with_token(token), &args, no_callback()),
            Cancelled.ffi_code(),
            "a token stays cancelled, and one token covers several calls"
        );
        lore_cancel_token_destroy(token);
    }

    /// The token the callback cancels, which one test sets.
    static CANCELLED_IN_CALLBACK: AtomicU32 = AtomicU32::new(0);
    static STATUSES: Mutex<Vec<i32>> = Mutex::new(Vec::new());

    unsafe extern "C" fn cancel_from_callback(event: &LoreEvent, _user_context: u64) {
        lore_cancel(CANCELLED_IN_CALLBACK.load(Ordering::Acquire));
        if let LoreEvent::Complete(data) = event {
            STATUSES.lock().unwrap().push(data.status);
        }
    }

    #[test]
    fn a_cancel_from_inside_the_callback_returns_and_the_call_completes() {
        let token = lore_cancel_token_create();
        CANCELLED_IN_CALLBACK.store(token, Ordering::Release);
        let callback = LoreEventCallbackConfig {
            user_context: 0,
            func: Some(cancel_from_callback),
        };
        let status = lore_storage_get(&with_token(token), &LoreStorageGetArgs::default(), callback);
        assert_eq!(status, not_open(), "a running call takes no cancel yet");
        assert_eq!(*STATUSES.lock().unwrap(), [status]);
        lore_cancel_token_destroy(token);
    }

    /// The token the running call carries, which its callback has another thread cancel and
    /// destroy.
    static CANCELLED_ELSEWHERE: AtomicU32 = AtomicU32::new(0);

    unsafe extern "C" fn cancel_and_destroy_on_another_thread(
        _event: &LoreEvent,
        _user_context: u64,
    ) {
        let token = CANCELLED_ELSEWHERE.swap(0, Ordering::AcqRel);
        if token != 0 {
            std::thread::spawn(move || {
                lore_cancel(token);
                lore_cancel_token_destroy(token);
            })
            .join()
            .expect("the other thread returns");
        }
    }

    #[test]
    fn a_token_cancelled_and_destroyed_on_another_thread_while_a_call_runs_leaves_it_be() {
        let token = lore_cancel_token_create();
        CANCELLED_ELSEWHERE.store(token, Ordering::Release);
        let callback = LoreEventCallbackConfig {
            user_context: 0,
            func: Some(cancel_and_destroy_on_another_thread),
        };
        let status = lore_storage_get(&with_token(token), &LoreStorageGetArgs::default(), callback);
        assert_eq!(status, not_open(), "a running call takes no cancel yet");
        assert_eq!(
            lore_storage_get(
                &with_token(token),
                &LoreStorageGetArgs::default(),
                no_callback()
            ),
            not_open(),
            "a destroyed token cancels nothing"
        );
    }
}
