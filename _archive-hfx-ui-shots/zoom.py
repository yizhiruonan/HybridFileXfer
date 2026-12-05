
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
im = Image.open(d + r"\dd2.png").convert("RGB")
# 主题下拉框：从 dd2-crop 看，crop 原点(0,50)，框在 crop 内 x 65..225 y 38..72 → 屏幕 y 88..122
c = im.crop((55, 80, 245, 130)).resize((190*3, 50*3), Image.NEAREST)
c.save(d + r"\combo-zoom-after.png")
im2 = Image.open(d + r"\dd1.png").convert("RGB")
c2 = im2.crop((55, 80, 245, 130)).resize((190*3, 50*3), Image.NEAREST)
c2.save(d + r"\combo-zoom-open.png")
print("saved")
