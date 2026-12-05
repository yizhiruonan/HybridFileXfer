
from PIL import Image
from collections import Counter
import os
d = r"C:\Users\nil\Desktop\hfx-rc-run"
im = Image.open(os.path.join(d,"merge-light-pair.png")).convert("RGB"); p=im.load(); w,h=im.size
print("size", w, h)
print("caption band (y 4..22) top colours:", Counter(p[x,y] for y in range(4,23) for x in range(w)).most_common(4))
print("body band (y 30..60) top colours:", Counter(p[x,y] for y in range(30,61) for x in range(w)).most_common(3))
print("footer band (y 120..160):", Counter(p[x,y] for y in range(120,160) for x in range(w)).most_common(3))
print("points: (5,10)=%s (200,10)=%s (5,80)=%s (300,80)=%s" % (p[5,10],p[200,10],p[5,80],p[300,80]))
