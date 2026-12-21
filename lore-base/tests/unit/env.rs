// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore_base::env::reads_as_off;

/// `0`, `false`, `no` and `off` read as off, in upper or lower case and with surrounding white
/// space: the obvious way to turn something off must not turn it on.
#[test]
fn the_words_for_off_read_as_off() {
    for off in [
        "0", "false", "no", "off", "OFF", "False", "No", " 0 ", "\toff\n",
    ] {
        assert!(reads_as_off(off), "{off:?} reads as off");
    }
}

/// Every other value, a blank one included, doesn't read as off.
#[test]
fn other_values_do_not_read_as_off() {
    for value in [
        "", "  ", "1", "true", "yes", "on", "anything", "00", "of", "disabled",
    ] {
        assert!(!reads_as_off(value), "{value:?} doesn't read as off");
    }
}
