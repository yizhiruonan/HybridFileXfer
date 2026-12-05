
from PIL import Image
from collections import Counter
d = r"C:\Users\nil\Desktop\hfx-rc-run"
im = Image.open(d+r"\afe-pair-light-full.png").convert("RGB"); p=im.load(); w,h=im.size

# 标题栏区域 = 顶部约 30px；客户区 = 30..h
def strict_accent(c):
    r,g,b=c
    # 严格：接近 Win11 accent 蓝（#0078D4/#005FB8/#4CC2FF 系），R 很低
    return b>=150 and r<=60 and 60<=g<=210
for name, y0, y1 in (("标题栏", 0, 30), ("客户区", 30, h)):
    cnt=0; samp=[]
    for y in range(y0,y1):
        for x in range(w):
            if strict_accent(p[x,y]):
                cnt+=1
                if len(samp)<8: samp.append((x,y,"#%02X%02X%02X"%p[x,y]))
    print("%-8s strict accent = %d  %s" % (name, cnt, samp))

print()
# 取消按钮区域
reg = (320, 110, 425, 160)
c = Counter(p[x,y] for y in range(reg[1],reg[3]) for x in range(reg[0],reg[2]))
print("取消按钮区常见色:", [("#%02X%02X%02X"%k,v) for k,v in c.most_common(8)])
print()
# 精确扫描按钮边框（找到按钮外框列/行）
# 先看按钮大致边界：找 #D0D0D0 描边
xs=[]; ys=[]
for y in range(100,175):
    for x in range(300,436):
        if p[x,y] in ((208,208,208),(0xD0,0xD0,0xD0)):
            xs.append(x); ys.append(y)
print("D0D0D0 描边范围 x=%s..%s y=%s..%s" % (min(xs),max(xs),min(ys),max(ys)))
