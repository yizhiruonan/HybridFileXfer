
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
def describe(f, label):
    im = Image.open(d+"\\"+f).convert("RGB"); p=im.load(); w,h=im.size
    # 下拉框在客户区 y 50..82，取 y=66 这一行，找左边框（从 x=55 向右第一个非卡片底）与右边框
    card = p[300, 66] if 300<w else p[w-5,66]
    xs=[x for x in range(40, 240) if p[x,66]!=card]
    l,r = min(xs), max(xs)
    print("%-10s (%s) card=%s box x=%d..%d  左内两列=%s,%s  右内两列=%s,%s" % (
        f, label, card, l, r, p[l+1,66], p[l+2,66], p[r-2,66], p[r-1,66]))
describe("comboA-idle.png","浅色 idle（未点过）")
describe("comboB-dark.png","深色 刚选完")
describe("comboC-light.png","浅色 刚选完")
print()
# 再看上下边框：取 x=130 竖线
for f,label in [("comboA-idle.png","idle"),("comboB-dark.png","dark after"),("comboC-light.png","light after")]:
    im = Image.open(d+"\\"+f).convert("RGB"); p=im.load()
    ys=[y for y in range(30,110) if p[130,y]!=p[400,66]]
    print("%-10s 竖线 y=%d..%d 上下内两行=%s,%s / %s,%s" % (f, min(ys),max(ys), p[130,min(ys)+1],p[130,min(ys)+2],p[130,max(ys)-2],p[130,max(ys)-1]))
