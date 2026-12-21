+++
title = "Client Setup"

[extra]
toc = true
+++

## macOS GUI Client

The native macOS client can be downloaded from [the releases page](https://github.com/colinmarc/magic-mirror-swiftui/releases/latest).

It should work out of the box on ARM and Intel Macs running macOS 10.14 or
later.

## Installing the commandline client

There is also a cross-platform commandline client, `mmclient`. You can download
it [here](https://github.com/colinmarc/magic-mirror/releases/tag/mmclient-v0.7.0).

On Linux, the commandline client decodes video with Vulkan Video, so it needs a
GPU and up-to-date drivers that support Vulkan 1.3 and H.264/H.265 decode. On
macOS, it decodes with FFmpeg, and requires `ffmpeg` 6.0 or later to be
installed on the system.

## Building mmclient

The following are required to build the client and its dependencies:

```
rust (MSRV 1.77.2)
cmake
protoc
libxkbcommon (only linux)
libwayland-client (only linux)
alsa (only linux)
```

Besides rust, the following command will install everything on ubuntu:

```
apt install cmake protobuf-compiler libxkbcommon-dev libwayland-dev libasound2-dev
```

### Video decoding

By default, the client decodes video on the GPU with Vulkan Video. That needs a GPU and driver with Vulkan 1.3 and H.264/H.265 decode support, such as recent Mesa drivers for AMD and Intel GPUs, or NVIDIA's driver.

To decode with FFmpeg when Vulkan Video isn't available, build with the `ffmpeg` feature. macOS needs this, because MoltenVK doesn't support Vulkan Video. It requires FFmpeg 6 to 8 and its development libraries:

```
cargo build --bin mmclient --features ffmpeg
```

With the `ffmpeg` feature, setting `MMCLIENT_DECODER=ffmpeg` makes the client use FFmpeg even if Vulkan Video is available. This is useful for checking whether a video problem comes from the Vulkan decoder.

On ubuntu:

```
apt install ffmpeg libavutil-dev libavformat-dev libavdevice-dev libavfilter-dev
```

Or using homebrew on macOS:

```
brew install cmake ffmpeg@6 protobuf
```
