
from PIL import Image
for n in ("dd1","dd2"):
    im = Image.open(r"C:\Users\nil\Desktop\hfx-rc-run\%s.png" % n).convert("RGB")
    im.crop((0,50,560,400)).save(r"C:\Users\nil\Desktop\hfx-rc-run\%s-crop.png" % n)
print("ok")
