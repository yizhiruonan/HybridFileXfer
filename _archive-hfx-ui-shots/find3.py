
from PIL import Image
for f in ["44-recv-running.png","42-recv-connected.png"]:
    im = Image.open("C:\\Users\\nil\\Desktop\\hfx-ui\\shots\\"+f).convert("RGB")
    px = im.load(); w,h = im.size
    bl=[(x,y) for y in range(h) for x in range(w) if px[x,y][2]>120 and px[x,y][2]-px[x,y][0]>40]
    if bl:
        xs=[p[0] for p in bl]; ys=[p[1] for p in bl]
        print(f, w, h, "blue bbox x=%d..%d y=%d..%d" % (min(xs),max(xs),min(ys),max(ys)))
    else:
        print(f, w, h, "no blue")
