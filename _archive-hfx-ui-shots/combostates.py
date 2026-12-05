
# 生成最终可视化：标签页动效拼图已存在；再拼一张 下拉框 4 态对比图
from PIL import Image, ImageDraw
d = r"C:\Users\nil\Desktop\hfx-rc-run"
items = [("comboA-idle.png","浅色 · 未点过（idle）"),
         ("comboC-light.png","浅色 · 选完「浅色」"),
         ("comboD-dark-idle.png","深色 · 未点过（idle）"),
         ("sw-dark.png","深色 · 选完「深色」")]
crops=[]
for f,lab in items:
    im = Image.open(d+"\\"+f).convert("RGB")
    c = im.crop((55,40,245,95))
    crops.append((lab, c.resize((c.width*3, c.height*3), Image.NEAREST)))
W = max(c.width for _,c in crops) + 320
H = sum(c.height+10 for _,c in crops)+10
canvas = Image.new("RGB",(W,H),(255,255,255))
dr = ImageDraw.Draw(canvas)
y=6
for lab,c in crops:
    dr.text((6,y+c.height//2-6), lab, fill=(20,20,20))
    canvas.paste(c,(250,y))
    dr.rectangle((249,y-1,250+c.width,y-1+c.height), outline=(200,200,200))
    y+=c.height+10
canvas.save(d+r"\combo-states.png")
print(canvas.size)
