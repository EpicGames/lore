# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""The thread-local storage of `liblore`, which a process that loads the library after it starts
must fit in glibc's static TLS."""

import os
import struct
import sys

import pytest
from artifact_variant import EXPECTS_TEST_UTIL, built_with_test_util

# `liblore` holds initial-exec TLS (rpmalloc's), so glibc places its whole TLS block in the static
# TLS it keeps for libraries loaded after start. TLS_BUDGET is the most the block may hold,
# whichever features the library is built with: the 944 bytes of a build without `test-util`, and
# 128 for what `test-util` adds, whose thread-locals each crate keeps behind one.
TLS_BUDGET = 944 + 128

PT_TLS = 7


def tls_size(path: str) -> int:
    """The size in memory of the TLS segment of the 64-bit little-endian ELF file at `path`, 0
    where it has none."""
    with open(path, "rb") as f:
        header = f.read(64)
        assert header[:4] == b"\x7fELF" and header[4] == 2 and header[5] == 1
        (phoff,) = struct.unpack_from("<Q", header, 0x20)
        phentsize, phnum = struct.unpack_from("<HH", header, 0x36)
        f.seek(phoff)
        table = f.read(phentsize * phnum)
    for i in range(phnum):
        p_type, _, _, _, _, _, p_memsz, _ = struct.unpack_from(
            "<IIQQQQQQ", table, i * phentsize
        )
        if p_type == PT_TLS:
            return p_memsz
    return 0


@pytest.mark.smoke
@pytest.mark.skipif(sys.platform != "linux", reason="glibc's static TLS is Linux's")
def test_liblore_fits_its_tls_budget(lore_library_path):
    if os.environ.get(EXPECTS_TEST_UTIL):
        assert built_with_test_util(lore_library_path), lore_library_path
    assert tls_size(lore_library_path) <= TLS_BUDGET
