
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
def is_accent(c):
    r,g,b=c
    return b>=150 and (b-r)>=100 and g>=50
for f,lab in (("afe-pair-light-full.png","afe1d95 浅 pair"),("afe-pair-light-active.png","afe1d95 浅 pair(err)")):
    im=Image.open(d+"\\"+f).convert("RGB"); p=im.load(); w,h=im.size
    # 客户区: x 8..428, y 31..167
    cnt=0; out=0
    for y in range(h):
        for x in range(w):
            if is_accent(p[x,y]):
                if 8<=x<w-8 and 31<=y<h-8: cnt+=1
                else: out+=1
    print("%-24s 客户区内=%d 客户区外(边框/阴影)=%d" % (lab,cnt,out))
