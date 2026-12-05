
import sys
from PIL import Image
for p in sys.argv[1:]:
    im = Image.open(p).convert("RGB")
    px = im.load()
    print(p.split("\\")[-1], "btn(450,218)=", px[450,218], "tabline(63,29)=", px[63,29], "tabtext sample(52,16)=", px[52,16])
