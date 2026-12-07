// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Mutex;

use lore_revision::event::LoreEndEventData;
use lore_revision::event::LoreEvent;
use lore_revision::relay::deliver;
use lore_revision::relay::in_callback;

#[test]
fn the_thread_is_in_a_callback_only_while_one_runs() {
    let seen = Mutex::new(None);
    let callback = |_: &LoreEvent| *seen.lock().unwrap() = Some(in_callback());
    assert!(!in_callback());
    deliver(&callback, &LoreEvent::End(LoreEndEventData::default()));
    assert_eq!(*seen.lock().unwrap(), Some(true));
    assert!(!in_callback());
}

#[test]
fn a_delivery_from_inside_a_callback_leaves_the_thread_in_it() {
    let after_inner = Mutex::new(None);
    let inner = |_: &LoreEvent| {};
    let outer = |event: &LoreEvent| {
        deliver(&inner, event);
        *after_inner.lock().unwrap() = Some(in_callback());
    };
    deliver(&outer, &LoreEvent::End(LoreEndEventData::default()));
    assert_eq!(*after_inner.lock().unwrap(), Some(true));
    assert!(!in_callback());
}
