
from PIL import Image
import sys, os
d = r"C:\Users\nil\Desktop\hfx-rc-run\tab-merge"
for f in sorted(os.listdir(d)):
    if not f.endswith(".png"): continue
    im = Image.open(os.path.join(d,f)).convert("RGB")
    print(f, im.size)
