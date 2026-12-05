
from PIL import Image
import glob, os, re
d = r"C:\Users\nil\Desktop\hfx-rc-run\fade2"
ts={}; click=None
for line in open(r"C:\Users\nil\Desktop\hfx-rc-run\fade2.log", encoding="utf-8", errors="ignore"):
    m=re.match(r"(f\d\d) t=(\d+)ms", line.strip())
    if m: ts[m.group(1)]=int(m.group(2))
    m2=re.match(r"clickAt=(\d+)", line.strip())
    if m2: click=int(m2.group(1))
ref=Image.open(d+r"\f40.png").convert("RGB").load()
print("frame  t-click  bright(newpage area)  diff-vs-final")
for f in sorted(glob.glob(d+r"\f*.png")):
    n=os.path.basename(f)[:-4]
    im=Image.open(f).convert("RGB"); p=im.load(); w,h=im.size
    if h<269: 
        print("%-6s %-7s (old page h=%d)"%(n, ts.get(n,0)-click, h)); continue
    s=0;cnt=0;tot=0
    for y in range(70,250,2):
        for x in range(20,w-20,2):
            c=p[x,y]; r=ref[x,y]
            s+=sum(c)/3; cnt+=1
            tot+=max(abs(c[i]-r[i]) for i in range(3))
    print("%-6s %-7s %8.2f   %6.2f" % (n, ts.get(n,0)-click, s/cnt, tot/cnt))
