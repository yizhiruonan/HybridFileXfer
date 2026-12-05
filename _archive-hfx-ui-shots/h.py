
from PIL import Image
import hashlib, glob
for f in ["70-light-main.png","71-light-devices.png"] + sorted(glob.glob(r"C:\Users\nil\Desktop\hfx-ui\shots\anim-tab\f*.png"))[:3]:
    p = f if f.startswith("C:") else r"C:\Users\nil\Desktop\hfx-ui\shots\\"+f
    print(p.split("\\")[-1], hashlib.sha256(open(p,"rb").read()).hexdigest()[:12])
