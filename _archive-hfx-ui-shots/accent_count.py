
from PIL import Image
from collections import Counter
d = r"C:\Users\nil\Desktop\hfx-rc-run"
im = Image.open(d+r"\afe-pair-light-full.png").convert("RGB"); p=im.load(); w,h=im.size
print("pair full", im.size)
# 定义 accent 判据：
#   Win11 accent 亮蓝 (#0078D4 / #005FB8 系): B 高、R 很低
def is_accent(c):
    r,g,b = c
    return b>=140 and b-r>=60 and g>=60
cnt=0; samples=[]
for y in range(h):
    for x in range(w):
        c=p[x,y]
        if is_accent(c):
            cnt+=1
            if len(samples)<12: samples.append((x,y,"#%02X%02X%02X"%c))
print("整窗 accent 像素数 =", cnt, " 总像素 =", w*h)
print("样例:", samples)
print()
c = Counter(p[x,y] for y in range(h) for x in range(w))
print("整窗最常见 8 色:", [("#%02X%02X%02X"%k,v) for k,v in c.most_common(8)])
