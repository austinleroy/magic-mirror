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
- **Real-network checks for `quinn-udp`.** The server and client now send and receive through `quinn-udp` (GSO, GRO, pktinfo and ECN). It's tested on loopback, but not:
  - on a network card that rejects GSO (quinn-udp should log "halting segmentation offload" and fall back);
  - at bitrates where the server's socket buffer fills up. Packets that don't fit are dropped (quinn treats them as loss). The kernel caps the 4 MiB socket buffers the server and client ask for at `net.core.wmem_max`/`rmem_max`, so raising those may help;
  - on macOS and Windows clients (Windows has a cross-compile check only).
  - Some kernels don't report ECN bits for GRO-coalesced packets; quinn then treats ECN as unavailable, which is harmless.- **Fewer ACKs from the client.** Video datagrams are acknowledged every couple of packets, so the client sends thousands of tiny packets per second. Both sides use quinn, so QUIC's ACK-frequency extension (`TransportConfig::ack_frequency_config`) could reduce this. The tradeoff is slightly slower loss and congestion detection; datagrams are never resent anyway. Measure after `quinn-udp`.

### Finish removing FFmpeg from the client

Linux clients now decode with Vulkan Video (`mm-client/src/video/vulkan_decode.rs`), and FFmpeg is an opt-in `ffmpeg` feature. What's left:

- **Test the Vulkan decoder on more hardware.** The bitstream handling is unit-tested, but the Vulkan side has only been compiled, not run. AMD (RADV) is the first target. Intel (ANV) and NVIDIA should also be checked, including drivers that report `DPB_AND_OUTPUT_DISTINCT` rather than `DPB_AND_OUTPUT_COINCIDE`. Test with a debug build, which turns on the Vulkan validation layers if they're installed, to catch spec violations.
- **macOS without FFmpeg.** MoltenVK has no Vulkan Video, so macOS still uses FFmpeg with VideoToolbox. Decoding with VideoToolbox directly (for example, via `objc2-video-toolbox`) and importing the `CVPixelBuffer` through `VK_EXT_metal_objects` would also avoid the current CPU round trip.
- **A software fallback.** GPUs without Vulkan Video decode need the `ffmpeg` feature. `openh264` could cover H.264; there's no good non-FFmpeg software decoder for H.265.
- **AV1.** The client accepts `--codec av1`, but the server can't encode it yet. When it can, add `VK_KHR_video_decode_av1` support alongside H.264 and H.265.
- **Skip the copy.** Decoded pictures are copied from the DPB into the texture the renderer samples. Sampling the DPB layer directly (with a per-frame descriptor) would save a copy per frame, at the cost of more synchronization with the renderer.