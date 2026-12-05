
from PIL import Image
from collections import Counter
import os
d = r"C:\Users\nil\Desktop\hfx-rc-run"

def btn(f):
    im = Image.open(os.path.join(d,f)).convert("RGB"); p=im.load()
    # button rect approx x 402..505, y 203..234 -> sample interior away from glyphs is hard;
    # take the most common colour in the rect (solid fill dominates over glyph pixels)
    c = Counter(p[x,y] for y in range(206,232) for x in range(406,502))
    return c.most_common(3)

for f in ["theme-light-main.png","theme-dark-main.png","theme-light-sysaccent.png"]:
    print(f, btn(f)[:2])

print()
print("underline rows (x=145 centre), light:")
im = Image.open(os.path.join(d,"theme-light-main.png")).convert("RGB"); p=im.load()
for y in range(26,33):
    print("  y=%d %s" % (y,p[145,y]))
print("underline rows (x=145), dark:")
im = Image.open(os.path.join(d,"theme-dark-main.png")).convert("RGB"); p=im.load()
for y in range(26,33):
    print("  y=%d %s" % (y,p[145,y]))
print("underline rows (x=145), light+sysaccent:")
im = Image.open(os.path.join(d,"theme-light-sysaccent.png")).convert("RGB"); p=im.load()
for y in range(26,33):
    print("  y=%d %s" % (y,p[145,y]))

print()
print("text colours: darkest in title band (70..210, 54..80)")
for f in ["theme-light-main.png","theme-dark-main.png"]:
    im = Image.open(os.path.join(d,f)).convert("RGB"); p=im.load()
    best=None; bl=1e9
    for y in range(54,80):
        for x in range(70,210):
            r,g,b=p[x,y]; l=0.299*r+0.587*g+0.114*b
            if l<bl: bl=l; best=(r,g,b)
    print("  ",f,best)
