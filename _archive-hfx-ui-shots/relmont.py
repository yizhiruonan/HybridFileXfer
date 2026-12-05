
from PIL import Image, ImageDraw, ImageFont
d = r"C:\Users\nil\Desktop\hfx-rc-run\rel-tab"
font = ImageFont.truetype(r"C:\Windows\Fonts\msyh.ttc", 15)
pick = [("f01","t+6ms   x=38"),("f03","t+27ms  x=80"),("f05","t+44ms  x=93"),
        ("f07","t+65ms  x=104"),("f09","t+82ms  x=111"),("f11","t+101ms x=116"),
        ("f13","t+139ms x=123"),("f15","t+180ms x=127"),("f16","t+222ms x=128 (端态)")]
pad=4; lab_h=20
W=320+12
H=len(pick)*(44+lab_h+pad)+pad
canvas=Image.new("RGB",(W,H),(255,255,255))
dr=ImageDraw.Draw(canvas)
y=pad
for n,lab in pick:
    im=Image.open(d+"\\"+n+".png").convert("RGB").crop((0,0,320,44))
    dr.text((8,y+2), n+"  "+lab, fill=(20,20,20), font=font)
    canvas.paste(im,(6,y+lab_h))
    dr.rectangle((5,y+lab_h-1,5+320,y+lab_h+44), outline=(185,185,185))
    y+=44+lab_h+pad
canvas.save(r"C:\Users\nil\Desktop\hfx-rc-run\rel-tab-montage.png")
print(canvas.size)
