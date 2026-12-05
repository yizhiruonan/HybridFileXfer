
import io, re
p = r"C:\Users\nil\Desktop\hfx-theme2\HybridFileXfer-Receiver\ui\app.slint"
src = open(p, encoding="utf-8").read().split("\n")
start = None
for i, l in enumerate(src):
    if l.startswith("                                fold-body := VerticalLayout {"):
        start = i; break
if start is None:
    print("NOT FOUND"); raise SystemExit
end = None
for j in range(start+1, len(src)):
    if "// = fold（高度动画" in src[j]:
        end = j  # 这行是 fold 的收尾花括号
        break
print("start", start+1, "fold-close", end+1)
# start..end-1 是 fold-body 的全部内容（含它的收尾 } 在 end-1）
n = 0
for i in range(start, end):
    if src[i].strip():
        src[i] = "    " + src[i]
        n += 1
open(p, "w", encoding="utf-8", newline="\n").write("\n".join(src))
print("reindented", n, "lines")
