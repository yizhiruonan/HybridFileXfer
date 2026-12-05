
from PIL import Image, ImageDraw, ImageFont
d = r"C:\Users\nil\Desktop\hfx-rc-run"
font  = ImageFont.truetype(r"C:\Windows\Fonts\msyh.ttc", 16)
small = ImageFont.truetype(r"C:\Windows\Fonts\msyh.ttc", 13)

light = Image.open(d+r"\rel-light-main.png").convert("RGB")
dark  = Image.open(d+r"\rel-dark-main.png").convert("RGB")
pair  = Image.open(d+r"\rel-pair-full.png").convert("RGB")

W = 1036
H = 30 + 247 + 40 + 24 + 175 + 40 + 160
canvas = Image.new("RGB",(W,H),(255,255,255))
dr = ImageDraw.Draw(canvas)
y0 = 28
dr.text((10, 6), "浅色 main (theme_mode=1)", fill=(20,20,20), font=font)
canvas.paste(light,(10,y0))
dr.text((540, 6), "深色 main (theme_mode=2)", fill=(20,20,20), font=font)
canvas.paste(dark,(540,y0))

y1 = y0 + 247 + 34
dr.text((10, y1), "配对窗口 full 436x175: 标题栏 #F1F3F9 / 主体 #F0F0F0 / 按钮环 #0078D4", fill=(20,20,20), font=font)
canvas.paste(pair,(10,y1+24))

yy = y1 + 24 + 175 + 26
dr.text((10, yy), "逐点 RGB (light / dark):", fill=(20,20,20), font=font)
yy += 24
items = [("#F3F3F3 窗口底 Base","#202020"),("#FBFBFB 卡片底 Card","#2B2B2B"),
         ("#ECECEC 描边 Stroke","#262626"),("#005FB8 填充 AccentFill","#4CC2FF")]
for i,(l3,l4) in enumerate(items):
    x = 14 + i*255
    for j,(hexv) in enumerate((l3.split()[0], l4)):
        c = tuple(int(hexv[k:k+2],16) for k in (1,3,5))
        dr.rectangle((x, yy+j*30, x+30, yy+j*30+24), fill=c, outline=(140,140,140))
        dr.text((x+36, yy+j*30+4), hexv, fill=(20,20,20), font=small)
    dr.text((x, yy+64), l3.split(" ",1)[1], fill=(90,90,90), font=small)
canvas.save(d+r"\rel-verify.png")
print(canvas.size)
