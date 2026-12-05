
import math
rows = [(9,38),(105,117),(113,119),(121,121),(130,123),(138,124),(146,125),(155,126),(163,126),
        (171,127),(180,127),(188,127),(196,128),(205,128),(213,128)]
# y = 3t^2-2t^3, t = p^(1/3), p = elapsed/200  (cubic-bezier(0,0,0,1))
def pred(elapsed):
    if elapsed <= 0: return 38.0
    if elapsed >= 200: return 128.0
    p = elapsed/200.0
    t = p ** (1.0/3.0)
    y = 3*t*t - 2*t*t*t
    return 38 + 90*y
best=None
for off in range(0, 80):
    errs=[abs(pred(t-off)-x) for t,x in rows if t-off>=0]
    m = sum(errs)/len(errs); mx=max(errs)
    if best is None or m<best[1]: best=(off,m,mx)
print("best start offset = click + %dms, mean|resid| = %.2fpx, max = %.2fpx" % best)
off=best[0]
print()
print("| t(ms) | 实测 x | 模型 x(bezier 200ms) | 差 |")
for t,x in rows:
     print("| %d | %d | %.1f | %+.1f |" % (t, x, pred(t-off), pred(t-off)-x))
