
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
im = Image.open(d+r"\dkopen.png").convert("RGB")
im.crop((0,20,400,320)).resize((400*2,300*2), Image.NEAREST).save(d+r"\dkopen-crop.png")
print("ok")
