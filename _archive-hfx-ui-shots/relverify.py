
from PIL import Image, ImageDraw, ImageFont
d = r"C:\Users\nil\Desktop\hfx-rc-run"
font  = ImageFont.truetype(r"C:\Windows\Fonts\msyh.ttc", 16)
small = ImageFont.truetype(r"C:\Windows\Fonts\msyh.ttc", 13)

sw = [("#F3F3F3","#202020"), ("#FBFBFB","#2B2B2B"), ("#ECECEC","#262626"), ("#005FB8","#4CC2FF")]
names = ["窗口底 WinUI Base","卡片底 CardBackground","描边 CardStroke","填充 AccentFill"]

light = Image.open(d+r"\rel-light-main.png").convert("RGB")
dark  = Image.open(d+r"\rel-dark-main.png").convert("RGB")
pair  = Image.open(d+r"\rel-pair-full.png").convert("RGB")

W = 520 + 40 + 436 + 40
H = 30 + max(247, 175) + 250
canvas = Image.new("RGB",(W,H),(255,255,255))
dr = ImageDraw.Draw(canvas)
y0 = 30
dr.text((10, 6), "浅色 主窗口 (theme_mode=1)", fill=(20,20,20), font=font)
canvas.paste(light,(10,y0))
dr.text((540, 6), "深色 主窗口 (theme_mode=2)", fill=(20,20,20), font=font)
canvas.paste(dark,(540,y0))
y1 = y0 + 247 + 40
dr.text((10, y1), "配对窗口 (整窗 436x175)：标题栏 / 主体 / 按钮环", fill=(20,20,20), font=font)
canvas.paste(pair,(10,y1+24))

# 色板
yy = y1 + 24 + 175 + 26
dr.text((10, yy), "逐点取色（左=浅色 / 右=深色）:", fill=(20,20,20), font=font)
yy += 26
for i,(l,dd) in enumerate(sw):
    x = 14 + i*180
    for j,(hexv,lab) in enumerate(((l,names[i]+" 浅"),(dd,names[i]+" 深"))):
        c = tuple(int(hexv[k:k+2],16) for k in (1,3,5))
        dr.rectangle((x, yy+j*26, x+26, yy+j*26+20), fill=c, outline=(150,150,150))
        dr.text((x+32, yy+j*26+2), "%s %s" % (hexv, lab), fill=(20,20,20), font=small)
canvas.save(d+r"\rel-verify.png")
print(canvas.size)
