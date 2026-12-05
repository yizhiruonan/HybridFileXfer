
from PIL import Image
from collections import Counter
d = r"C:\Users\nil\Desktop\hfx-rc-run"
def top(f,box,n=3):
    im=Image.open(d+"\\"+f).convert("RGB"); p=im.load()
    c=Counter(p[x,y] for y in range(box[1],box[3]) for x in range(box[0],box[2]))
    return [("#%02X%02X%02X"%k,v) for k,v in c.most_common(n)]
for f in ("afe-pair-light-full.png","afe-pair-dark-full.png"):
    im=Image.open(d+"\\"+f).convert("RGB")
    print(f, im.size)
    print("  标题栏:", top(f,(120,4,300,26)))
    print("  主体  :", top(f,(60,60,380,100)))
    print("  按钮区:", top(f,(320,110,420,155),4))
