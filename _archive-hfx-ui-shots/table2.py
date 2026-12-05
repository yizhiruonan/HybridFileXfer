
from PIL import Image
import glob, os, re
d = r"C:\Users\nil\Desktop\hfx-rc-run\tab-final3"
ts = {}
click=None
for line in open(r"C:\Users\nil\Desktop\hfx-rc-run\tab-final3.log", encoding="utf-8", errors="ignore"):
    m = re.match(r"(f\d\d) t=(\d+)ms", line.strip())
    if m: ts[m.group(1)]=int(m.group(2))
    m2 = re.match(r"clickAt=(\d+)", line.strip())
    if m2: click=int(m2.group(1))
print("click at %d ms" % click)
print("| frame | t (ms, 相对点击后) | 下划线 x 区间 | 宽 |")
print("|---|---|---|---|")
rows=[]
for f in sorted(glob.glob(d+r"\f*.png")):
    n = os.path.basename(f)[:-4]
    im = Image.open(f).convert("RGB"); p=im.load(); w,h=im.size
    xs=[x for y in (28,29) for x in range(w) if p[x,y][2]>150 and p[x,y][2]-p[x,y][0]>60]
    span = "%d..%d"%(min(xs),max(xs)) if xs else "-"
    width = (max(xs)-min(xs)+1) if xs else 0
    t = ts.get(n)
    rel = (t-click) if (t is not None and click is not None) else None
    rows.append((n,t,rel,span,width))
for n,t,rel,span,width in rows:
    print("| %s | %s | %s | %d |" % (n, ("%d"%rel) if rel is not None else "?", span, width))
