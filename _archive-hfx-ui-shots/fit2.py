
rows = [(6,38),(19,73),(27,80),(36,87),(44,93),(54,99),(65,104),(73,109),(82,111),
        (89,113),(101,116),(117,119),(139,123),(159,125),(180,127),(222,128)]
def pred(el):
    if el<=0: return 38.0
    if el>=200: return 128.0
    p=el/200.0; t=p**(1/3); return 38+90*(3*t*t-2*t*t*t)
best=None
for off in range(-40, 40):
    errs=[abs(pred(t-off)-x) for t,x in rows]
    m=sum(errs)/len(errs)
    if best is None or m<best[1]: best=(off,m,max(errs))
print("start offset=click%+dms  mean resid=%.2fpx max=%.2fpx" % best)
off=best[0]
print()
print("| t(ms) | 实测 x | 模型 x | 差 |")
for t,x in rows:
    print("| %d | %d | %.1f | %+.1f |" % (t,x,pred(t-off),pred(t-off)-x))
