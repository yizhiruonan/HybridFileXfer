
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run\tab-clean"
for n in ("f02","f03","f04"):
    im = Image.open(d+"\\"+n+".png").convert("RGB")
    im.crop((0,0,320,44)).resize((320*3,44*3), Image.NEAREST).save(d+"\\v_"+n+".png")
print("ok")
