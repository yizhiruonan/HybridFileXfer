
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
for f in ("afe-light-device.png","afe-light-device2.png","afe-dark-device.png"):
    im=Image.open(d+"\\"+f).convert("RGB"); p=im.load(); w,h=im.size
    # 找 #005FB8 / #4CC2FF 实心按钮行
    col=(0,95,184) if "light" in f else (76,194,255)
    rows=[]
    for y in range(h):
        run=0;best=0
        for x in range(w):
            if p[x,y]==col: run+=1;best=max(best,run)
            else: run=0
        if best>100: rows.append(y)
    print("%-22s %dx%d  按钮行 %s..%s  按钮下方留白 %d" % (f,w,h,min(rows),max(rows),h-1-max(rows)))
