
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
def btn(f, color, lab):
    im = Image.open(d+"\\"+f).convert("RGB"); p=im.load(); w,h=im.size
    rows=[]
    for y in range(h):
        run=0; best=0
        for x in range(w):
            if p[x,y]==color: run+=1; best=max(best,run)
            else: run=0
        if best>100: rows.append(y)
    print("%-24s 实心按钮行 y=%d..%d (高 %d)  图高 %d" % (lab, min(rows), max(rows), max(rows)-min(rows)+1, h))
btn("afe-light-main.png",(0,95,184),"浅 main")
btn("afe-dark-main.png",(76,194,255),"深 main")
btn("afe-light-device.png",(0,95,184),"浅 device")
btn("afe-dark-device.png",(76,194,255),"深 device")
