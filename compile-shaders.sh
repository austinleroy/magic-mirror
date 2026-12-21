#!/usr/bin/env bash
#
# Regenerates the precompiled SPIR-V shaders that are checked into the
# repository. Run this after editing any .slang file, and commit the results.
#
# Requires slangc from https://github.com/shader-slang/slang/releases, either on
# the PATH, at $SLANGC, or in $SLANG_DIR/bin.

set -euo pipefail

cd "$(dirname "$0")"

if [[ -z "${SLANGC:-}" ]]; then
    if [[ -n "${SLANG_DIR:-}" ]]; then
        SLANGC="$SLANG_DIR/bin/slangc"
    else
        SLANGC=slangc
    fi
fi

compile() {
    local src="$1" out="$2" entry="$3" stage="$4"
    shift 4

    mkdir -p "$(dirname "$out")"
    echo "$src ($entry) -> $out"
    "$SLANGC" "$src" \
        -I shader-common \
        -target spirv \
        -profile glsl_460 \
        -O3 \
        -entry "$entry" \
        -stage "$stage" \
        "$@" \
        -o "$out"
}

# mm-server
compile mm-server/src/session/video/composite.slang \
    mm-server/shaders/composite_vert.spv vert vertex
compile mm-server/src/session/video/composite.slang \
    mm-server/shaders/composite_frag.spv frag fragment
compile mm-server/src/session/video/convert.slang \
    mm-server/shaders/convert_multiplanar.spv main compute
compile mm-server/src/session/video/convert.slang \
    mm-server/shaders/convert_semiplanar.spv main compute -DSEMIPLANAR=1

# mm-client
compile mm-client/src/render.slang mm-client/shaders/vert.spv vert vertex
compile mm-client/src/render.slang mm-client/shaders/frag.spv frag fragment

# test-apps
compile test-apps/src/color-test.slang test-apps/shaders/color-test_vert.spv vert vertex
compile test-apps/src/color-test.slang test-apps/shaders/color-test_frag.spv frag fragment
