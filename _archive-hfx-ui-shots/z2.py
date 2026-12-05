
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
for n in ("comboA-idle","comboC-light","comboB-dark"):
    im = Image.open(d+"\\"+n+".png").convert("RGB")
    c = im.crop((55,40,240,95))
    c.resize((c.width*4,c.height*4), Image.NEAREST).save(d+"\\big_"+n+".png")
print("ok")
