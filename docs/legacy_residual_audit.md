# Why did .528 bitrate stay flat as QP increased?

This diagnostic continues [the pinned x264 baseline](https://github.com/drkevorkian/.528/pull/3) without changing any rate, skip, transform, entropy, or reconstruction decisions. It measures frames 0–23 of [Xiph's public-domain vidyo1 clip](https://media.xiph.org/video/derf/) on the encoder from `7775ec6c4778c32f6dff5536e1cfdf0d1d7323f0`. Input: 1280×720, 60 fps, 8-bit 4:2:0. Fixed QP 18/28/51, one I frame, 23 P frames, motion radius 4, legacy tokens, auto residual entropy. No x264 rerun, no new quality comparison, no clip redistribution.

## Reproduce

Tested on Linux x86-64 (Xeon Platinum 8573C), Rust 1.91.1 and FFmpeg 7.1.5. Cargo.lock SHA-256: `3cd342d34f5908d703616ce72a76020758ecc3828be65e320313934183b205df`. Follow the source range, header, and hash checks in the [baseline report](https://github.com/drkevorkian/.528/blob/cfe6c07521ef6955d4cc3508d59cd2a61d471671/docs/x264_rate_distortion_baseline.md) to obtain the raw fixture. Then run this from the diagnostic checkout:

```bash
set -euo pipefail
clip=/absolute/path/to/vidyo1-24.yuv
printf '%s  %s\n' 91b7633f725ccdc5d21b91d885de31c1b7e06cce3613fd56769e87cf902c2a34 "$clip" | sha256sum -c
cargo +1.91.1 test --locked --release -p quality_metrics --bin bench_srsv2
cargo +1.91.1 test --locked --release -p libsrs_video --lib
SRSV2_AUDIT_INPUT="$clip" cargo +1.91.1 test --locked --release \
  -p quality_metrics --bin bench_srsv2 pinned_vidyo1_legacy_audit -- --ignored --nocapture
```

The synthetic and real-fixture checks compare every coded frame byte with counters enabled and disabled. The audit test only accepts the measured FR2 rev3/rev4 path; no TokenV2, variable partitions, B-frames, RDO, or block AQ. Intra reports Y/U/V together; inter reports coded luma residuals only, since this P path predicts chroma without a residual. Nonzero counts include DC. Chunk-body bytes include per-block coding headers and are not pure coefficient bytes. The harness separately accounts for P length fields and skip masks and reconciles those byte buckets with the actual payload sizes.

## Results

| Metric | QP 18 | QP 28 | QP 51 |
|---|---:|---:|---:|
| Clip payload bytes | 2,434,841 | 2,436,345 | 2,454,433 |
| Coded Mb/s | 48.697 | 48.727 | 49.089 |
| I coded 8×8 blocks (Y/U/V) | 21,600 | 21,600 | 21,600 |
| I nonzero quantized coefficients | 31,807 | 19,815 | 9,607 |
| I plane bytes | 193,951 | 170,369 | 148,919 |
| I frame and plane headers | 21 | 21 | 21 |
| P coded luma blocks | 150,421 | 169,114 | 184,076 |
| P skipped luma blocks | 180,779 | 162,086 | 147,124 |
| P nonzero quantized coefficients | 143,246 | 70,806 | 23,615 |
| P chunk body bytes | 1,224,978 | 1,175,292 | 1,154,982 |
| P outer chunk length bytes | 601,684 | 676,456 | 736,304 |
| P skip-mask bytes | 82,800 | 82,800 | 82,800 |
| P frame headers and raw MV bytes | 331,407 | 331,407 | 331,407 |
| P chunk-body bytes per coded block | 8.14 | 6.95 | 6.27 |
| P chunk-body bytes per nonzero coefficient | 8.55 | 16.60 | 48.91 |

The size rows marked as bytes (excluding the clip total and ratios) sum exactly to each clip's total. The original bench residual bucket includes I plane bytes and P bodies, lengths and masks; the counts here reconcile to 2,103,413 / 2,104,917 / 2,123,005 bytes in that bucket. Header/MV excludes masks and lengths.

At QP 51 versus 18, P nonzero coefficients fell (-83.5%) and P body bytes fell (-5.7%), but more P blocks were coded (+22.4%), so their outer length bytes increased (+22.4%). Total payload changed by only +0.8%. The bytes-per-nonzero ratio includes each body's fixed bytes, so it is not the entropy cost of an individual coefficient. Coarser quantization worked in the limited sense of reducing the number of nonzero coefficients; it did not materially reduce this clip's total bitrate.

At QP 51 at least **160,461** coded P blocks were all-zero after quantization: each nonzero can account for at most one nonempty block. That is a lower bound, not a direct count. The legacy encoder's skip test is based on maximum spatial prediction error *before* quantization, so a block can miss the skip test and still quantize to all zero. The next useful experiment is to test eliding only those zero-residual P chunks via the existing skip bit, then confirm identical reconstructed Y/U/V and quantify rate savings; that change was not made here.

Verification: 57 bench tests, 435 codec library tests, and the explicitly run pinned fixture all passed. The fixture compared coded bytes with diagnostics both enabled and disabled at each QP. This run does not measure timing impact, quality improvements, other residual modes, or the half-x264 target beyond the previous baseline.
