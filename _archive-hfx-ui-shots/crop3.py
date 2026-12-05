
from PIL import Image
im = Image.open(r"C:\Users\nil\Desktop\hfx-rc-run\moved.png").convert("RGB")
crop = im.crop((0, 50, 550, 380))
crop.save(r"C:\Users\nil\Desktop\hfx-rc-run\moved-crop.png")
print(crop.size)
