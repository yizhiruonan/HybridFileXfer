
from PIL import Image
im = Image.open(r"C:\Users\nil\Desktop\hfx-rc-run\combo-open.png").convert("RGB")
# 应用窗口在屏幕 (208,208) 起，客户区原点 (216,239)。裁一块包含下拉框区域
crop = im.crop((200, 220, 760, 560))
crop.save(r"C:\Users\nil\Desktop\hfx-rc-run\combo-open-crop.png")
print("crop saved", crop.size)
