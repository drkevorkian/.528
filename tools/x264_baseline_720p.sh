#!/usr/bin/env bash
set -euo pipefail
if [[ $# -ne 3 ]]; then
    echo "Usage: $0 RELEASE_BIN_DIR RAW_VIDYO1_PREFIX OUTPUT_DIR" >&2
    exit 2
fi
bin=$(realpath "$1")
input=$(realpath "$2")
mkdir -p "$3"
cd "$3"
mkdir -p tmp
export TMPDIR="$PWD/tmp" LC_ALL=C
printf '%s  %s\n' '91b7633f725ccdc5d21b91d885de31c1b7e06cce3613fd56769e87cf902c2a34' "$input" | sha256sum -c
[[ $(stat -c %s "$input") == 33177600 ]]

for pattern in moving-square scrolling-bars checker scene-cut; do
    "$bin/gen_synthetic_yuv" --pattern "$pattern" --width 64 --height 64 \
        --frames 8 --fps 30 --seed 528 --out "$pattern.yuv" --meta "$pattern.json"
    "$bin/bench_srsv2" --input "$pattern.yuv" --width 64 --height 64 \
        --frames 8 --fps 30 --qp 28 --keyint 8 --motion-radius 4 \
        --compare-residual-token-v2 --report-json "$pattern-token.json" \
        --report-md "$pattern-token.md" > "$pattern-token.log" 2>&1
done
sha256sum moving-square.yuv scrolling-bars.yuv checker.yuv scene-cut.yuv > synthetic.sha256

qps=(8 18 28 38 48 51)
crfs=(12 20 28 34 42 51)
for i in "${!qps[@]}"; do
    qp=${qps[$i]}
    crf=${crfs[$i]}
    name="qp$qp-crf$crf"
    "$bin/bench_srsv2" --input "$input" --width 1280 --height 720 \
        --frames 24 --fps 60 --qp "$qp" --keyint 24 --motion-radius 4 \
        --compare-x264 --x264-crf "$crf" --x264-preset medium \
        --report-json "$name.json" --report-md "$name.md" > "$name.log" 2>&1
    # Independent encode with the same settings to separate x264 framing
    # from MP4 overhead. The collector must verify the MP4 sizes agree.
    ffmpeg -y -loglevel error -f rawvideo -pix_fmt yuv420p -s 1280x720 \
        -r 60 -i "$input" -frames:v 24 -c:v libx264 -preset medium -crf "$crf" \
        -an "$name.mp4"
    ffmpeg -y -loglevel error -i "$name.mp4" -c:v copy -an -f h264 "$name.h264"
done
