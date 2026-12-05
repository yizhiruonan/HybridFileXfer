
import sys
from PIL import Image
p = "C:\\Users\\nil\\Desktop\\hfx-ui\\shots\\07-light-settings.png"
im = Image.open(p).convert("RGB"); px = im.load(); w,h = im.size
def blue(c):
    r,g,b = c
    return b > 140 and b - r > 50
rows = []
for y in range(h):
    n = sum(1 for x in range(w) if blue(px[x,y]))
    if n: rows.append((y,n))
print("blue rows:", rows)
# 找出蓝色横向跨度（标签的 x 范围）
ys = [y for y,n in rows]
if ys:
    y0, y1 = min(ys), max(ys)
    xs = [x for x in range(w) for y in range(y0,y1+1) if blue(px[x,y])]
    print("label bbox y=%d..%d x=%d..%d" % (y0,y1,min(xs),max(xs)))
