
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
im = Image.open(d+r"\afe-pair-light-full.png").convert("RGB"); p=im.load(); w,h=im.size
print("=== 水平扫过按钮中线 y=138, x=318..420 ===")
prev=None
for x in range(316, 424):
    c=p[x,138]
    if c!=prev:
        print("  x=%3d #%02X%02X%02X" % (x,*c)); prev=c
print()
print("=== 垂直扫过按钮中线 x=368, y=112..160 ===")
prev=None
for y in range(110, 162):
    c=p[368,y]
    if c!=prev:
        print("  y=%3d #%02X%02X%02X" % (y,*c)); prev=c
print()
print("=== 对比: 8d61220 同一按钮（rel-pair-full.png）===")
im2 = Image.open(d+r"\rel-pair-full.png").convert("RGB"); p2=im2.load()
prev=None
for x in range(316, 424):
    c=p2[x,138]
    if c!=prev:
        print("  x=%3d #%02X%02X%02X" % (x,*c)); prev=c
