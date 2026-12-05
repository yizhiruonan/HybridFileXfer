
from PIL import Image
from collections import Counter
d = r"C:\Users\nil\Desktop\hfx-rc-run"

def combo_border(f, y0, y1, x0, x1, label):
    im = Image.open(f).convert("RGB"); p = im.load()
    c = Counter()
    for x in range(x0, x1):
        for y in (y0, y1):
            c[p[x, y]] += 1
    print("%-28s %s border rows: %s" % (label, f.split("\\")[-1], c.most_common(3)))

# 客户区在屏幕 (0,?) —— 窗口 window=0,60，客户区原点要算
# 直接按 crop 图坐标：dd2-crop 是 (0,50) 起，主题下拉框在 crop 里约 x 65..225, y 38..70
for f, label in [(d+r"\combo3.png","浅色 未选(展开)"), (d+r"\dd2.png","深色 已选")]:
    im = Image.open(f).convert("RGB"); p = im.load()
    # 扫描 crop 区域里下拉框左边界一条竖线上的颜色
    print("---", label)
    for y in range(140, 190, 6):
        row = [p[x, y] for x in range(60, 100)]
        dark = [c for c in row if sum(c) < 260]
        print("   y=%d  dark px in x60..100: %d  first few=%s" % (y, len(dark), row[:5]))
