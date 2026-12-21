// Copyright 2024 Colin Marc <hi@colinmarc.com>
//
// SPDX-License-Identifier: MIT

/// The font used for the overlay: JetBrains Mono Thin, subset to Latin-1 (the
/// only glyphs imgui rasterizes by default). It's licensed under the SIL Open
/// Font License; see LICENSES/OFL-1.1.txt.
pub const UI_FONT: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/fonts/JetBrainsMono-Thin.ttf"
));
