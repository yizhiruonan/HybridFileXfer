
from PIL import Image
import glob, os
d = r"C:\Users\nil\Desktop\hfx-ui\shots\anim-tab"
def runs(im, y):
    px = im.load(); w = im.size[0]
    out=[]; cur=None
    for x in range(w):
        r,g,b = px[x,y][:3]
        hit = (b > 140 and b - r > 50)
        if hit:
            if cur is None: cur=[x,x]
            else: cur[1]=x
        else:
            if cur: out.append(tuple(cur)); cur=None
    if cur: out.append(tuple(cur))
    return out
for f in sorted(glob.glob(os.path.join(d,"f*.png"))):
    im = Image.open(f).convert("RGB")
    print(os.path.basename(f), "y28:", runs(im,28), "y29:", runs(im,29))
