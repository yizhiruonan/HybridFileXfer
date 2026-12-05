
from PIL import Image
for f in ["26-sys-accent.png","27-message.png"]:
    p = "C:\\Users\\nil\\Desktop\\hfx-ui\\shots\\"+f
    im = Image.open(p).convert("RGB"); px = im.load(); w,h = im.size
    sb = False
    for x in range(w-14, w):
        n = sum(1 for y in range(h) if px[x,y] == (133,133,133))
        if n > 50: sb = True
    print(f, w, h, "scrollbar=", sb, "btn=", px[450,218] if h>218 else None, "underline=", px[52,29])
