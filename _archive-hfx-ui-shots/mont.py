
from PIL import Image, ImageDraw
d = r"C:\Users\nil\Desktop\hfx-rc-run\tab-final3"
pick = [("f00","起点 x=38"),("f02","t+67ms x=117"),("f03","t+75ms x=119"),("f04","t+83ms x=121"),
        ("f05","t+92ms x=123"),("f06","t+100ms x=124"),("f07","t+108ms x=125"),("f08","t+117ms x=126"),
        ("f09","t+125ms x=126"),("f10","t+133ms x=127"),("f11","t+142ms x=127"),("f13","t+158ms x=128 (端态)")]
row_h = 44; label_w = 150; pad = 6
W = label_w + 320 + pad*2
H = len(pick)*(row_h+pad) + pad
canvas = Image.new("RGB",(W,H),(255,255,255))
dr = ImageDraw.Draw(canvas)
y = pad
for n,lab in pick:
    im = Image.open(d+"\\"+n+".png").convert("RGB").crop((0,0,320,44))
    dr.text((pad, y+16), "%s  %s" % (n, lab), fill=(20,20,20))
    canvas.paste(im,(label_w, y))
    y += row_h+pad
canvas.save(r"C:\Users\nil\Desktop\hfx-rc-run\tab-animation-montage.png")
print(canvas.size)
