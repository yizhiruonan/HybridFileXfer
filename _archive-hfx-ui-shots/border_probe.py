
from PIL import Image
from collections import Counter
d = r"C:\Users\nil\Desktop\hfx-rc-run"

def card_border(f, lab):
    im = Image.open(d+"\\"+f).convert("RGB"); p=im.load(); w,h=im.size
    print("=== %s (%s)" % (lab, im.size))
    # 主窗口第一张卡片的左边框：沿 y=100 从 x=0 向右扫，找与窗口底不同的第一段
    y=100
    prev=None
    seq=[]
    for x in range(0, 60):
        c=p[x,y]
        if c!=prev: seq.append((x,"#%02X%02X%02X"%c)); prev=c
    print("  y=100 x=0..60 变化:", seq[:8])
    # 上边框：沿 x=300 从 y=40 向下
    prev=None; seq2=[]
    for yy in range(35, 70):
        c=p[300,yy]
        if c!=prev: seq2.append((yy,"#%02X%02X%02X"%c)); prev=c
    print("  x=300 y=35..70 变化:", seq2[:8])
card_border("rel-light-main.png","浅色 主窗口")
card_border("rel-dark-main.png","深色 主窗口")
