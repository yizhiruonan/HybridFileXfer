
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run\tab-clean"
im = Image.open(d+"\\f00.png").convert("RGB"); p=im.load()
print("f00 size", im.size)
for y in range(20, 40):
    print(" y=%2d  x=45:%s  x=50:%s  x=140:%s" % (y, p[45,y], p[50,y], p[140,y]))
