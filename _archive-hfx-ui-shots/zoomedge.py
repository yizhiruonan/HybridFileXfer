
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
for f,lab in (("afe-pair-light-full.png","afe1d95"),("rel-pair-full.png","8d61220")):
    im = Image.open(d+"\\"+f).convert("RGB")
    z = im.crop((415,35,436,80)).resize((21*12,45*12), Image.NEAREST)
    z.save(d+"\\zoom_%s_right.png" % lab)
    z2 = im.crop((0,60,25,105)).resize((25*12,45*12), Image.NEAREST)
    z2.save(d+"\\zoom_%s_left.png" % lab)
print("ok")
