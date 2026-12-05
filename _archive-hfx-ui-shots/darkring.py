
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
im = Image.open(d+r"\comboB-dark.png").convert("RGB"); p=im.load(); w,h=im.size
card = p[300, 66]
print("dark card bg=", card, " size=", (w,h))
# 找下拉框边界
xs=[x for x in range(40,240) if p[x,66]!=card]
ys=[y for y in range(30,100) if p[130,y]!=card]
l,r,b,t = min(xs),max(xs),max(ys),min(ys)
print("box x=%d..%d y=%d..%d" % (l,r,t,b))
print("从左到右 x=%d..%d 的像素（y=66）:" % (l-3, l+8))
for x in range(l-3, l+9): print("   x=%d %s" % (x, p[x,66]))
print("右边框:")
for x in range(r-8, r+4): print("   x=%d %s" % (x, p[x,66]))
print("上边框 (x=130):")
for y in range(t-3, t+9): print("   y=%d %s" % (y, p[130,y]))
print("下边框 (x=130):")
for y in range(b-8, b+4): print("   y=%d %s" % (y, p[130,y]))
# 统计边框一圈是否有接近纯白 (>240) 的像素
ring=[]
for x in range(l, r+1):
    ring += [p[x,t], p[x,t+1], p[x,b-1], p[x,b]]
for y in range(t, b+1):
    ring += [p[l,y], p[l+1,y], p[r-1,y], p[r,y]]
whites = [c for c in ring if min(c)>235]
print("边框一圈纯白(>235)像素数:", len(whites), " 总圈像素:", len(ring))
from collections import Counter
print("边框一圈最常见颜色:", Counter(ring).most_common(5))
