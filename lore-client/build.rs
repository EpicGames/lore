// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#![allow(clippy::disallowed_macros)]
use std::error::Error;

include!("../build-helper.rs");

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=build.rs");

    // Compile metadata into lore.exe for Windows
    if std::env::var("CARGO_CFG_TARGET_OS").unwrap() == "windows" {
        // Hack around EXE and DLL having the same file name for PDB file
        let profile_dir = profile_dir();
        println!("cargo:rustc-link-arg-bins=/PDB:{profile_dir}\\lore.exe.pdb");

        // The SWFS library imports from user32, which loads gdi32 and more with it at the start of
        // every command. Delay-loaded, user32 loads on the first call into it.
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:user32.dll");
        println!("cargo:rustc-link-arg-bins=delayimp.lib");

        // Create WindowsResource with defaults from the crate
        let mut winres = winresource::WindowsResource::new();

        // Set language to en-US
        winres.set_language(0x0409);

        // The icon of the Lore desktop application, at the sizes Windows shows an executable's
        // icon in.
        println!("cargo:rerun-if-changed=assets/lore.ico");
        winres.set_icon("assets/lore.ico");

        winres.compile().unwrap();
    }

    Ok(())
}
