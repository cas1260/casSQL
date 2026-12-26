# Grava no CSP do _headers o sha256 de cada <script> embutido de index.html e en/index.html
# e confere se as duas páginas têm os mesmos ids, na mesma ordem, e o mesmo <style>.
# Rode depois de editar as páginas: python langpage/csp-hash.py
# Só conferir, sem gravar: python langpage/csp-hash.py --conferir
import base64, hashlib, pathlib, re, sys

d = pathlib.Path(__file__).parent
h = d / "_headers"
nomes = ("index.html", "en/index.html")
pags = [(d / n).read_bytes().replace(b"\r\n", b"\n") for n in nomes]
erros, hashes = [], []
for nome, pag in zip(nomes, pags):
    scripts = [s for attrs, s in re.findall(rb"<script\b([^>]*)>(.*?)</script>", pag, re.S) if b"src=" not in attrs and b"ld+json" not in attrs]
    if not scripts:
        erros.append(f"{nome}: nenhum <script> embutido")
    for s in scripts:
        x = f"'sha256-{base64.b64encode(hashlib.sha256(s).digest()).decode()}'"
        if x not in hashes:
            hashes.append(x)

if "--conferir" not in sys.argv:
    txt = re.sub(r"script-src 'self'[^;]*;", f"script-src 'self' {' '.join(hashes)};", h.read_text(encoding="utf-8"))
    h.write_text(txt, encoding="utf-8", newline="\n")

csp = re.search(r"script-src [^;]*;", h.read_text(encoding="utf-8"))
erros += [f"_headers: falta o hash {x}" for x in hashes if not csp or x not in csp.group(0)]

ids = [re.findall(rb'\sid="([^"]+)"', p) for p in pags]
if ids[0] != ids[1]:
    dif = sorted(x.decode() for x in set(ids[0]) ^ set(ids[1]))
    erros.append(f"ids diferentes entre as páginas: {', '.join(dif) or 'ordem ou repetição'}")
if len({re.search(rb"<style>.*?</style>", p, re.S).group(0) for p in pags}) != 1:
    erros.append("<style> diferente entre as páginas")
if erros:
    sys.exit("\n".join(erros))
print("ok:", " ".join(hashes))
