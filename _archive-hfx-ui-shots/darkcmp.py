
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
A = Image.open(d+r"\comboD-dark-idle.png").convert("RGB")
print("idle dark size", A.size)
A.crop((55,40,240,95)).resize((185*4,55*4), Image.NEAREST).save(d+r"\big_dark_idle.png")
B = Image.open(d+r"\comboB-dark.png").convert("RGB")
B.crop((55,40,240,95)).resize((185*4,55*4), Image.NEAREST).save(d+r"\big_dark_after.png")
# 边框区域像素差
pa, pb = A.load(), B.load()
pts=0; mx=0
for y in list(range(20,28))+list(range(84,96)):
    for x in range(55,240):
        aa,bb = pa[x,y], pb[x,y]
        dd = max(abs(aa[i]-bb[i]) for i in range(3))
        if dd>3: pts+=1; mx=max(mx,dd)
print("上下边框区域差异:", pts, "max", mx)
pts2=0
for x in list(range(55,68))+list(range(226,240)):
    for y in range(20,96):
        aa,bb = pa[x,y], pb[x,y]
        if max(abs(aa[i]-bb[i]) for i in range(3))>3: pts2+=1
print("左右边框区域差异:", pts2)
