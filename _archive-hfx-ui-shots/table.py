
from PIL import Image
import glob, os, csv
d = r"C:\Users\nil\Desktop\hfx-rc-run\tab-final2"
ts = {}
click = None
for line in open(d+r"\timing.csv", encoding="utf-8", errors="ignore"):
    line=line.strip()
    if not line: continue
    a,b = line.split(",")
    if a=="click": click=int(b)
    else: ts[a]=int(b)
print("click at %dms" % click)
print("%-6s %-8s %-10s %s" % ("frame","t(ms)","x span","w"))
for f in sorted(glob.glob(d+r"\f*.png")):
    n = os.path.basename(f)[:-4]
    im = Image.open(f).convert("RGB"); p=im.load(); w,h=im.size
    xs=[x for y in (28,29) for x in range(w) if p[x,y][2]>150 and p[x,y][2]-p[x,y][0]>60]
    span = "%d..%d"%(min(xs),max(xs)) if xs else "-"
    width = (max(xs)-min(xs)+1) if xs else 0
    print("%-6s %-8s %-10s %d" % (n, ts.get(n,"?"), span, width))
