
from PIL import Image
from collections import Counter
d = r"C:\Users\nil\Desktop\hfx-rc-run"
im = Image.open(d+"\\afe-dark-main2.png").convert("RGB"); p=im.load(); w,h=im.size
print("dark main", im.size)
for k,(x,y) in {"窗口底(300,245)":(300,245),"窗口底(300,3)":(300,3),"卡片底(300,120)":(300,120),"按钮(450,225)":(450,225)}.items():
    print("%-18s = #%02X%02X%02X" % (k,*p[x,y]))
prev=None;seq=[]
for x in range(0,60):
    c=p[x,100]
    if c!=prev: seq.append((x,"#%02X%02X%02X"%c)); prev=c
print("y=100:",seq[:8])
prev=None;seq=[]
for y in range(35,70):
    c=p[300,y]
    if c!=prev: seq.append((y,"#%02X%02X%02X"%c)); prev=c
print("x=300:",seq[:8])
def top(box,name,n=3):
    x0,y0,x1,y1=box
    c=Counter(p[x,y] for y in range(y0,y1) for x in range(x0,x1))
    print("%-14s %s" % (name, [("#%02X%02X%02X"%k,v) for k,v in c.most_common(n)]))
top((0,235,520,247),"底部条"); top((200,90,320,130),"卡片内"); top((430,210,500,240),"按钮")

print()
def is_accent(c):
    r,g,b=c
    return b>=150 and (b-r)>=100 and g>=50
for f,lab in (("afe-pair-dark-full.png","dark pair"),("afe-pair-light-full.png","light pair")):
    im2=Image.open(d+"\\"+f).convert("RGB"); p2=im2.load(); w2,h2=im2.size
    inside=0; outside=0; samp=[]
    for y in range(h2):
        for x in range(w2):
            if is_accent(p2[x,y]):
                if 8<=x<w2-8 and 31<=y<h2-8: inside+=1; samp.append((x,y,"#%02X%02X%02X"%p2[x,y]))
                else: outside+=1
    print("%-12s 客户区内 accent=%d  边框/阴影=%d  %s" % (lab, inside, outside, samp[:5]))
