
from PIL import Image, ImageDraw, ImageFont
d = r"C:\Users\nil\Desktop\hfx-rc-run"
font = ImageFont.truetype(r"C:\Windows\Fonts\msyh.ttc", 16)
items = [("comboA-idle.png","light  idle (never opened)"),
         ("comboC-light.png","light  after choosing Light"),
         ("comboD-dark-idle.png","dark  idle (never opened)"),
         ("sw-dark.png","dark  after choosing Dark")]
crops=[]
for f,lab in items:
    im = Image.open(d+"\\"+f).convert("RGB")
    c = im.crop((55,40,245,95))
    crops.append((lab, c.resize((c.width*3, c.height*3), Image.NEAREST)))
W = max(c.width for _,c in crops) + 300
H = sum(c.height+12 for _,c in crops)+12
canvas = Image.new("RGB",(W,H),(255,255,255))
dr = ImageDraw.Draw(canvas)
y=8
for lab,c in crops:
    dr.text((8,y+c.height//2-10), lab, fill=(20,20,20), font=font)
    canvas.paste(c,(290,y))
    dr.rectangle((289,y-1,290+c.width,y-1+c.height), outline=(180,180,180))
    y+=c.height+12
canvas.save(d+r"\combo-states.png")
print(canvas.size)
