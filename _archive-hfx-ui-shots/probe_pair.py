
from PIL import Image
from collections import Counter
d = r"C:\Users\nil\Desktop\hfx-rc-run"
im = Image.open(d+r"\rel-pair-full.png").convert("RGB"); p=im.load(); w,h=im.size
print("full size", im.size)
def top(box,name,n=5):
    x0,y0,x1,y1=box
    c=Counter(p[x,y] for y in range(y0,y1) for x in range(x0,x1))
    print("%-22s %s" % (name, [("#%02X%02X%02X"%k,v) for k,v in c.most_common(n)]))
top((120,4,300,26), "标题栏")
top((60,60,380,100), "主体")
top((3,40,14,120), "左边框内")
print()
# 按钮环：找「取消」按钮
top((320,110,420,155), "按钮区")
# 精确扫按钮环那一周
for y in range(112, 152, 4):
    row=[(x,p[x,y]) for x in range(318, 420)]
    blues=[(x,c) for x,c in row if c[2]>150 and c[2]-c[0]>60]
    if blues: print("y=%d 蓝像素 x=%d..%d 首个=%s" % (y, blues[0][0], blues[-1][0], blues[0][1]))
