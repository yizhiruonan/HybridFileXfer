
from PIL import Image
im = Image.open("C:\\Users\\nil\\Desktop\\hfx-ui\\shots\\42-recv-connected.png").convert("RGB")
px = im.load(); w,h = im.size
# 找底部区域里「红色系」像素（停止接收是 danger 描边红 #C42B1C）
xs=[];ys=[]
for y in range(h-60,h):
    for x in range(w):
        r,g,b = px[x,y]
        if r>140 and r-g>60 and r-b>60:
            xs.append(x); ys.append(y)
print("danger px bbox:", (min(xs),min(ys),max(xs),max(ys)) if xs else None, "count", len(xs))
# 顺便看底部有没有蓝色主按钮
bl=[(x,y) for y in range(h-60,h) for x in range(w) if px[x,y][2]>120 and px[x,y][2]-px[x,y][0]>40]
print("blue px count in footer:", len(bl))
