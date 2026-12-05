
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
A = Image.open(d+r"\comboA-idle.png").convert("RGB")
C = Image.open(d+r"\comboC-light.png").convert("RGB")
pa, pc = A.load(), C.load()
box = (55, 44, 240, 90)
diff = 0; mx = 0; pts=[]
for y in range(box[1], box[3]):
    for x in range(box[0], box[2]):
        a, c = pa[x,y], pc[x,y]
        dd = max(abs(a[0]-c[0]), abs(a[1]-c[1]), abs(a[2]-c[2]))
        if dd > 6:
            diff += 1; pts.append((x,y,a,c)); mx = max(mx, dd)
print("浅色 idle vs 选完 区域比较: 差异像素 %d 个, 最大通道差 %d" % (diff, mx))
print("前 10 个差异点:", pts[:10])
# 同时给出该区域直方图里是否有 #191919/#171717 这类焦点环黑
from collections import Counter
cA = Counter(pa[x,y] for y in range(box[1],box[3]) for x in range(box[0],box[2]))
cC = Counter(pc[x,y] for y in range(box[1],box[3]) for x in range(box[0],box[2]))
darkA = {k:v for k,v in cA.items() if sum(k)<90}
darkC = {k:v for k,v in cC.items() if sum(k)<90}
print("idle 深色(<90) 颜色:", list(darkA.items())[:5], "共", len(darkA))
print("选完 深色(<90) 颜色:", list(darkC.items())[:5], "共", len(darkC))
