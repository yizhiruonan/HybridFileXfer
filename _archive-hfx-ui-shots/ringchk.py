
from PIL import Image
from collections import Counter
d = r"C:\Users\nil\Desktop\hfx-rc-run"
def is_accent(c):
    r,g,b=c
    return b>=150 and (b-r)>=100 and g>=50
for f in ("afe-pair-light-full.png","afe-pair-light-active.png","afe-pair-dark-full.png","rel-pair-full.png"):
    im=Image.open(d+"\\"+f).convert("RGB"); p=im.load(); w,h=im.size
    tot=0; inside=0
    for y in range(h):
        for x in range(w):
            if is_accent(p[x,y]):
                tot+=1
                if 8<=x<w-8 and 31<=y<h-8: inside+=1
    print("%-28s accent total=%-4d inside_client=%d" % (f,tot,inside))
print()
print("=== 按钮环厚度：水平扫 y=138 ===")
for f in ("afe-pair-light-active.png","rel-pair-full.png"):
    im=Image.open(d+"\\"+f).convert("RGB"); p=im.load()
    print("--",f)
    prev=None
    for x in range(318, 420):
        c=p[x,138]
        if c!=prev:
            print("   x=%3d #%02X%02X%02X"%(x,*c)); prev=c
