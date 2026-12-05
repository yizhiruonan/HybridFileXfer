
from PIL import Image
im = Image.open(r"C:\Users\nil\Desktop\hfx-rc-run\combo3.png").convert("RGB")
im.crop((0, 50, 560, 400)).save(r"C:\Users\nil\Desktop\hfx-rc-run\combo3-crop.png")
print("ok")
