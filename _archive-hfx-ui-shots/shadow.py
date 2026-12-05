
from PIL import Image
d = r"C:\Users\nil\Desktop\hfx-rc-run"
im=Image.open(d+"\\afe-pair-light-full.png").convert("RGB"); p=im.load(); w,h=im.size
print("image", w, h)
print("右侧 x=424..435 竖条采样（y=45..70）:")
for y in range(45,71,3):
    print(" y=%3d " % y + " ".join("#%02X%02X%02X"%p[x,y] for x in range(424,436)))
print()
print("同一 x 范围、y=100..120（无内容区）作对照:")
for y in range(100,121,5):
    print(" y=%3d " % y + " ".join("#%02X%02X%02X"%p[x,y] for x in range(424,436)))
