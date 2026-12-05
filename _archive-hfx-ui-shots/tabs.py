
from PIL import Image
im = Image.open("C:\\Users\\nil\\Desktop\\hfx-ui\\shots\\01-light-recv.png").convert("RGB")
px = im.load(); w,h = im.size
# 标签栏 y=0..32：找每列有没有「非背景」像素（文字/下划线）
def ink(c):
    r,g,b = c
    return (r+g+b) < 600 or (b - r) > 40
cols = []
for x in range(w):
    n = sum(1 for y in range(4, 26) if ink(px[x,y]))
    cols.append(n)
runs = []
cur = None
for x,n in enumerate(cols):
    if n > 0:
        if cur is None: cur = [x,x]
        else: cur[1] = x
    else:
        if cur: runs.append(tuple(cur)); cur = None
if cur: runs.append(tuple(cur))
print("ink runs in tab bar:", [(a,b,(a+b)//2) for a,b in runs if b-a > 3])
