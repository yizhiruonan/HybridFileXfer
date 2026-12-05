
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
def cards(f, base, stroke, lab):
    im=Image.open(d+"\\"+f).convert("RGB"); p=im.load(); w,h=im.size
    # 沿 x=500（右边缘内侧，避开文字/按钮）扫描
    segs=[]; cur=None
    for y in range(h):
        c=p[500,y]
        iscard = (c==stroke)
        if iscard and cur is None: cur=y
        if not iscard and cur is not None: segs.append((cur,y-1)); cur=None
    if cur is not None: segs.append((cur,h-1))
    print("%-24s %dx%d  x=500 描边水平段: %s" % (lab,w,h,segs))
cards("afe-light-device.png",(243,243,243),(236,236,236),"light 549")
cards("h-B.png",(32,32,32),(38,38,38),"dark 527")
