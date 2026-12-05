
from PIL import Image
import glob, os
d = r"C:\Users\nil\Desktop\hfx-rc-run\tab-clean"
print("frame  underline(y=28..29) span  colour")
prev=None
for f in sorted(glob.glob(d+r"\f*.png")):
    im = Image.open(f).convert("RGB"); p=im.load(); w,h=im.size
    xs=[x for y in (28,29) for x in range(w) if p[x,y][2]>150 and p[x,y][2]-p[x,y][0]>60]
    s = ("%d..%d"%(min(xs),max(xs))) if xs else "-"
    col = p[min(xs),28] if xs else None
    mark = "" if s!=prev else "  ="
    print("%-9s %-9s %s%s" % (os.path.basename(f), s, col if col else "", mark))
    prev=s
