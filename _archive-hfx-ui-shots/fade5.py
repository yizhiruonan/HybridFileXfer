
from PIL import Image
import glob, os, re
d = r"C:\Users\nil\Desktop\hfx-rc-run\fade2"
ts={}; click=None
for line in open(r"C:\Users\nil\Desktop\hfx-rc-run\fade2.log", encoding="utf-8", errors="ignore"):
    m=re.match(r"(f\d\d) t=(\d+)ms", line.strip())
    if m: ts[m.group(1)]=int(m.group(2))
    m2=re.match(r"clickAt=(\d+)", line.strip())
    if m2: click=int(m2.group(1))
ref=Image.open(d+r"\f40.png").convert("RGB")
rp=ref.load()
# 找几个「最终是纯卡片白/纯文字深」的点
pts=[(300,120),(60,120),(300,200),(120,80),(450,240)]
print("final colors at pts:", [(pt, rp[pt]) for pt in pts])
print()
print("frame t-click " + " ".join("p%d"%i for i in range(len(pts))))
for f in sorted(glob.glob(d+r"\f*.png"))[:30]:
    n=os.path.basename(f)[:-4]
    im=Image.open(f).convert("RGB"); p=im.load(); w,h=im.size
    if h<269: 
        print("%-6s %-7s (h=%d)"%(n, ts.get(n,0)-click, h)); continue
    vals=[]
    for pt in pts:
        vals.append(p[pt][0])
    print("%-6s %-7s %s" % (n, ts.get(n,0)-click, " ".join("%3d"%v for v in vals)))
