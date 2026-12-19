// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::env;
use std::path::Path;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let crate_dir = env::var("CARGO_MANIFEST_DIR").expect("No manifest dir set");
    let native_dir = Path::join(Path::new(&crate_dir), "native");

    let platform = env::var("CARGO_CFG_TARGET_OS").expect("No target OS set");
    let arch = env::var("CARGO_CFG_TARGET_ARCH").expect("No target arch set");
    let neoverse_512tvb = env::var("CARGO_FEATURE_NEOVERSE_512TVB").is_ok();

    let mut cc_base_builder = cc::Build::new();
    let cc_builder = cc_base_builder
        .cargo_metadata(true)
        .static_crt(true)
        .force_frame_pointer(false)
        .opt_level(3)
        .define("RPMALLOC_FIRST_CLASS_HEAPS", "1")
        // rpmalloc is used as an explicit allocator, not a process-wide malloc override.
        .define("ENABLE_OVERRIDE", "0")
        .includes(Some(native_dir.join("thirdparty")));

    if platform == "linux" && arch == "aarch64" && neoverse_512tvb {
        cc_builder.flag("-mcpu=neoverse-512tvb");
    }

    if cc_builder.get_compiler().is_like_msvc() {
        cc_builder.flag("/experimental:c11atomics");
        cc_builder.flag("/std:c11");
    }

    let rpmalloc_dir = native_dir.join("thirdparty").join("rpmalloc");
    println!("cargo:rerun-if-changed={}", rpmalloc_dir.display());
    let rpmalloc_thp = native_dir.join("rpmalloc_thp.c");
    println!("cargo:rerun-if-changed={}", rpmalloc_thp.display());
    let mut rpmalloc_builder = cc_builder.clone();
    rpmalloc_builder.file(rpmalloc_dir.join("rpmalloc.c"));
    if platform == "linux" || platform == "android" {
        rpmalloc_builder.file(rpmalloc_thp);
    }
    rpmalloc_builder.compile("rpmalloc");

    Ok(())
}
