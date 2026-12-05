
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
def btn(f, color, lab):
    im = Image.open(d+"\\"+f).convert("RGB"); p=im.load(); w,h=im.size
    xs=[];ys=[]
    for y in range(h):
        for x in range(w):
            if p[x,y]==color: xs.append(x); ys.append(y)
    print("%-28s 按钮 %s bbox x=%d..%d y=%d..%d (高 %d)  图像高 %d" % (lab, "#%02X%02X%02X"%color, min(xs),max(xs),min(ys),max(ys), max(ys)-min(ys)+1, h))
btn("afe-light-device.png",(0,95,184),"浅 device 开始接收")
btn("afe-dark-device.png",(76,194,255),"深 device 开始接收")
btn("afe-light-main.png",(0,95,184),"浅 main 开始接收")
btn("afe-dark-main.png",(76,194,255),"深 main 开始接收")
