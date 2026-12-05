
from PIL import Image, ImageDraw, ImageFont
d = r"C:\Users\nil\Desktop\hfx-rc-run"
im=Image.open(d+"\\afe-pair-light-full.png").convert("RGB")
c=im.crop((390,35,436,80)).resize((46*10,45*10), Image.NEAREST)
c.save(d+"\\ctx_right.png")
print(c.size)
