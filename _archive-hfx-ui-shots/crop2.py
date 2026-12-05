
from PIL import Image
im = Image.open(r"C:\Users\nil\Desktop\hfx-rc-run\combo-open2.png").convert("RGB")
crop = im.crop((205, 235, 760, 620))
crop.save(r"C:\Users\nil\Desktop\hfx-rc-run\combo-open2-crop.png")
print(crop.size)
