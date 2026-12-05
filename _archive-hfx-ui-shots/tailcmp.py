
from PIL import Image, ImageDraw, ImageFont
d = r"C:\Users\nil\Desktop\hfx-rc-run"
f=ImageFont.truetype(r"C:\Windows\Fonts\msyh.ttc",14)
a=Image.open(d+"\\afe-light-device.png").convert("RGB").crop((0,455,520,549))
b=Image.open(d+"\\afe-light-device2.png").convert("RGB").crop((0,455,520,527))
W=520*2
H=(a.height+b.height)*2+70
c=Image.new("RGB",(W,H),(255,255,255)); dr=ImageDraw.Draw(c)
dr.text((4,2),"549 tall y=455..549",fill=(0,0,0),font=f); c.paste(a.resize((W,a.height*2)),(0,20))
y=20+a.height*2+22
dr.text((4,y),"527 tall y=455..527",fill=(0,0,0),font=f); c.paste(b.resize((W,b.height*2)),(0,y+18))
c.save(d+"\\tail_cmp.png"); print(c.size)
