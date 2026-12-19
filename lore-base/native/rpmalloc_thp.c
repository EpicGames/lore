// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

#include "rpmalloc/rpmalloc.h"

// Defined by a binary that invokes `lore_base::rpmalloc_enable_thp!()`, and absent from every other one. Hidden, so
// the static link resolves it, to the binary's definition or to null, and a shared library never binds it at load time.
extern const char LORE_RPMALLOC_ENABLE_THP __attribute__((weak, visibility("hidden")));

//! Returns non-zero if the binary defines LORE_RPMALLOC_ENABLE_THP.
int
lore_rpmalloc_thp_requested(void) {
    return &LORE_RPMALLOC_ENABLE_THP != 0;
}

//! Initializes rpmalloc with its default configuration and enable_thp set if the binary defines
//  LORE_RPMALLOC_ENABLE_THP, and does nothing otherwise. Must run before rpmalloc's first use, which initializes it
//  with its defaults and ignores a later configuration.
void
lore_rpmalloc_initialize(void) {
    if (!lore_rpmalloc_thp_requested())
        return;
    rpmalloc_config_t config = *rpmalloc_config();
    config.enable_thp = 1;
    rpmalloc_initialize_config(0, &config);
}

//! Returns the enable_thp of rpmalloc's configuration, which after its initialization is non-zero if its small page
//  spans use transparent huge pages.
int
lore_rpmalloc_thp_in_use(void) {
    return rpmalloc_config()->enable_thp;
}
