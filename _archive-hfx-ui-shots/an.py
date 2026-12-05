
import sys
from PIL import Image
p = sys.argv[1]
im = Image.open(p).convert("RGB")
w,h = im.size
px = im.load()
print("size", w, h)
# 统计每一行里纯白 (#FFFFFF) 的像素数，用来找卡片的白底band
def rx(x): return px[x,0]
rows = []
for y in range(h):
    c = 0
    for x in range(w):
        if px[x,y] == (255,255,255):
            c += 1
    rows.append(c)
# 打印 band 变化点
prev = None
for y,c in enumerate(rows):
    tag = "WHITE" if c > w*0.5 else ("some" if c > 20 else "none")
    if tag != prev:
        print(y, tag, c)
        prev = tag
