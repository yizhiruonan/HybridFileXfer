
from PIL import Image
import glob, os, re
d = r"C:\Users\nil\Desktop\hfx-rc-run\fade"
ts={}; click=None
for line in open(r"C:\Users\nil\Desktop\hfx-rc-run\fade.log", encoding="utf-8", errors="ignore"):
    m=re.match(r"(f\d\d) t=(\d+)ms", line.strip())
    if m: ts[m.group(1)]=int(m.group(2))
    m2=re.match(r"clickAt=(\d+)", line.strip())
    if m2: click=int(m2.group(1))
ref = Image.open(d+r"\f34.png").convert("RGB").load()
print("frame t-click  %像素差>8   最大差   内容区平均亮度")
for f in sorted(glob.glob(d+r"\f*.png"))[:12]:
    n=os.path.basename(f)[:-4]
    im=Image.open(f).convert("RGB"); p=im.load(); w,h=im.size
    if h < 260:
        print("%-6s %-7s (height %d)" % (n, ts.get(n,0)-click, h)); continue
    diff=0; cnt=0; mx=0; s=0
    for y in range(60,260,2):
        for x in range(20,w-20,2):
            c=p[x,y]; r=ref[x,y]
            dd=max(abs(c[i]-r[i]) for i in range(3))
            if dd>8: diff+=1
            mx=max(mx,dd); s+=sum(c)/3; cnt+=1
    print("%-6s %-7s %6.2f%%    %3d    %.1f" % (n, ts.get(n,0)-click, 100*diff/cnt, mx, s/cnt))
