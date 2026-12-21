# Test streams

Small streams for the unit tests in `vulkan_decode.rs`, encoded from FFmpeg's `testsrc2` pattern with x264 and x265. Each access unit starts with an access unit delimiter, so the tests can split the streams into frames.

| File | Covers |
|---|---|
| `h264_lowdelay.h264` | No B-frames (POC type 2), and cropping from 80x48 to 66x40 |
| `h264_bframes.h264` | B-pyramid (POC type 0, adaptive reference picture marking) |
| `h265_lowdelay.h265` | No B-frames, and a conformance window cropping 72x48 to 66x42 |
| `h265_bframes.h265` | B-frames, and open GOPs with CRA keyframes and RASL pictures |
| `h265_main10.h265` | 10-bit (Main10) |

The `.order` files list the byte offset of each frame in display order, as reported by FFprobe. The tests check that sorting the decoded pictures by POC gives the same order.

To regenerate them:

```bash
src() { echo "-f lavfi -i testsrc2=size=$1:rate=30"; }
common="-hide_banner -loglevel error -y"

ffmpeg $common $(src 66x40) -frames:v 30 -c:v libx264 -profile:v high -preset veryfast \
    -x264-params aud=1:keyint=15:min-keyint=15:scenecut=0:bframes=0:ref=3 \
    -f h264 h264_lowdelay.h264

ffmpeg $common $(src 64x64) -frames:v 30 -c:v libx264 -profile:v high -preset medium \
    -x264-params aud=1:keyint=15:min-keyint=15:scenecut=0:bframes=3:b-pyramid=normal:ref=4 \
    -f h264 h264_bframes.h264

ffmpeg $common $(src 66x42) -frames:v 30 -c:v libx265 -preset veryfast \
    -x265-params log-level=error:aud=1:repeat-headers=1:keyint=15:min-keyint=15:scenecut=0:bframes=0:ref=3 \
    -f hevc h265_lowdelay.h265

ffmpeg $common $(src 64x64) -frames:v 40 -c:v libx265 -preset medium \
    -x265-params log-level=error:aud=1:repeat-headers=1:keyint=16:min-keyint=16:scenecut=0:bframes=3:b-adapt=0:b-pyramid=1:open-gop=1:ref=3 \
    -f hevc h265_bframes.h265

ffmpeg $common $(src 64x64) -frames:v 10 -pix_fmt yuv420p10le -c:v libx265 -preset veryfast \
    -x265-params log-level=error:aud=1:repeat-headers=1:keyint=10:bframes=0 \
    -f hevc h265_main10.h265

for f in *.h26?; do
    ffprobe -hide_banner -loglevel error -show_frames -show_entries frame=pkt_pos \
        -of csv=p=0 $f | cut -d, -f1 > $f.order
done
```
