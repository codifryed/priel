// SPDX-License-Identifier: GPL-3.0-or-later
//
// priel — hi-res terminal client for TIDAL
// Copyright (C) 2026 Guy Boldon
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <https://www.gnu.org/licenses/>.

//! Tells the linker where Homebrew keeps `libmpv` on macOS.
//!
//! `libmpv2-sys` asks for `-lmpv` and nothing more, which is enough on Linux,
//! where the library is on the default search path. Homebrew's library
//! directory is not, so a macOS build would fail to link. A build script and not
//! `.cargo/config.toml`, because `cargo install` ignores a project's config
//! file: this is what makes `cargo build` and `cargo install` work alike.
//! Cargo passes the search path on to the binary that finally links.

use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=HOMEBREW_PREFIX");
    // The target's OS, not the host's: `cfg!` here would describe the machine
    // running this script.
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if env::var_os("CARGO_FEATURE_LIBMPV").is_none() || target_os != "macos" {
        return;
    }
    if let Some(lib) = homebrew_lib() {
        println!("cargo:rustc-link-search=native={}", lib.display());
    }
}

/// `$HOMEBREW_PREFIX/lib` if `brew shellenv` set it, otherwise where Homebrew
/// installs by default for the target's architecture. Only an existing
/// directory: ld warns about a search path that is not there.
fn homebrew_lib() -> Option<PathBuf> {
    let prefix = env::var_os("HOMEBREW_PREFIX").map_or_else(
        || {
            let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
            PathBuf::from(if arch == "aarch64" {
                "/opt/homebrew"
            } else {
                "/usr/local"
            })
        },
        PathBuf::from,
    );
    let lib = prefix.join("lib");
    lib.is_dir().then_some(lib)
}
