
from PIL import Image
from collections import Counter
d = r"C:\Users\nil\Desktop\hfx-rc-run"

def is_accent(c):
    r,g,b = c
    return b>=150 and (b-r)>=100 and g>=50

def report(f, lab):
    im = Image.open(d+"\\"+f).convert("RGB"); p=im.load(); w,h=im.size
    cnt=0; samp=[]
    for y in range(h):
        for x in range(w):
            if is_accent(p[x,y]):
                cnt+=1
                if len(samp)<6: samp.append((x,y,"#%02X%02X%02X"%p[x,y]))
    print("%-34s %dx%d  accent=%d  %s" % (lab,w,h,cnt,samp))

report("afe-pair-light-full.png",   "afe1d95 浅 配对窗（显示配对码态）")
report("afe-pair-light-active.png", "afe1d95 浅 配对窗（当前 错误态/关闭）")
report("rel-pair-full.png",         "8d61220 浅 配对窗（旧基线对照）")
