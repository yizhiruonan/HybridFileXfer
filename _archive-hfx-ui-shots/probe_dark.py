
from PIL import Image
from collections import Counter
d = r"C:\Users\nil\Desktop\hfx-rc-run"
im = Image.open(d+r"\rel-dark-main.png").convert("RGB"); p=im.load(); w,h=im.size
print("size", im.size)
pts = {
 "窗口底(4,245)": (4,245),
 "窗口底(300,245)": (300,245),
 "窗口底(300,3)": (300,3),
 "卡片底(300,100)": (300,100),
 "卡片底(300,120)": (300,120),
 "按钮填充(450,225)": (450,225),
}
for k,(x,y) in pts.items():
    print("%-22s (%3d,%3d) = #%02X%02X%02X %s" % (k,x,y,*p[x,y], p[x,y]))
print()
def top(box, name, n=6):
    x0,y0,x1,y1 = box
    c=Counter(p[x,y] for y in range(y0,y1) for x in range(x0,x1))
    print("%-22s %s" % (name, [("#%02X%02X%02X"%k, v) for k,v in c.most_common(n)]))
top((0,235,520,247), "底部窗口底条")
top((200,90,320,130), "第一张卡片内部")
top((430,210,500,240), "开始接收按钮")
top((10,55,60,75), "卡片左描边附近")
