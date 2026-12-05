
from PIL import Image
import glob, os, re
d = r"C:\Users\nil\Desktop\hfx-rc-run\afe-tab2"
ts={}; click=None
for line in open(r"C:\Users\nil\Desktop\hfx-rc-run\afe-tab2.log", encoding="utf-8", errors="ignore"):
    m=re.match(r"(f\d\d) t=(\d+)ms", line.strip())
    if m: ts[m.group(1)]=int(m.group(2))
    m2=re.match(r"clickAt=(\d+)", line.strip())
    if m2: click=int(m2.group(1))
print("clickAt", click)
rows=[]
for f in sorted(glob.glob(d+r"\f*.png")):
    n=os.path.basename(f)[:-4]
    im=Image.open(f).convert("RGB"); p=im.load(); w,h=im.size
    xs=[x for y in (28,29) for x in range(w) if p[x,y][2]>150 and p[x,y][2]-p[x,y][0]>60]
    rows.append((n, ts.get(n,0)-click, (min(xs),max(xs)) if xs else None))
prev=None
for n,t,sp in rows:
    if sp!=prev:
        print("%s  t=%+dms  x=%d..%d (w=%d)" % (n,t,sp[0],sp[1],sp[1]-sp[0]+1)); prev=sp
print("末帧:", rows[-1][0], "t=%+d" % rows[-1][1], rows[-1][2])
