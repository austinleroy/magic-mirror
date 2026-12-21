# Build footprint backlog

Remaining opportunities to reduce build time, build dependencies, and install footprint. Each item lists what to change, why, and what to watch out for. Already done: removing unused dependencies, precompiling shaders, dropping `nasm`, embedding the overlay font, making the repository a Cargo workspace, and replacing Bevy in `test-apps`.

## Medium effort

### Bring `test-apps` into the workspace

- **Where:** `test-apps/bin/color.rs`, `test-apps/src/lib.rs`, `test-apps/Cargo.toml`, and the root `Cargo.toml` (`exclude`).
- **Why:** `test-apps` is excluded from the workspace and keeps its own `Cargo.lock`, because `color-test` uses a patched imgui 0.11 (`colinmarc/imgui-rs`). `imgui-sys` declares `links = "imgui"`, so it can't share a lock file with `mm-client`'s imgui 0.12.
- **How:**
  - Port `color.rs` to the versions `mm-client` uses: imgui 0.12, `imgui-winit-support` 0.13, `imgui-rs-vulkan-renderer` 1.16, ash 0.38, and winit 0.30.
  - Port the shared presenter in `test-apps/src/lib.rs` to ash 0.38 and winit 0.30 as well.
  - Drop the imgui `[patch.crates-io]`, add `test-apps` to the workspace members, and delete `test-apps/Cargo.lock`.
- **Watch out for:** ash 0.38 removed the `builder()` pattern and moved the extension loaders (for example `ash::khr::swapchain::Device`). winit 0.30 replaces `WindowBuilder` with `Window::default_attributes()`.
## Bigger changes

### Replace `quiche` + BoringSSL with `quinn` + `rustls`

- **Where:**
  - Server: `mm-server/src/server.rs` (connection handling and `self_signed_tls_ctx`), `mm-server/src/server/stream.rs`, `mm-server/src/server/sendmmsg.rs`.
  - Client: `mm-client-common/src/conn.rs`.
  - Both `Cargo.toml` files.
- **Why:** BoringSSL is the largest native (C/C++) build left. It is compiled with cmake (through the `boring` crate, shared by the server and client), and it's why `cmake` is still a build requirement. `quinn` is pure Rust, and `rustls` can use the `ring` crypto library that is already a dependency.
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
