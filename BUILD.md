## Building `mmserver`

The following are required to build the server and its dependencies:

```
rust (MSRV 1.77.2)
cmake
protoc
libxkbcommon
```

Besides rust, the following command will install everything on ubuntu:

```
apt install cmake protobuf-compiler libxkbcommon-dev
```

Then you should be good to go:

```
cd mm-server
cargo build --bin mmserver [--release]
```

The repository is a Cargo workspace, so build output goes to the `target` directory at the repository root (for example, `target/release/mmserver`).

## Building `mmclient`

The following are required to build the client and its dependencies:

```
rust (MSRV 1.77.2)
cmake
protoc
libxkbcommon (only linux)
libwayland-client (only linux)
alsa (only linux)
ffmpeg 6.x
```

Besides rust, the following command will install everything on ubuntu:

```
apt install \
    cmake protobuf-compiler libxkbcommon-dev libwayland-dev libasound2-dev \
    ffmpeg libavutil-dev libavformat-dev libavdevice-dev libavfilter-dev
```

Or using homebrew on macOS:

```
brew install cmake ffmpeg@6 protobuf
```

## Shaders

The SPIR-V shaders used by the server, client, and test apps are precompiled and checked into the repository (in each crate's `shaders` directory), so building doesn't require a shader compiler.

If you edit any `.slang` file, regenerate the SPIR-V with [`slangc`](https://github.com/shader-slang/slang/releases) (the same version as CI, currently v2025.5) and commit the results:

```
./compile-shaders.sh
```

The script uses `slangc` from `$SLANGC`, `$SLANG_DIR/bin`, or the `PATH`. CI checks that the committed shaders are up to date.
