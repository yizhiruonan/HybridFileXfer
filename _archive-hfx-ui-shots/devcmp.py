
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"

def analyze(f, lab, base):
    im = Image.open(d+"\\"+f).convert("RGB"); p=im.load(); w,h=im.size
    print("=== %s  %dx%d" % (lab, w, h))
    # 沿 x=10 竖扫，记录与窗口底不同的段的起止
    segs=[]; cur=None
    for y in range(h):
        c=p[10,y]
        isbase = (c==base)
        if not isbase and cur is None: cur=y
        if isbase and cur is not None:
            segs.append((cur,y-1)); cur=None
    if cur is not None: segs.append((cur,h-1))
    print("  x=10 非窗口底段:", segs)
    # 底部按钮行
    for y in range(h-1, 0, -1):
        row=[p[x,y] for x in range(0,w,4)]
        if len(set(row))>2:
            print("  最后一处有内容的行 y=%d" % y); break

analyze("afe-light-device.png","浅 设备页（afe1d95）", (243,243,243))
analyze("afe-dark-device.png","深 设备页（afe1d95）", (32,32,32))
