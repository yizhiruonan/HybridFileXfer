
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
a = Image.open(d+"\\afe-light-device.png").convert("RGB").crop((0,395,520,470))
b = Image.open(d+"\\afe-dark-device.png").convert("RGB").crop((0,395,520,470))
W=520*2; H=75*2
c=Image.new("RGB",(W,H+26),(255,255,255))
from PIL import ImageDraw, ImageFont
dr=ImageDraw.Draw(c); f=ImageFont.truetype(r"C:\Windows\Fonts\msyh.ttc",14)
dr.text((4,3),"light y=395..470",fill=(0,0,0),font=f)
c.paste(a.resize((W,H)),(0,24))
c.save(d+"\\cmp_light_395.png")
c2=Image.new("RGB",(W,H+26),(255,255,255))
dr2=ImageDraw.Draw(c2); dr2.text((4,3),"dark y=395..470",fill=(0,0,0),font=f)
c2.paste(b.resize((W,H)),(0,24))
c2.save(d+"\\cmp_dark_395.png")
print("ok")
