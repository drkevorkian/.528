import json
import math
from pathlib import Path
import sys

root = Path(sys.argv[1])
for pattern in ("moving-square", "scrolling-bars", "checker", "scene-cut"):
    rows = json.loads((root / f"{pattern}-token.json").read_text())["compare_residual_token_v2"]
    assert len(rows) == 2 and all(row["ok"] for row in rows)
    a, b = [row["row"] for row in rows]
    assert abs(a["psnr_y"] - b["psnr_y"]) < 1e-12
    assert abs(a["ssim_y"] - b["ssim_y"]) < 1e-12
    print(pattern, a["bytes"], b["bytes"], round(b["bytes"]/a["bytes"], 4), a["psnr_y"], a["ssim_y"])

native, ref = [], []
for qp, crf in zip((8, 18, 28, 38, 48, 51), (12, 20, 28, 34, 42, 51)):
    label = f"qp{qp}-crf{crf}"
    j = json.loads((root / f"{label}.json").read_text())
    assert [j[k] for k in ("width","height","frames","fps")] == [1280,720,24,60]
    n, x = j["srsv2"], j["x264"]
    assert x["status"] == "ok" and x["x264_crf"] == crf
    mp4 = (root / f"{label}.mp4").stat().st_size
    annex_b = (root / f"{label}.h264").stat().st_size
    assert mp4 == x["bytes"] and annex_b > 0
    assert abs(x["achieved_bitrate_bps"] - mp4 * 20) < 1e-8
    assert n["display_frame_count"] == 24
    native.append((qp, n["total_bytes"]*20, n["psnr_y_displayed_frames"], n["ssim_y_displayed_frames"], n["encode_seconds"], n["decode_seconds"]))
    ref.append((crf, x["achieved_bitrate_bps"], x["psnr_y"], x["ssim_y"], x["encode_seconds"], x["decode_seconds"], annex_b*20))

for codec, rows in (("SRS",native),("AVC",ref)):
    print(codec)
    for row in rows:
        print(" | ".join(f"{v:.6f}" if isinstance(v, float) else str(v) for v in row))
for mi, name in ((2, "PSNR-Y"), (3, "SSIM-Y")):
    x = sorted(ref, key=lambda r:r[mi])
    lo, hi = max(min(r[mi] for r in native), x[0][mi]), min(max(r[mi] for r in native), x[-1][mi])
    print(name, "overlap", (lo,hi) if lo<=hi else None)
    for n in native:
        for a,b in zip(x,x[1:]):
            if a[mi]<=n[mi]<=b[mi] and a[mi]<b[mi]:
                t=(n[mi]-a[mi])/(b[mi]-a[mi])
                rates=[math.exp((1-t)*math.log(a[k])+t*math.log(b[k])) for k in (1,6)]
                print("QP", n[0], "CRF bracket",a[0],b[0], "SRS/x264 MP4 and Annex B",*[n[1]/r for r in rates])
                break
