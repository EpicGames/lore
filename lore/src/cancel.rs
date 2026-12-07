// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Cancel tokens, and the library's cancellation that shutdown cancels.
//!
//! A token handle names a slot of the token table and the slot's generation. The low
//! [`SLOT_BITS`] bits hold the slot's index plus one, so zero is never a token, and the high bits
//! the generation, which a destroy advances. A freed slot is taken again only once every slot freed
//! before it has been, so a destroyed handle matches a newer token only after its slot has been
//! created and destroyed 65536 times.
use std::collections::VecDeque;
use std::sync::LazyLock;

use lore_base::cancellation::Cancellation;
pub use lore_revision::interface::LoreCancelToken;
use parking_lot::Mutex;

/// The bits of a handle that hold its slot's index plus one.
const SLOT_BITS: u32 = 16;

/// The most tokens that exist at once.
#[lore_macro::test_pub]
const MAX_TOKENS: usize = (1 << SLOT_BITS) - 1;

struct Slot {
    generation: u16,
    /// The token's cancellation, `None` while the slot is free.
    cancellation: Option<Cancellation>,
}

/// The tokens that exist, by slot.
#[lore_macro::test_pub]
#[derive(Default)]
struct TokenTable {
    slots: Vec<Slot>,
    /// The free slots, oldest freed first.
    free: VecDeque<u16>,
    /// Set once shutdown has ended the library, after which no token is created.
    ended: bool,
}

impl TokenTable {
    /// Creates a token whose cancellation is a child of `parent`, or returns zero once the table
    /// has ended or [`MAX_TOKENS`] tokens exist.
    #[lore_macro::test_pub]
    fn create(&mut self, parent: &Cancellation) -> LoreCancelToken {
        if self.ended {
            return 0;
        }
        let index = match self.free.pop_front() {
            Some(index) => usize::from(index),
            None if self.slots.len() < MAX_TOKENS => {
                self.slots.push(Slot {
                    generation: 0,
                    cancellation: None,
                });
                self.slots.len() - 1
            }
            None => return 0,
        };
        let slot = &mut self.slots[index];
        slot.cancellation = Some(parent.child());
        (u32::from(slot.generation) << SLOT_BITS) | (index as u32 + 1)
    }

    /// The cancellation of `token`, `None` for zero, a destroyed token and a value never created.
    #[lore_macro::test_pub]
    fn find(&self, token: LoreCancelToken) -> Option<&Cancellation> {
        let index = (token & ((1 << SLOT_BITS) - 1)).checked_sub(1)? as usize;
        let generation = (token >> SLOT_BITS) as u16;
        let slot = self.slots.get(index)?;
        if slot.generation == generation {
            slot.cancellation.as_ref()
        } else {
            None
        }
    }

    /// Destroys `token`, freeing its slot. Does nothing for a token [`Self::find`] does not find.
    #[lore_macro::test_pub]
    fn destroy(&mut self, token: LoreCancelToken) {
        if self.find(token).is_none() {
            return;
        }
        let index = (token & ((1 << SLOT_BITS) - 1)) as usize - 1;
        let slot = &mut self.slots[index];
        slot.cancellation = None;
        slot.generation = slot.generation.wrapping_add(1);
        self.free.push_back(index as u16);
    }
}

static TOKENS: LazyLock<Mutex<TokenTable>> = LazyLock::new(Mutex::default);

/// The library's cancellation: every token's is a child of it, and so is the cancellation of a
/// call made without a token. Shutdown cancels it.
static LIBRARY: LazyLock<Cancellation> = LazyLock::new(Cancellation::new);

/// The library's cancellation, which shutdown cancels.
pub(crate) fn library_cancellation() -> &'static Cancellation {
    &LIBRARY
}

/// Creates a token, or returns zero once the library has ended or [`MAX_TOKENS`] tokens exist.
pub fn create() -> LoreCancelToken {
    TOKENS.lock().create(&LIBRARY)
}

/// The cancellation of `token`, as [`TokenTable::find`] finds it.
#[lore_macro::test_pub]
fn find(token: LoreCancelToken) -> Option<Cancellation> {
    if token == 0 {
        return None;
    }
    TOKENS.lock().find(token).cloned()
}

/// Cancels every call that carries `token`. Does nothing for a token [`find`] does not find.
///
/// The table's lock is held only for the lookup, not while the cancel wakes its waiters.
pub fn cancel(token: LoreCancelToken) {
    if let Some(cancellation) = find(token) {
        cancellation.cancel();
    }
}

/// Destroys `token`. Calls that carry it run on, and no longer take a cancel from it.
pub fn destroy(token: LoreCancelToken) {
    TOKENS.lock().destroy(token);
}

/// Whether `token` is a token that has been cancelled.
pub(crate) fn token_cancelled(token: LoreCancelToken) -> bool {
    token != 0
        && TOKENS
            .lock()
            .find(token)
            .is_some_and(Cancellation::is_cancelled)
}

/// The cancellation that stops a call that carries `token`: the token's, or the library's where
/// [`find`] finds no token.
#[lore_macro::test_pub]
pub(crate) fn stopping(token: LoreCancelToken) -> Cancellation {
    find(token).unwrap_or_else(|| LIBRARY.clone())
}

/// Destroys every token, and creates none from then on.
pub(crate) fn end() {
    let mut table = TOKENS.lock();
    *table = TokenTable {
        ended: true,
        ..TokenTable::default()
    };
}
