
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
im = Image.open(d+"\\afe-light-device.png").convert("RGB")
im.crop((0,460,520,549)).resize((520*2,89*2), Image.NEAREST).save(d+"\\light_bottom_zoom.png")
im2 = Image.open(d+"\\afe-dark-device.png").convert("RGB")
im2.crop((0,440,520,527)).resize((520*2,87*2), Image.NEAREST).save(d+"\\dark_bottom_zoom.png")
print("ok")
