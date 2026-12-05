
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"

def rows(f, lab):
    im = Image.open(d+"\\"+f).convert("RGB"); p=im.load(); w,h=im.size
    print("=== %s (%dx%d)" % (lab,w,h))
    # 找卡片描边的水平线：沿 x=260 扫描，输出颜色变化
    prev=None; out=[]
    for y in range(h):
        c=p[260,y]
        if c!=prev:
            out.append((y,"#%02X%02X%02X"%c)); prev=c
    # 压缩：只保留变化点
    print("  x=260 变化点:", out)
rows("afe-light-device.png","浅")
rows("afe-dark-device.png","深")
