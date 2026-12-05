
from PIL import Image
import glob, os
d = r"C:\Users\nil\Desktop\hfx-rc-run"

def px(im,x,y):
    return im.load()[x,y][:3]

print("=== 取点 ===")
for f,label in [("theme-light-main.png","浅色 默认强调"),("theme-dark-main.png","深色"),("theme-light-sysaccent.png","浅色 系统强调色")]:
    p = os.path.join(d,f)
    if not os.path.exists(p): print(f,"缺失"); continue
    im = Image.open(p).convert("RGB")
    print("%-18s %s  按钮中心(453,218)=%s  窗口底(505,8)=%s  卡片底(300,60)=%s"
          % (label, im.size, px(im,453,218), px(im,505,8), px(im,300,60)))

print()
print("=== 下划线（y=28/29 上的整段）===")
for f in ["theme-light-main.png","theme-dark-main.png","theme-light-sysaccent.png"]:
    im = Image.open(os.path.join(d,f)).convert("RGB"); p=im.load()
    xs=[(x,y) for y in (28,29) for x in range(im.size[0]) if p[x,y][2]>120 and p[x,y][2]-p[x,y][0]>40]
    if xs:
        print("%-28s x=%d..%d  颜色=%s" % (f, min(a for a,b in xs), max(a for a,b in xs), p[xs[len(xs)//2][0],xs[len(xs)//2][1]]))
    else:
        print("%-28s 没找到" % f)

print()
print("=== 标签切换：下划线 x 走位 ===")
for f in sorted(glob.glob(os.path.join(d,"anim-tab","f*.png"))):
    im = Image.open(f).convert("RGB"); p=im.load()
    xs=[x for y in (28,29) for x in range(im.size[0]) if p[x,y][2]>120 and p[x,y][2]-p[x,y][0]>40]
    print("  %s  %s" % (os.path.basename(f), ("x=%d..%d" % (min(xs),max(xs))) if xs else "无"))

print()
print("=== 折叠展开：可见正文像素随帧增加（y=198..246 带的深色像素数）===")
for f in sorted(glob.glob(os.path.join(d,"anim-fold","f*.png"))):
    im = Image.open(f).convert("RGB"); p=im.load(); w,h=im.size
    n=sum(1 for y in range(198,min(h,246)) for x in range(w) if sum(p[x,y])<330)
    print("  %s %dx%d  dark_px=%d" % (os.path.basename(f), w, h, n))
