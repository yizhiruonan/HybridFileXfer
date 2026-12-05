
from PIL import Image
import glob, os
d = r"C:\Users\nil\Desktop\hfx-rc-run"
print("frame  size      fold_content_bottom_y   fold_text_px(y 176..289)")
for f in sorted(glob.glob(os.path.join(d,"merge-anim-fold","f*.png"))):
    im = Image.open(f).convert("RGB"); p=im.load(); w,h=im.size
    rows=[]; cnt=0
    for y in range(176, min(h,290)):
        hit=[x for x in range(14,w-14) if sum(p[x,y])/3 < 150]
        if hit: rows.append(y); cnt += len(hit)
    print("  %s  %dx%d   %4s   %5d" % (os.path.basename(f), w, h, max(rows) if rows else "-", cnt))
