
from PIL import Image, ImageDraw, ImageFont
d = r"C:\Users\nil\Desktop\hfx-rc-run\fade2"
font = ImageFont.truetype(r"C:\Windows\Fonts\msyh.ttc", 15)
pick = [("f04","t+148ms  opacity≈0.00"),("f11","t+213ms  opacity≈0.50"),("f13","t+230ms  opacity≈0.63"),
        ("f15","t+246ms  opacity≈0.75"),("f19","t+280ms  opacity≈0.88"),("f23","t+313ms  opacity=1.00")]
crops=[]
for n,lab in pick:
    im = Image.open(d+"\\"+n+".png").convert("RGB")
    crops.append((lab, im.crop((0,0,520,269))))
pad=6; lab_h=22
W=520+12; H=len(crops)*(lab_h+269+pad)+pad
canvas=Image.new("RGB",(W,H),(255,255,255))
dr=ImageDraw.Draw(canvas)
y=pad
for lab,c in crops:
    dr.text((10,y+3), lab, fill=(20,20,20), font=font)
    canvas.paste(c,(6,y+lab_h))
    dr.rectangle((5,y+lab_h-1,5+c.width,y+lab_h+c.height), outline=(190,190,190))
    y+=lab_h+269+pad
canvas.save(r"C:\Users\nil\Desktop\hfx-rc-run\fade-montage.png")
print(canvas.size)
