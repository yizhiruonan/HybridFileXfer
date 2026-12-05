
from PIL import Image, ImageDraw, ImageFont
d = r"C:\Users\nil\Desktop\hfx-rc-run"
f=ImageFont.truetype(r"C:\Windows\Fonts\msyh.ttc",15)
fs=ImageFont.truetype(r"C:\Windows\Fonts\msyh.ttc",12)

L=Image.open(d+"\\afe-light-main.png").convert("RGB")
Dk=Image.open(d+"\\afe-dark-main2.png").convert("RGB")
LD=Image.open(d+"\\afe-light-device2.png").convert("RGB")
DD=Image.open(d+"\\afe-dark-device.png").convert("RGB")
LP=Image.open(d+"\\afe-pair-light-full.png").convert("RGB")
DP=Image.open(d+"\\afe-pair-dark-full.png").convert("RGB")

colw=520; gap=24
W=colw*2+gap*3
row1=max(L.height,Dk.height); row2=max(LD.height,DD.height); row3=max(LP.height,DP.height)
H=30+row1+30+30+row2+30+30+row3+24+120
c=Image.new("RGB",(W,H),(252,252,252)); dr=ImageDraw.Draw(c)
y=8
dr.text((gap,y),"light  main (520x247)",fill=(0,0,0),font=f); dr.text((gap*2+colw,y),"dark  main (520x247)",fill=(0,0,0),font=f)
y+=22
c.paste(L,(gap,y)); c.paste(Dk,(gap*2+colw,y)); y+=row1+22
dr.text((gap,y),"light  device (520x527)",fill=(0,0,0),font=f); dr.text((gap*2+colw,y),"dark  device (520x527)",fill=(0,0,0),font=f)
y+=22
c.paste(LD,(gap,y)); c.paste(DD,(gap*2+colw,y)); y+=row2+22
dr.text((gap,y),"light  pair (436x175)  accent(client)=0",fill=(0,0,0),font=f); dr.text((gap*2+colw,y),"dark  pair (436x175)  accent=0",fill=(0,0,0),font=f)
y+=22
c.paste(LP,(gap,y)); c.paste(DP,(gap*2+colw,y)); y+=row3+18

items=[("#F3F3F3","#202020","窗口底 Base"),("#FBFBFB","#2B2B2B","卡片底 Card"),
       ("#ECECEC","#262626","描边 CardStroke"),("#005FB8","#4CC2FF","填充 AccentFill")]
x=gap
for l,dd,lab in items:
    for j,hx in enumerate((l,dd)):
        cc=tuple(int(hx[k:k+2],16) for k in (1,3,5))
        dr.rectangle((x,y+j*26,x+26,y+j*26+20),fill=cc,outline=(140,140,140))
        dr.text((x+32,y+j*26+3),hx,fill=(20,20,20),font=fs)
    dr.text((x,y+56),lab,fill=(90,90,90),font=fs)
    x+=250
c.save(d+"\\afe-verify-all.png")
print(c.size)
