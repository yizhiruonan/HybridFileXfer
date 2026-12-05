
from PIL import Image
import glob, os, re
d = r"C:\Users\nil\Desktop\hfx-rc-run\fade2"
print("frame  卡片左边沿x  卡片右边沿x  下边框y  (横向位移检查)")
for f in sorted(glob.glob(d+r"\f*.png"))[3:14]:
    n=os.path.basename(f)[:-4]
    im=Image.open(f).convert("RGB"); p=im.load(); w,h=im.size
    if h<269: continue
    # 在 y=150 这行找卡片（亮度>245 的连续段）左右边界
    row=[x for x in range(0,w) if p[x,150][0]>=245]
    l,r=(min(row),max(row)) if row else (None,None)
    # 下边框：x=300 竖线找第一条从卡片白走向底的边界
    print("%-6s   %-6s      %-6s     %s" % (n,l,r,""))
