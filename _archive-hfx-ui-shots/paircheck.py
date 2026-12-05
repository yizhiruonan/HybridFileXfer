
from PIL import Image
from collections import Counter
d = r"C:\Users\nil\Desktop\hfx-rc-run"
im = Image.open(d+r"\rel-pair-client.png").convert("RGB"); p=im.load(); w,h=im.size
print("pair client", im.size)
c = Counter(p[x,y] for y in range(30,80) for x in range(60,360))
print("主体区域主色:", [("#%02X%02X%02X"%k,v) for k,v in c.most_common(3)])
im2 = Image.open(d+r"\rel-pair-full.png").convert("RGB"); p2=im2.load()
print("标题栏(200,12)=#%02X%02X%02X" % p2[200,12])
# 按钮环精确位置
for y in (132,140):
    row=[(x,p2[x,y]) for x in range(318,420)]
    blue=[x for x,c2 in row if c2==(0,120,212)]
    print("y=%d  纯 #0078D4 x=%d..%d  共%d个" % (y, min(blue), max(blue), len(blue)))
