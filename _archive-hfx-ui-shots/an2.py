
import sys
from PIL import Image
path = sys.argv[1]
im = Image.open(path).convert("RGB")
w, h = im.size
px = im.load()
def cls(c):
    if c == (255,255,255): return "white"
    r,g,b = c
    if abs(r-g) < 6 and abs(g-b) < 6:
        if r >= 238: return "bg-light"
        if r <= 60: return "bg-dark"
        return "grey"
    return "color%s" % (c,)
# 1) 沿中间一列找卡片白底 band
col = w // 2
bands = []
cur = None
for y in range(h):
    t = cls(px[col, y])
    key = "white" if t == "white" else "other"
    if cur is None or cur[0] != key:
        cur = [key, y, y]
        bands.append(cur)
    else:
        cur[2] = y
print("col", col, "size", w, h)
for k, a, b in bands:
    if k == "white" and b - a >= 6:
        print("  WHITE BAND y=%d..%d (h=%d)" % (a, b, b - a + 1))
# 2) 右侧 14 列里有没有滚动条（连续 >=20px 的非纯背景色列）
for x in range(w-14, w):
    runs = 0
    best = 0
    prev = None
    for y in range(h):
        c = px[x, y]
        same = (c == prev)
        if not same:
            prev = c
            runs = 0
        runs += 1
        best = max(best, runs)
    # 统计这一列最常见的颜色
    from collections import Counter
    cc = Counter(px[x, y] for y in range(h)).most_common(2)
    print("  col %d dominant %s" % (x, cc[0]))
# 3) 底栏按钮位置：找强调色/蓝色块
from collections import Counter
tgt = None
for y in range(h-1, 0, -1):
    row = [px[x, y] for x in range(w)]
    blues = [x for x, c in enumerate(row) if c[2] > 120 and c[2] - c[0] > 40]
    if len(blues) > 40:
        print("  BLUE BUTTON ROW y=%d span x=%d..%d" % (y, blues[0], blues[-1]))
        tgt = y
        break
if tgt:
    ys = [y for y in range(h) if len([x for x in range(w) if px[x,y][2] > 120 and px[x,y][2]-px[x,y][0] > 40]) > 40]
    print("  BLUE BUTTON SPAN y=%d..%d" % (min(ys), max(ys)))
