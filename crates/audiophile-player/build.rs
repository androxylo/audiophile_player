// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/audiophile-player.ico");
    println!("cargo:rerun-if-changed=audiophile-player.manifest");

    #[cfg(windows)]
    {
        if std::env::var_os("CARGO_CFG_TARGET_ENV").as_deref() == Some(std::ffi::OsStr::new("msvc"))
        {
            static_vcruntime::metabuild();
        }
        if std::env::var_os("CARGO_CFG_TARGET_OS").as_deref()
            == Some(std::ffi::OsStr::new("windows"))
        {
            let version = env!("CARGO_PKG_VERSION");
            let mut res = winresource::WindowsResource::new();
            res.set_icon("assets/audiophile-player.ico");
            res.set("ProductName", "Audiophile Player");
            res.set("FileDescription", "Audiophile Player");
            res.set("OriginalFilename", "audiophile-player.exe");
            res.set("InternalName", "audiophile-player");
            res.set(
                "LegalCopyright",
                "Copyright (C) 2026 androxylo (GPL-3.0-or-later)",
            );
            res.set("FileVersion", version);
            res.set("ProductVersion", version);
            res.set_manifest_file("audiophile-player.manifest");
            res.compile()
                .expect("failed to compile Windows resource (icon/version/manifest)");
        }
    }
}
