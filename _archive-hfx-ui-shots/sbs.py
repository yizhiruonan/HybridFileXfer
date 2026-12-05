
from PIL import Image, ImageDraw, ImageFont
d = r"C:\Users\nil\Desktop\hfx-rc-run"
f=ImageFont.truetype(r"C:\Windows\Fonts\msyh.ttc",14)
a=Image.open(d+"\\afe-light-device.png").convert("RGB")
b=Image.open(d+"\\afe-light-device2.png").convert("RGB")
W=a.width+b.width+30
H=max(a.height,b.height)+26
c=Image.new("RGB",(W,H),(255,255,255)); dr=ImageDraw.Draw(c)
dr.text((6,4),"549 tall",fill=(0,0,0),font=f); dr.text((a.width+20,4),"527 tall",fill=(0,0,0),font=f)
c.paste(a,(0,24)); c.paste(b,(a.width+20,24))
c.save(d+"\\side_by_side.png")
print(c.size)
