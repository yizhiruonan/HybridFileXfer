
from PIL import Image
import glob, os, re
d = r"C:\Users\nil\Desktop\hfx-rc-run\fade"
ts={}; click=None
for line in open(r"C:\Users\nil\Desktop\hfx-rc-run\fade.log", encoding="utf-8", errors="ignore"):
    m=re.match(r"(f\d\d) t=(\d+)ms", line.strip())
    if m: ts[m.group(1)]=int(m.group(2))
    m2=re.match(r"clickAt=(\d+)", line.strip())
    if m2: click=int(m2.group(1))
ref = Image.open(d+r"\f34.png").convert("RGB")
frames=[(os.path.basename(f)[:-4], Image.open(f).convert("RGB")) for f in sorted(glob.glob(d+r"\f*.png"))]
w,h = ref.size
# 取内容区（避开标签栏 y<34 和底部按钮区）
box=(20, 60, w-20, min(h-60, 260))
print("ref size", ref.size, "box", box)
print("frame  t-click  meanAbsDiffVsf34")
for n,im in frames:
    if im.size[1] < box[3]: 
        print("%-6s %-8s (height %d, 内容区还没出来)" % (n, ts.get(n,0)-click if click else "?", im.size[1])); continue
    a = im.crop(box); b = ref.crop(box)
    pa, pb = a.load(), b.load()
    tot=0; cnt=0
    for y in range(0, box[3]-box[1], 4):
        for x in range(0, box[2]-box[0], 4):
            ca, cb = pa[x,y], pb[x,y]
            tot += (abs(ca[0]-cb[0])+abs(ca[1]-cb[1])+abs(ca[2]-cb[2]))/3
            cnt+=1
    print("%-6s %-8s %.1f" % (n, (ts.get(n,0)-click) if click else "?", tot/cnt))
