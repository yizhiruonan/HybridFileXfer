
from PIL import Image, ImageDraw, ImageFont
d = r"C:\Users\nil\Desktop\hfx-rc-run"
f=ImageFont.truetype(r"C:\Windows\Fonts\msyh.ttc",14)
a=Image.open(d+"\\afe-light-device.png").convert("RGB")  # 549
b=Image.open(d+"\\h-B.png").convert("RGB")               # 527
ca=a.crop((0,420,520,549)); cb=b.crop((0,420,520,527))
W=520*2
H=ca.height*2+cb.height*2+70
c=Image.new("RGB",(W,H),(255,255,255)); dr=ImageDraw.Draw(c)
dr.text((4,2),"549-tall version  y=420..549",fill=(0,0,0),font=f)
c.paste(ca.resize((W,ca.height*2)),(0,20))
y=20+ca.height*2+20
dr.text((4,y),"527-tall version  y=420..527",fill=(0,0,0),font=f)
c.paste(cb.resize((W,cb.height*2)),(0,y+18))
c.save(d+"\\cmp_h.png")
print(c.size)
