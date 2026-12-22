#!/bin/sh
# Run the camera fit on the GPU with the packaged shader and, if available, GLSL.
set -eu
here=$(CDPATH= cd "$(dirname "$0")" && pwd)
rt="$here/../src/android/rt"
work=$(mktemp -d)
trap 'rm -f "$work/fit.inc" "$work/fit"; rmdir "$work"' EXIT
check_fit() {
    cc -I/usr/local/include -I"$work" -L/usr/local/lib "$here/rt_camera.c" -lvulkan -lm -o "$work/fit"
    "$work/fit"
}
sed '1d;$d' "$rt/build_fit.spv.rs" > "$work/fit.inc"
check_fit
if [ -x /usr/local/bin/glslc ]; then
    /usr/local/bin/glslc -O --target-env=vulkan1.0 -mfmt=num -DFIT "$rt/build.comp" -o "$work/fit.inc"
    check_fit
fi
