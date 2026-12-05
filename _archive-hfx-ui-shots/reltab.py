
from PIL import Image
import glob, os, re
d = r"C:\Users\nil\Desktop\hfx-rc-run\rel-tab"
ts={}; click=None
for line in open(r"C:\Users\nil\Desktop\hfx-rc-run\rel-tab.log", encoding="utf-8", errors="ignore"):
    m=re.match(r"(f\d\d) t=(\d+)ms", line.strip())
    if m: ts[m.group(1)]=int(m.group(2))
    m2=re.match(r"clickAt=(\d+)", line.strip())
    if m2: click=int(m2.group(1))
print("click at", click)
rows=[]
for f in sorted(glob.glob(d+r"\f*.png")):
    n=os.path.basename(f)[:-4]
    im=Image.open(f).convert("RGB"); p=im.load(); w,h=im.size
    xs=[x for y in (28,29) for x in range(w) if p[x,y][2]>150 and p[x,y][2]-p[x,y][0]>60]
    span = (min(xs),max(xs)) if xs else (None,None)
    rows.append((n, ts.get(n,0)-click, span, h))
print("| frame | t(ms) | x span | h |")
for n,t,span,h in rows:
    print("| %s | %d | %s..%s | %d |" % (n,t,span[0],span[1],h))
