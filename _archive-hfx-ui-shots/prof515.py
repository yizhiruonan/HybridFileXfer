
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"

def profile(f, lab):
    im=Image.open(d+"\\"+f).convert("RGB"); p=im.load(); w,h=im.size
    print("=== %s (%dx%d)" % (lab,w,h))
    # 用 x=515（卡片右侧内边，贴近圆角内）判断卡片区域
    prev=None; out=[]
    for y in range(h):
        c=p[515,y]
        if c!=prev:
            out.append((y,"#%02X%02X%02X"%c)); prev=c
    print("  x=515:", out[:24])
profile("afe-light-device.png","light 549 (older)")
profile("h-B.png","dark 527 (h-B)")
profile("afe-light-device2.png","light 527 (device2)")
