
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
im=Image.open(d+"\\afe-pair-light-full.png").convert("RGB")
im.crop((415,40,436,75)).resize((21*14,35*14), Image.NEAREST).save(d+"\\zoom_4px.png")
print("ok")
