
from PIL import Image
from collections import Counter
import os
d = r"C:\Users\nil\Desktop\hfx-rc-run"

for f in ["theme-light-main.png","theme-dark-main.png","theme-light-sysaccent.png"]:
    im = Image.open(os.path.join(d,f)).convert("RGB"); p=im.load()
    c = Counter(p[x,y] for y in range(26,34) for x in range(36,68))
    print(f, "underline top3:", c.most_common(3))

print()
print("title band, brightest (dark mode primary text):")
im = Image.open(os.path.join(d,"theme-dark-main.png")).convert("RGB"); p=im.load()
best=None; bl=-1
for y in range(54,80):
    for x in range(70,210):
        r,g,b=p[x,y]; l=0.299*r+0.587*g+0.114*b
        if l>bl: bl=l; best=(r,g,b)
print("  ", best)

print()
print("card stroke: column x=12 rows 40..90 (light) / dark")
for f in ["theme-light-main.png","theme-dark-main.png"]:
    im = Image.open(os.path.join(d,f)).convert("RGB"); p=im.load()
    c = Counter(p[12,y] for y in range(40,120))
    print("  ",f,c.most_common(2))
