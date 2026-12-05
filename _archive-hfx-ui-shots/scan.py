
from PIL import Image
from collections import Counter
d = r"C:\Users\nil\Desktop\hfx-rc-run"

def scan(f, label):
    im = Image.open(d + "\\" + f).convert("RGB"); p = im.load()
    print("=== " + label + " (" + f + ") ===")
    # find the combo rectangle border: scan horizontal line y=105 from x=50..250
    row = [(x, p[x,105]) for x in range(50, 260)]
    # print transitions
    prev=None
    for x,c in row:
        key = c
        if key != prev:
            print("  y=105 x=%3d %s" % (x, c))
            prev = key
scan("dd2.png", "深色 已选完")
