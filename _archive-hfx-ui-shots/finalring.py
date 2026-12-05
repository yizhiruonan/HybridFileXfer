
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
def ring(f, lab):
    im = Image.open(d+"\\"+f).convert("RGB"); p=im.load(); w,h=im.size
    card = p[w-20, h//2]
    # 主题下拉框区域固定在客户区左上；找框
    ys=[y for y in range(20,130) if sum(1 for x in range(60,245) if p[x,y]!=card)>150]
    t = min(ys) if ys else None
    if t is None: print(lab,"no box"); return
    b = max(ys)
    xs=[x for x in range(60,245) if p[x,(t+b)//2]!=card]
    l,r = min(xs),max(xs)
    from collections import Counter
    ring=[]
    for x in range(l,r+1):
        ring += [p[x,t],p[x,t+1],p[x,b-1],p[x,b]]
    for y in range(t,b+1):
        ring += [p[l,y],p[l+1,y],p[r-1,y],p[r,y]]
    print("%-16s card=%s box x=%d..%d y=%d..%d  白(>235)像素=%d/%d  常见=%s" % (
        lab, card, l,r,t,b, sum(1 for c in ring if min(c)>235), len(ring), Counter(ring).most_common(4)))
ring("sw-light.png","浅色 选完后")
ring("sw-dark.png","深色 选完后")
ring("comboD-dark-idle.png","深色 idle")
