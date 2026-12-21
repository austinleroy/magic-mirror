# Build footprint backlog

Remaining opportunities to reduce build time, build dependencies, and install footprint. Each item lists what to change, why, and what to watch out for. The quick wins (removing unused dependencies, precompiling shaders, dropping `nasm`) are already done.

## Medium effort

### Replace `font-kit` in the client with an embedded font

- **Where:** `mm-client/src/font.rs`, `import_imgui_font` in `mm-client/src/render.rs`, and `mm-client/Cargo.toml`.
- **Why:** `font-kit` is only used to find one system font for the imgui overlay. It brings in FreeType and Fontconfig (`yeslogic-fontconfig-sys`, `freetype`) on Linux and Core Text on macOS, so Linux builds need `libfontconfig-dev` and `libfreetype-dev`.
- **How:** Embed a small open-licensed monospace or sans font (for example, an OFL font) with `include_bytes!` and pass it to imgui with `FontSource::TtfData`. Then remove `font-kit`, and remove `libfontconfig-dev`/`libfreetype-dev` from CI and the docs.
- **Watch out for:** The binary grows by the font size (about 100–300 KB). Add the font's license under `LICENSES/`.

### Make the repository a Cargo workspace

- **Where:** a new root `Cargo.toml` with `mm-server`, `mm-client`, `mm-client-common`, `mm-protocol`, `mm-docgen`, and possibly `test-apps` as members.
- **Why:** Each crate currently has its own `Cargo.lock` and `target/` directory, so shared heavy dependencies (BoringSSL, libopus, prost) build separately for each one.
- **How:**
  - Add the workspace and merge the lock files.
  - Move the `[patch.crates-io]` sections into the root manifest (patches only apply at the workspace root).
  - Update CI `rust-cache` workspaces and the `cd <crate> && cargo ...` steps.
  - Also make `mm-client-common` use `quiche` with the `boringssl-boring-crate` feature like the server, and pin one `quiche` version (the client resolves 0.23.2, the server 0.23.4). Otherwise the client still builds its own vendored BoringSSL.
- **Watch out for:** Licenses differ by crate (BUSL-1.1 for the server, MIT for the others), which is fine in one workspace but worth keeping visible. Merging lock files will unify some dependency versions, so test the client and server afterwards.

### Replace Bevy in `test-apps`

- **Where:** `test-apps/bin/latency.rs` and `test-apps/bin/cursorlock.rs`, and `test-apps/Cargo.toml`.
- **Why:** Bevy 0.15 accounts for most of the ~450 packages in `test-apps/Cargo.lock`. That includes a second graphics stack (wgpu, naga), plus duplicate `winit` (0.29/0.30), `ash` (0.37/0.38), and `glam` (0.27/0.29) versions. The two programs are small (about 4 KB and 6 KB of source).
- **How:** Rewrite them with `winit` + `ash`, reusing the setup in `test-apps/bin/color.rs`. Precompile any new shaders with `compile-shaders.sh`.
- **Watch out for:** These are developer-only tools (not built in CI or released), so this only helps people who build the test apps.

## Bigger changes

### Replace `quiche` + BoringSSL with `quinn` + `rustls`

- **Where:**
  - Server: `mm-server/src/server.rs` (connection handling and `self_signed_tls_ctx`), `mm-server/src/server/stream.rs`, `mm-server/src/server/sendmmsg.rs`.
  - Client: `mm-client-common/src/conn.rs`.
  - Both `Cargo.toml` files.
- **Why:** BoringSSL is the largest native (C/C++) build left. It is compiled with cmake for both the server (`boring` crate) and the client (`quiche` vendored), and it's why `cmake` is still a build requirement. `quinn` is pure Rust, and `rustls` can use the `ring` crypto library that is already a dependency.
- **How:** Port the connection and stream code to `quinn` (or `quinn-proto` for the same sans-IO style `quiche` uses with `mio`). Keep the protocol in `mm-protocol` unchanged.
- **Watch out for:**
  - `mm-client-common` is also used by the macOS SwiftUI client through UniFFI, so its public API should stay stable.
  - Check latency, stream prioritization, datagram/FEC behavior (`raptorq`), and the custom `sendmmsg` batching path, since `quinn` has its own UDP batching.
  - The self-signed certificate setup moves from `boring` to `rcgen` + `rustls`.

### Decode client video without FFmpeg

- **Where:** `mm-client/src/video.rs` and `mm-client/Cargo.toml` (`ffmpeg-next`, `ffmpeg-sys-next`).
- **Why:** The client links the system FFmpeg libraries, which are a large runtime dependency and complicate installing the client on different distros and architectures. Building `ffmpeg-sys-next` also needs `bindgen` and libclang.
- **How:**
  - Decode H.264/H.265 with Vulkan Video, mirroring the server's Vulkan Video encoder.
  - On macOS, use VideoToolbox, since MoltenVK doesn't expose Vulkan Video.
  - Consider keeping FFmpeg as an optional software-decode fallback feature for GPUs without Vulkan Video decode.
- **Watch out for:** This is a large change: bitstream parsing (SPS/PPS/slice headers), DPB management, and per-platform decoders. Driver support for Vulkan Video decode varies.
