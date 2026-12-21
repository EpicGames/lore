# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""The DLLs `lore.exe` imports, which Windows loads before a command starts. The shell and user
interface libraries load others with them, so `lore.exe` loads them only when it calls into
them."""

import mmap
import struct
import sys

import pytest

ON_DEMAND = {"shell32.dll", "user32.dll"}


def static_imports(executable: str) -> set[str]:
    """The DLLs, in lower case, that the import directory of the PE32+ image `executable` names.
    A delay-loaded DLL is in the delay import directory instead, and isn't among them."""
    with (
        open(executable, "rb") as file,
        mmap.mmap(file.fileno(), 0, access=mmap.ACCESS_READ) as image,
    ):
        (pe,) = struct.unpack_from("<I", image, 0x3C)
        assert image[pe : pe + 4] == b"PE\0\0", "the file is a PE image"
        section_count, optional_size = struct.unpack_from("<2xH12xH", image, pe + 4)
        optional = pe + 24
        (magic,) = struct.unpack_from("<H", image, optional)
        assert magic == 0x20B, "the image is PE32+"
        (import_directory,) = struct.unpack_from("<I", image, optional + 120)
        sections = [
            struct.unpack_from("<4I", image, optional + optional_size + 40 * index + 8)
            for index in range(section_count)
        ]

        def file_offset(address: int) -> int:
            for virtual_size, start, raw_size, raw_offset in sections:
                if start <= address < start + max(virtual_size, raw_size):
                    return raw_offset + address - start
            raise AssertionError(f"address {address:#x} is in no section")

        names = set()
        descriptor = file_offset(import_directory)
        while any(fields := struct.unpack_from("<5I", image, descriptor)):
            name = file_offset(fields[3])
            names.add(image[name : image.find(b"\0", name)].decode("ascii").lower())
            descriptor += 20
        return names


@pytest.mark.smoke
@pytest.mark.skipif(
    sys.platform != "win32", reason="reads the imports of a Windows executable"
)
def test_lore_imports_neither_shell32_nor_user32(lore_executable_path):
    imports = static_imports(lore_executable_path)
    assert "kernel32.dll" in imports, (
        "the import directory lists the DLLs every command needs"
    )
    assert not imports & ON_DEMAND, (
        "lore.exe loads shell32 and user32 only when it calls them"
    )
