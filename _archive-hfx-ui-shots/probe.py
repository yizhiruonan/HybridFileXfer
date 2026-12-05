
import sys
from collections import Counter
from PIL import Image

def load(p):
    return Image.open(p).convert("RGB")

def darkest(im, box):
    px = im.crop(box).load()
    w,h = box[2]-box[0], box[3]-box[1]
    best=None; bl=1e9
    for y in range(h):
        for x in range(w):
            r,g,b = px[x,y]
            l = 0.299*r+0.587*g+0.114*b
            if l < bl: bl=l; best=(r,g,b)
    return best

def main(path, mode):
    im = load(path)
    w,h = im.size
    print("=== %s  %dx%d  (%s) ===" % (path.split("\\")[-1], w, h, mode))
    if mode=="light":
        exp = {"SolidBackgroundFillColorBase #F3F3F3":(0xF3,0xF3,0xF3),
               "CardBackgroundFillColorDefault #FBFBFB":(0xFB,0xFB,0xFB),
               "CardStrokeColorDefault #ECECEC":(0xEC,0xEC,0xEC),
               "ControlStrokeColorDefault #E4E4E4":(0xE4,0xE4,0xE4),
               "TextFillColorPrimary #1A1A1A":(0x1A,0x1A,0x1A),
               "TextFillColorSecondary #5F5F5F":(0x5F,0x5F,0x5F),
               "TextFillColorTertiary #8A8A8A":(0x8A,0x8A,0x8A),
               "AccentFillColorDefault #0078D4":(0x00,0x78,0xD4)}
    else:
        exp = {"SolidBackgroundFillColorBase #202020":(0x20,0x20,0x20),
               "CardBackgroundFillColorDefault #2B2B2B":(0x2B,0x2B,0x2B),
               "CardStrokeColorDefault #262626":(0x26,0x26,0x26),
               "ControlStrokeColorDefault #3A3A3A":(0x3A,0x3A,0x3A),
               "TextFillColorPrimary #FFFFFF":(0xFF,0xFF,0xFF),
               "TextFillColorSecondary #CFCFCF":(0xCF,0xCF,0xCF),
               "TextFillColorTertiary #9B9B9B":(0x9B,0x9B,0x9B),
               "AccentFillColorDefault #4CC2FF":(0x4C,0xC2,0xFF)}
    c = Counter(im.getdata())
    for k,v in exp.items():
        print("  %-46s px=%6d %s" % (k, c[v], "✓" if c[v]>0 else "✗ 一个都没有"))
    print("  --- 画面里出现最多的 10 个颜色 ---")
    for col,n in c.most_common(10):
        print("    #%02X%02X%02X  %6d" % (col[0],col[1],col[2],n))
    print("  取点：")
    for name,box in [("正文/标题区 最深像素",(70,54,210,80)),
                     ("次要文字区 最深像素",(70,84,240,102)),
                     ("第三级文字区 最深像素",(20,148,90,166))]:
        print("    %-18s %s  box=%s" % (name, darkest(im, box), box))

if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2])
