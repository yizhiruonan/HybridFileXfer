
from PIL import Image
from collections import Counter
d = r"C:\Users\nil\Desktop\hfx-rc-run"

def probe_dark(f, label, yrow):
    im = Image.open(d+"\\"+f).convert("RGB"); p=im.load(); w,h=im.size
    print("=== %s (%s) ===" % (label, f))
    print("  row y=%d x=60..240 unchanged scan:" % yrow)
    # 找下拉框右边框：从 x=240 往左找第一个明显不同于卡片底(深色卡片底约43)的像素
    card = p[300, yrow] if 300 < w else p[w-5, yrow]
    print("  卡片底 sampled=", card)
    seg=[]
    prev=None
    for x in range(55, 250):
        c=p[x,yrow]
        if c!=prev:
            seg.append((x,c)); prev=c
    # 只打印最后 8 个变化点（右边框）
    print("  末尾变化:", seg[-8:])
    return p, w, h

# dd2.png 是整屏(1920x1080)；窗口 window=(0,60) 536x308；客户区原点约 (8,91)
im = Image.open(d+r"\dd2.png").convert("RGB"); p=im.load()
print("dd2 size", im.size)
# 主题下拉框在客户端 y≈66 → 屏幕 y≈91+66=157
for y in (150,155,157,160):
    prev=None; seg=[]
    for x in range(55,250):
        c=p[x,y]
        if c!=prev: seg.append((x,c)); prev=c
    print("y=%d seg(last6)=%s" % (y, seg[-6:]))
