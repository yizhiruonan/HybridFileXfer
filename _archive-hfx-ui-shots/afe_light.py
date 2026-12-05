
from PIL import Image
from collections import Counter
d = r"C:\Users\nil\Desktop\hfx-rc-run"
im = Image.open(d+r"\afe-light-main.png").convert("RGB"); p=im.load(); w,h=im.size
print("size", im.size)
for k,(x,y) in {"窗口底(300,245)":(300,245),"窗口底(300,3)":(300,3),"卡片底(300,120)":(300,120),"按钮(450,225)":(450,225)}.items():
    print("%-18s = #%02X%02X%02X" % (k,*p[x,y]))
# 描边：沿 y=100 从左向右；沿 x=300 从上向下
prev=None; seq=[]
for x in range(0,60):
    c=p[x,100]
    if c!=prev: seq.append((x,"#%02X%02X%02X"%c)); prev=c
print("y=100 x0..60:", seq[:10])
prev=None; seq=[]
for y in range(35,70):
    c=p[300,y]
    if c!=prev: seq.append((y,"#%02X%02X%02X"%c)); prev=c
print("x=300 y35..70:", seq[:10])
def top(box,name,n=4):
    x0,y0,x1,y1=box
    c=Counter(p[x,y] for y in range(y0,y1) for x in range(x0,x1))
    print("%-16s %s" % (name, [("#%02X%02X%02X"%k,v) for k,v in c.most_common(n)]))
top((0,235,520,247),"底部窗口底条")
top((200,90,320,130),"第一张卡片内")
top((430,210,500,240),"开始接收按钮")
