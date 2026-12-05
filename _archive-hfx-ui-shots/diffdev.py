
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
a = Image.open(d+"\\afe-light-device.png").convert("RGB")
b = Image.open(d+"\\afe-light-device2.png").convert("RGB")
print("old 549:", a.size, " new 527:", b.size)
# 裁到共同高度比较
h=min(a.size[1],b.size[1])
diff=0; rows=[]
for y in range(h):
    d2=sum(1 for x in range(520) if a.getpixel((x,y))!=b.getpixel((x,y)))
    if d2>0: rows.append((y,d2))
print("前 527 行差异行数:", len(rows))
print("前 20 处:", rows[:20])
print("后 20 处:", rows[-20:])
b.save(d+"\\_b527.png")
a.crop((0,0,520,527)).save(d+"\\_a527.png")
