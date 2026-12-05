
import sys, glob
from PIL import Image
files = ["20-tab0-click.png","21-tab1-click.png","22-tab2-click.png","23-tab0-back-click.png","24-settings-more-click.png","25-settings-fold-click.png"]
base = "C:\\Users\\nil\\Desktop\\hfx-ui\\shots\\"
for f in files:
    im = Image.open(base+f).convert("RGB"); px = im.load(); w,h = im.size
    # 下划线：y=28..29，找强调色（蓝）像素的 x 范围
    xs = [x for x in range(w) for y in (28,29) if px[x,y][2] > 120 and px[x,y][2]-px[x,y][0] > 40]
    ul = (min(xs), max(xs)) if xs else None
    # 右侧 14 列是否出现滚动条（灰色且高度>50 的连续列）
    sb = False
    for x in range(w-14, w):
        n = sum(1 for y in range(h) if px[x,y] == (133,133,133))
        if n > 50: sb = True
    # 内容指纹：取中间一列白底 band 数量与首 band 起点
    bands = []
    col = w//2; cur = None
    for y in range(h):
        wk = px[col,y] == (255,255,255) or px[col,y] == (43,43,43) or px[col,y] == (32,32,32)
        if cur is None or cur[0] != wk:
            cur = [wk,y,y]; bands.append(cur)
        else: cur[2] = y
    big = [(a,b) for k,a,b in bands if k and b-a > 8]
    print("%-26s %dx%d underline=%s scrollbar=%s bands=%s" % (f, w, h, ul, sb, big[:4]))
