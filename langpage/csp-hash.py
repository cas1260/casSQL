# Recalcula o sha256 do <script> inline de index.html e grava no CSP do _headers.
# Rode depois de editar o script: python langpage/csp-hash.py
import base64, hashlib, pathlib, re

d = pathlib.Path(__file__).parent
scripts = re.findall(rb"(?m)^<script>(.*?)</script>", (d / "index.html").read_bytes(), re.S)
assert scripts, "nenhum <script> inline no início de linha em index.html"
hashes = " ".join(f"'sha256-{base64.b64encode(hashlib.sha256(s).digest()).decode()}'" for s in scripts)
h = d / "_headers"
txt = re.sub(r"script-src 'self'[^;]*;", f"script-src 'self' {hashes};", h.read_text(encoding="utf-8"))
h.write_text(txt, encoding="utf-8", newline="\n")
print(hashes)
