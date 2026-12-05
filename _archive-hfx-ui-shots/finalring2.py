
from PIL import Image
from collections import Counter
d = r"C:\Users\nil\Desktop\hfx-rc-run"

def ring(f, lab, box=None):
    im = Image.open(d+"\\"+f).convert("RGB"); p=im.load(); w,h=im.size
    card = p[w-20, h//2]
    # 固定搜索：主题下拉框在客户区 y 45..95
    ys=[y for y in range(40,105) if sum(1 for x in range(60,245) if p[x,y]!=card)>120]
    if not ys: print(lab, "no box", card); return
    t,b = min(ys), max(ys)
    xs=[x for x in range(60,245) if p[x,(t+b)//2]!=card]
    l,r = min(xs),max(xs)
    ring=[]
    for x in range(l,r+1):
        ring += [p[x,t],p[x,t+1],p[x,b-1],p[x,b]]
    for y in range(t,b+1):
        ring += [p[l,y],p[l+1,y],p[r-1,y],p[r,y]]
    whites = sum(1 for c in ring if min(c)>235)
    print("%-18s card=%s box x=%d..%d y=%d..%d 白(>235)=%d/%d 常见=%s" % (lab, card,l,r,t,b, whites,len(ring), Counter(ring).most_common(4)))
    return (l,r,t,b)

ring("comboD-dark-idle.png", "深色 idle")
ring("sw-dark.png",        "深色 选完(深色)")
ring("sw-light.png",       "浅色 选完(浅色)")
ring("comboA-idle.png",    "浅色 idle")
