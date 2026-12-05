
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
im = Image.open(d+"\\afe-light-device.png").convert("RGB"); p=im.load()
print("浅色 470..549 每行 x=260 颜色 + 是否有非底色像素数量")
for y in range(468, 549):
    nonbase = sum(1 for x in range(0,520,2) if p[x,y]!=(243,243,243))
    print("  y=%3d  x260=#%02X%02X%02X  非底像素=%d" % (y,*p[260,y],nonbase))
