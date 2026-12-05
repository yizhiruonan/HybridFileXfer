
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
pa = Image.open(d+r"\comboA-idle.png").convert("RGB").load()
pc = Image.open(d+r"\comboC-light.png").convert("RGB").load()
# 只看边框环（避开中间文字区 x 68..200 的 y 56..78），逐像素比对
pts=[]
for y in list(range(44,56))+list(range(78,92)):
    for x in range(55,240):
        a,c = pa[x,y], pc[x,y]
        if max(abs(a[i]-c[i]) for i in range(3))>2: pts.append((x,y,a,c))
print("边框/上下圈区域差异像素:", len(pts), pts[:5])
# 左右边框列（x 56..66 与 228..238），纵贯框高
pts2=[]
for x in list(range(55,68))+list(range(226,240)):
    for y in range(50,86):
        a,c = pa[x,y], pc[x,y]
        if max(abs(a[i]-c[i]) for i in range(3))>2: pts2.append((x,y,a,c))
print("左右边框差异像素:", len(pts2), pts2[:5])
