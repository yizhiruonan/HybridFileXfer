# 分析连拍帧：--mode tab 量下划线 x；--mode fold 量折叠内容下沿
import sys, os, glob, argparse
from PIL import Image

def underline_span(p, w, h):
    xs = []
    for y in range(24, 36):
        for x in range(0, w):
            r, g, b = p[x, y]
            if b > 110 and b - r > 40:
                xs.append(x)
    if not xs:
        return None
    return min(xs), max(xs)

def fold_bottom(p, w, h):
    rows = []
    for y in range(176, min(h, 296)):
        for x in range(14, w - 14):
            r, g, b = p[x, y]
            if (r + g + b) / 3 < 150:
                rows.append(y); break
    return max(rows) if rows else None

ap = argparse.ArgumentParser()
ap.add_argument("--mode", choices=["tab", "fold"], required=True)
ap.add_argument("--dir", required=True)
ap.add_argument("--expect-end", type=int, default=None,
                help="tab 模式：断言最后一帧下划线左沿等于这个值（例：38+90=128）")
a = ap.parse_args()

print("frame      size        measure")
prev = None
for f in sorted(glob.glob(os.path.join(a.dir, "f*.png"))):
    im = Image.open(f).convert("RGB"); p = im.load(); w, h = im.size
    if a.mode == "tab":
        s = underline_span(p, w, h)
        val = ("x=%d..%d" % s) if s else "无下划线"
        if s and prev is not None and s == prev:
            val += "  (同上帧)"
        prev = s
    else:
        b = fold_bottom(p, w, h)
        val = ("内容下沿 y=%d" % b) if b is not None else "无内容"
    print("%-10s %4dx%-4d %s" % (os.path.basename(f), w, h, val))

if a.mode == "tab" and a.expect_end is not None:
    files = sorted(glob.glob(os.path.join(a.dir, "f*.png")))
    if files:
        im = Image.open(files[-1]).convert("RGB"); p2 = im.load()
        s = underline_span(p2, im.size[0], im.size[1])
        if s is None:
            print("\n[断言] 最后一帧没有下划线 → FAIL")
        elif s[0] == a.expect_end:
            print("\n[断言] 端态左沿 x=%d == 期望 %d → PASS（宽 %d）" % (s[0], a.expect_end, s[1] - s[0] + 1))
        else:
            print("\n[断言] 端态左沿 x=%d != 期望 %d → FAIL" % (s[0], a.expect_end))