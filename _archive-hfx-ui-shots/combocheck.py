
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"

def find_box(im, y):
    p = im.load(); w,h = im.size
    # 找横向的、明显不同于卡片底的短段（下拉框描边/填充）
    row = [(x, p[x,y]) for x in range(0, w)]
    segs=[]; cur=None
    for x,c in row:
        if cur is None or c != cur[2]:
            cur=[x,x,c]; segs.append(cur)
        else:
            cur[1]=x
    return [s for s in segs if s[1]-s[0] >= 3]

for f, label in [("state-now.png","浅色 选完后"), ("after-dark-client.png","深色 选完后")]:
    im = Image.open(d+"\\"+f).convert("RGB"); p=im.load()
    print("=== %s (%s) %s ===" % (f, label, im.size))
    for y in (60, 68, 76):
        row=[(x,p[x,y]) for x in range(0,260)]
        print("  y=%d  x=50..60: %s" % (y, [row[x-0][1] for x in range(50,60)]))
    # 精确定位下拉框左右边界：找 y=68 上第一个和最后一个非卡片底像素
    y=68
    card = p[300,y]
    xs=[x for x in range(0,300) if p[x,y]!=card]
    print("  y=68 非卡片底 x 范围:", (min(xs),max(xs)) if xs else None, " 卡片底=",card)
    if xs:
        l,r=min(xs),max(xs)
        print("  右边框里侧两列 x=%d,%d → %s %s" % (r-2,r-1,p[r-2,y],p[r-1,y]))
        print("  左边框里侧两列 x=%d,%d → %s %s" % (l+1,l+2,p[l+1,y],p[l+2,y]))
