
from PIL import Image
import glob, os
d = r"C:\Users\nil\Desktop\hfx-rc-run"
print("=== fold frames: content bottom edge + text pixel count (y 176..330) ===")
for f in sorted(glob.glob(os.path.join(d,"merge-anim-fold","f*.png"))):
    im = Image.open(f).convert("RGB"); p=im.load(); w,h=im.size
    rows=[]
    for y in range(176, min(h,331)):
        n=sum(1 for x in range(14,w-14) if sum(p[x,y])/3 < 150)
        if n>0: rows.append(y)
    cnt=sum(1 for y in range(176,min(h,331)) for x in range(14,w-14) if sum(p[x,y])/3 < 150)
    print("  %s  %dx%d  text_px=%5d  content_bottom_y=%s" % (os.path.basename(f), w, h, cnt, max(rows) if rows else "-"))

print()
print("=== pair window rows 0..4 ===")
im = Image.open(os.path.join(d,"merge-light-pair.png")).convert("RGB"); p=im.load(); w,h=im.size
for y in range(0,6):
    from collections import Counter
    print("  y=%d %s" % (y, Counter(p[x,y] for x in range(w)).most_common(2)))
print("  accent-ring pixels (0,120,212) count:", sum(1 for y in range(h) for x in range(w) if p[x,y]==(0,120,212)))
print("  accent-ring (0,95,184) count:", sum(1 for y in range(h) for x in range(w) if p[x,y]==(0,95,184)))

print()
print("=== dark main checks ===")
im = Image.open(os.path.join(d,"merge-dark-main.png")).convert("RGB"); p=im.load()
from collections import Counter
print("  bg(505,8)=%s card(300,60)=%s stroke(x=12)=%s" % (p[505,8], p[300,60], Counter(p[12,y] for y in range(40,120)).most_common(1)[0][0]))
print("  button fill top colours:", Counter(p[x,y] for y in range(206,232) for x in range(406,502)).most_common(2))
print("  underline top colours:", Counter(p[x,y] for y in range(26,34) for x in range(36,68)).most_common(2))
