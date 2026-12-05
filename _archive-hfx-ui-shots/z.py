
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run\tab-clean"
for n in ("f00","f03","f04","f05","f40"):
    im = Image.open(d+"\\"+n+".png").convert("RGB")
    im.crop((0,0,520,44)).resize((520*2,44*2), Image.NEAREST).save(d+"\\z_"+n+".png")
print("ok")
