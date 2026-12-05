
from PIL import Image, ImageDraw, ImageFont
d = r"C:\Users\nil\Desktop\hfx-rc-run\afe-tab2"
f=ImageFont.truetype(r"C:\Windows\Fonts\msyh.ttc",14)
pick=[("f00","t-45ms  x=38"),("f04","t+36ms  x=88"),("f08","t+69ms  x=107"),
      ("f12","t+103ms x=117"),("f16","t+136ms x=124"),("f20","t+173ms x=127"),
      ("f22","t+190ms x=128 (end)")]
W=340; lab=18; pad=4
H=len(pick)*(44+lab+pad)+pad
c=Image.new("RGB",(W,H),(255,255,255)); dr=ImageDraw.Draw(c)
y=pad
for n,t in pick:
    im=Image.open(d+"\\"+n+".png").convert("RGB").crop((0,0,340,44))
    dr.text((6,y+2), n+"  "+t, fill=(20,20,20), font=f)
    c.paste(im,(4,y+lab))
    dr.rectangle((3,y+lab-1,3+340,y+lab+44), outline=(180,180,180))
    y+=44+lab+pad
c.save(r"C:\Users\nil\Desktop\hfx-rc-run\afe-tab-montage.png"); print(c.size)
