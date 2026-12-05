
from PIL import Image
a = Image.open("C:\\Users\\nil\\Desktop\\hfx-ui\\shots\\45-stopped.png").convert("RGB")
b = Image.open("C:\\Users\\nil\\Desktop\\hfx-ui\\shots\\46-path-end.png").convert("RGB")
# 路径输入框区域 y=165..205 x=20..380：比较两张图的差异
box = (20,160,380,210)
ca = a.crop(box); cb = b.crop(box)
diff = sum(1 for p,q in zip(ca.getdata(), cb.getdata()) if p != q)
print("路径框区域差异像素:", diff)
ca.save("C:\\Users\\nil\\Desktop\\hfx-ui\\shots\\crop-path-before.png")
cb.save("C:\\Users\\nil\\Desktop\\hfx-ui\\shots\\crop-path-after.png")
