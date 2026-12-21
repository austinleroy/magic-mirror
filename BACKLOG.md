# Build footprint backlog

Remaining opportunities to reduce build time, build dependencies, and install footprint. Each item lists what to change, why, and what to watch out for. Already done: removing unused dependencies, precompiling shaders, dropping `nasm`, embedding the overlay font, making the repository a Cargo workspace, replacing Bevy in `test-apps`, and replacing `quiche` + BoringSSL with `quinn-proto` + `rustls`.

## Medium effort

### Bring `test-apps` into the workspace

- **Where:** `test-apps/bin/color.rs`, `test-apps/src/lib.rs`, `test-apps/Cargo.toml`, and the root `Cargo.toml` (`exclude`).
- **Why:** `test-apps` is excluded from the workspace and keeps its own `Cargo.lock`, because `color-test` uses a patched imgui 0.11 (`colinmarc/imgui-rs`). `imgui-sys` declares `links = "imgui"`, so it can't share a lock file with `mm-client`'s imgui 0.12.
- **How:**
  - Port `color.rs` to the versions `mm-client` uses: imgui 0.12, `imgui-winit-support` 0.13, `imgui-rs-vulkan-renderer` 1.16, ash 0.38, and winit 0.30.
  - Port the shared presenter in `test-apps/src/lib.rs` to ash 0.38 and winit 0.30 as well.
  - Drop the imgui `[patch.crates-io]`, add `test-apps` to the workspace members, and delete `test-apps/Cargo.lock`.
- **Watch out for:** ash 0.38 removed the `builder()` pattern and moved the extension loaders (for example `ash::khr::swapchain::Device`). winit 0.30 replaces `WindowBuilder` with `Window::default_attributes()`.

### Drop `cmake` by linking the system libopus

- **Where:** `mm-server/Cargo.toml` (`audiopus_sys` with the `static` feature).
- **Why:** Now that BoringSSL is gone, libopus is the only C library built with cmake. The server forces a static build; the client already uses the system libopus through pkg-config when it's installed.
- **How:** Drop the `static` feature on the server and require `libopus-dev` (or the distro equivalent), or keep `static` only for release builds.
- **Watch out for:** Release binaries would depend on the system libopus at runtime.

## Bigger changes

### Follow-ups to the `quinn-proto` migration

- **Test on real networks.** Check latency, datagram loss and FEC (`raptorq`), and throughput at high bitrates against the old `quiche` build. Congestion control is quinn's default (Cubic); BBR is available if it helps.
- **Use GSO on the server.** `quinn-proto` can build segmented transmits; the server currently splits them and sends each segment with `sendmmsg`. Passing the segment size with `UDP_SEGMENT` would cut syscalls further.
- **Client pacing.** quinn paces internally, so the client's `TODO` about `SO_TXTIME` is less important, but the client still sends one packet per syscall.
### Finish removing FFmpeg from the client

Linux clients now decode with Vulkan Video (`mm-client/src/video/vulkan_decode.rs`), and FFmpeg is an opt-in `ffmpeg` feature. What's left:

- **Test the Vulkan decoder on more hardware.** The bitstream handling is unit-tested, but the Vulkan side has only been compiled, not run. AMD (RADV) is the first target. Intel (ANV) and NVIDIA should also be checked, including drivers that report `DPB_AND_OUTPUT_DISTINCT` rather than `DPB_AND_OUTPUT_COINCIDE`. Test with a debug build, which turns on the Vulkan validation layers if they're installed, to catch spec violations.
- **macOS without FFmpeg.** MoltenVK has no Vulkan Video, so macOS still uses FFmpeg with VideoToolbox. Decoding with VideoToolbox directly (for example, via `objc2-video-toolbox`) and importing the `CVPixelBuffer` through `VK_EXT_metal_objects` would also avoid the current CPU round trip.
- **A software fallback.** GPUs without Vulkan Video decode need the `ffmpeg` feature. `openh264` could cover H.264; there's no good non-FFmpeg software decoder for H.265.
- **AV1.** The client accepts `--codec av1`, but the server can't encode it yet. When it can, add `VK_KHR_video_decode_av1` support alongside H.264 and H.265.
- **Skip the copy.** Decoded pictures are copied from the DPB into the texture the renderer samples. Sampling the DPB layer directly (with a per-frame descriptor) would save a copy per frame, at the cost of more synchronization with the renderer.