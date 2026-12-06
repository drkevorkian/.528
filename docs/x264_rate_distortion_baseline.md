# .528 vs x264: first real-footage rate–distortion baseline

Goal: **SRSV2 at about half the x264 bitrate at comparable measured visual quality.** This is a small baseline for choosing the next codec experiment, not a codec-wide result or a subjective quality trial.

## Reproduce

- Codec: `7775ec6c4778c32f6dff5536e1cfdf0d1d7323f0`, unchanged.
- Build: Linux x86-64, Rust 1.91.1, optimized with the repository lockfile (SHA-256 `3cd342d34f5908d703616ce72a76020758ecc3828be65e320313934183b205df`). FFmpeg `7.1.5-0+deb13u1`, x264 core 164 r3108 `31e19f9`; AMD EPYC 9V74 cloud CPU.
- Real input: frames 0–23 of [Xiph's public-domain vidyo1](https://media.xiph.org/video/derf/), 1280×720, 60 fps, planar 8-bit 4:2:0. No resize, lossy intermediate or audio. Verify HTTP status 206 and the returned range before converting.
- Run both scripts from this draft, passing the binaries built at the pinned source revision:

```bash
cargo +1.91.1 build --locked --release -p quality_metrics --bin bench_srsv2 --bin gen_synthetic_yuv
curl --fail --location --max-filesize 33554432 --range 0-33177999 \
  --dump-header vidyo1.headers \
  https://media.xiph.org/video/derf/y4m/vidyo1_720p_60fps.y4m -o vidyo1-prefix.y4m
printf '%s  %s\n' 24d40d2f95e4c2a2304b51cecbfca442461ebc5c78366f88eeea87537dc66b64 vidyo1-prefix.y4m | sha256sum -c
ffprobe -v error -select_streams v:0 -show_entries stream=width,height,pix_fmt,r_frame_rate vidyo1-prefix.y4m
ffmpeg -v error -i vidyo1-prefix.y4m -frames:v 24 -pix_fmt yuv420p -f rawvideo vidyo1-24.yuv
bash tools/x264_baseline_720p.sh /path/to/pinned/target/release vidyo1-24.yuv results
python3 tools/summarize_x264_baseline.py results
```

The shell script checks SHA-256 of the 33,177,600-byte raw input (`91b7633f725ccdc5d21b91d885de31c1b7e06cce3613fd56769e87cf902c2a34`) before encoding. This draft does not include or redistribute the clip.

## Reproduced legacy/TokenV2 comparison

The four 64×64 synthetic clips use eight frames, 30 fps, seed 528, QP 28, keyint 8 and motion radius 4. Each row exactly reproduces the historical payload sizes and the legacy and TokenV2 reconstructions have identical luma metrics to the precision tested. Leave TokenV2 off by default.

| Clip | Legacy bytes | TokenV2 bytes | TokenV2 ÷ legacy | Input SHA-256 |
|---|---:|---:|---:|---|
| Moving square | 6,566 | 14,963 | 2.28× | `1d148d98ef76b0b033bdf9a5b79714c695b6709f22f7c7ede523372c4802d418` |
| Scrolling bars | 8,973 | 19,590 | 2.18× | `ddb6f1aa47128f68321d7b242ed20f1595332213a22282a3c936242de0b8c4d7` |
| Checker | 16,761 | 42,125 | 2.51× | `71337022e9d084fdf879c02269cec183589a042f731a743e76249aab18906229` |
| Scene cut | 4,949 | 11,205 | 2.26× | `9e9f685627a24cf7d25414da94d5d5798e99a5990469d3ed3a18788372c7c53b` |

## Six points per codec on the same footage

SRSV2 uses legacy tokens, default auto residual entropy, I/P only, keyint 24 and motion radius 4. x264 uses the existing `--compare-x264` path with the medium preset. QP and CRF are not matched quality labels. Timing is representative single-run wall time, not a controlled speed claim: SRSV2 times are in-process codec intervals and x264 times include separate FFmpeg process and I/O overhead. All quality figures are luma-only and use the same bench metrics.

SRSV2 rates count coded clip payload. The existing x264 helper reports MP4 bytes; the table also shows x264's Annex B rate from a separate identical re-encode and bitstream copy, with an exact MP4-byte-count check against the helper. This removes MP4 overhead from the main ratio without claiming identical wire framing.

| Codec and setting | Coded Mb/s | x264 MP4 Mb/s | PSNR-Y dB | SSIM-Y | Encode s | Decode s |
|---|---:|---:|---:|---:|---:|---:|
| SRSV2 QP 8 | 53.685 | n/a | 36.200 | 0.95759 | 11.674 | 9.749 |
| SRSV2 QP 18 | 48.697 | n/a | 34.967 | 0.93659 | 16.545 | 14.261 |
| SRSV2 QP 28 | 48.727 | n/a | 33.829 | 0.91702 | 17.892 | 16.099 |
| SRSV2 QP 38 | 48.539 | n/a | 32.902 | 0.90253 | 19.249 | 16.521 |
| SRSV2 QP 48 | 48.762 | n/a | 32.172 | 0.88990 | 20.165 | 17.590 |
| SRSV2 QP 51 | 49.089 | n/a | 31.893 | 0.88523 | 22.108 | 19.071 |
| x264 CRF 12 | 15.040 | 15.063 | 45.326 | 0.98584 | 0.547 | 0.189 |
| x264 CRF 20 | 2.888 | 2.910 | 41.902 | 0.97355 | 0.385 | 0.191 |
| x264 CRF 28 | 0.991 | 1.013 | 38.279 | 0.95544 | 0.344 | 0.156 |
| x264 CRF 34 | 0.550 | 0.572 | 35.212 | 0.92972 | 0.432 | 0.224 |
| x264 CRF 42 | 0.260 | 0.282 | 30.423 | 0.86181 | 0.958 | 0.221 |
| x264 CRF 51 | 0.129 | 0.151 | 25.756 | 0.77759 | 0.337 | 0.192 |

## Result

- **The half-bitrate target was not met on this clip.** At the highest-quality native point (QP 8), SRSV2 used **53.685 Mb/s**. x264 CRF 20 used **2.888 Mb/s** and scored higher on both luma metrics (41.902 dB / 0.97355 versus 36.200 dB / 0.95758). That measured comparison is about **18.6×** the x264 coded bitrate, without relying on interpolation.
- The measured curves overlap at **31.893–36.200 dB PSNR-Y** and **0.88523–0.95758 SSIM-Y**. At the six native points, interpolating **log x264 Annex B rate** strictly between bracketing measured CRFs gives SRSV2/x264 estimates of **80.7–150.1× at equal PSNR-Y**, and **47.7–145.9× at equal SSIM-Y**. These are independent one-metric estimates, not simultaneous or subjective quality matches; no extrapolation was used. The measured example above dominates on both metrics.
- Raising SRSV2 QP from 18 to 51 lowered both quality scores without materially lowering bitrate (48.697 to 49.089 Mb/s, with a 48.539 Mb/s minimum). At QP 28, the bench attributed **2,104,917 of 2,436,345 bytes (86.4%)** to its residual bucket. The next isolated experiment should measure which coefficient/quantization or skip decisions keep the residual budget flat, rather than enabling TokenV2.
- This is one short talking-head segment, one native encoder configuration and one reference preset. It is not a whole-codec performance claim. A longer, diverse set (motion, texture and cuts), chroma/perceptual scoring and repeated timing remain necessary before judging general competitiveness.
