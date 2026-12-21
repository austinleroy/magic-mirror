// Copyright 2024 Colin Marc <hi@colinmarc.com>
//
// SPDX-License-Identifier: BUSL-1.1

use std::{ffi::CString, path::PathBuf};

use xkbcommon::xkb;

fn main() {
    system_deps::Config::new().probe().unwrap();

    let out_dir = std::env::var("OUT_DIR")
        .map(std::path::PathBuf::from)
        .expect("OUT_DIR not set");

    // We need a keymap for the compositor, but it shouldn't affect much, since we
    // operate generally with physical keycodes and so do games. If this proves
    // limiting, we could allow the configuration of other virtual keyboards.
    let xkb_ctx = xkb::Context::new(0);
    save_keymap(
        &xkb_ctx,
        out_dir.join("keymaps/iso_us.txt").to_str().unwrap(),
        "",
        "pc105",
        "us",
        "",
        None,
    );
}

fn save_keymap(
    ctx: &xkb::Context,
    out_path: &str,
    rules: &str,
    model: &str,
    layout: &str,
    variant: &str,
    options: Option<&str>,
) {
    std::fs::create_dir_all(PathBuf::from(out_path).parent().unwrap())
        .expect("failed to create output directory");

    let keymap = xkb::Keymap::new_from_names(
        ctx,
        rules,
        model,
        layout,
        variant,
        options.map(|s| s.to_string()),
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
    .expect("failed to create keymap");

    let s = keymap.get_as_string(xkb::FORMAT_TEXT_V1);

    std::fs::write(out_path, CString::new(s).unwrap().to_bytes_with_nul())
        .expect("failed to write keymap bytes to file");
}
