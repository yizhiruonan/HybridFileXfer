
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
im = Image.open(d + r"\state-now.png").convert("RGB")
c = im.crop((55, 50, 215, 92))
c = c.resize((c.width*4, c.height*4), Image.NEAREST)
c.save(d + r"\zoom-light-after.png")
print(c.size)
