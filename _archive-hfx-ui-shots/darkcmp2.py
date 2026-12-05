
from PIL import Image

d = r"C:\Users\nil\Desktop\hfx-rc-run"

def find_combo(f):
    im = Image.open(f).convert("RGB"); p = im.load(); w,h = im.size
    # 主题 combo 在设置页左侧，标签「主题」右边；扫 y 30..120 找 x 60..240 的矩形框
    # 用卡片底色做基准
    card = p[w-20, h//2]
    best=None
    for y in range(20, min(h-10, 130)):
        xs=[x for x in range(60,245) if p[x,y]!=card]
        if len(xs)>150:
            best=y; break
    if best is None: return im,p,card,None
    ys=[y for y in range(best, min(h, best+70)) if p[150,y]!=card]
    xs=[x for x in range(60,245) if p[x,best+10]!=card]
    return im,p,card,(min(xs),max(xs),min(ys),max(ys),best)

for f,lab in [(d+r"\comboD-dark-idle.png","深色 idle"), (d+r"\comboB-dark.png","深色 刚选完")]:
    im,p,card,box = find_combo(f)
    print(lab, "card=",card, "box=",box)
    if box:
        l,r,t,b,_ = box
        ring=[]
        for x in range(l,r+1):
            ring += [("T",p[x,t]),("T1",p[x,t+1]),("B1",p[x,b-1]),("B",p[x,b])]
        for y in range(t,b+1):
            ring += [("L",p[l,y]),("L1",p[l+1,y]),("R1",p[r-1,y]),("R",p[r,y])]
        from collections import Counter
        print("   ring common:", Counter([c for _,c in ring]).most_common(6))
        print("   ring whites(>235):", sum(1 for _,c in ring if min(c)>235), "/", len(ring))
