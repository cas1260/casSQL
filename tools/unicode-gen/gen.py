# Gera as tabelas Unicode 15.1 do motor de regex (bloco "Tabelas geradas do Unicode 15.1" em crates/cassql-funcs/src/regex.rs).
# Entradas (Unicode Character Database 15.1.0, na mesma pasta): DerivedGeneralCategory.txt, Scripts.txt, CaseFolding.txt.
# Uso: python tools/unicode-gen/gen.py  -> grava `tables.rs` ao lado; cole o conteúdo no lugar do bloco antigo do regex.rs.
import os
D = os.path.dirname(os.path.abspath(__file__))

def parse(fn):
    out = []
    for line in open(os.path.join(D, fn), encoding='utf-8'):
        line = line.split('#')[0].strip()
        if not line:
            continue
        a, b = [x.strip() for x in line.split(';')[:2]]
        lo, hi = (a.split('..') + [a])[:2] if '..' in a else (a, a)
        out.append((int(lo, 16), int(hi, 16), b))
    return out

def boundaries(entries, names, default):
    val = [default] * 0x110000
    for lo, hi, v in entries:
        for c in range(lo, hi + 1):
            val[c] = names.index(v)
    b, prev = [], None
    for c in range(0x110000):
        if val[c] != prev:
            b.append((c, val[c]))
            prev = val[c]
    return b

CATS = ['Cn','Cc','Cf','Co','Cs','Ll','Lm','Lo','Lt','Lu','Mc','Me','Mn','Nd','Nl','No',
        'Pc','Pd','Pe','Pf','Pi','Po','Ps','Sc','Sk','Sm','So','Zl','Zp','Zs']
gc = boundaries(parse('DerivedGeneralCategory.txt'), CATS, 0)
sc_entries = parse('Scripts.txt')
SCRIPTS = ['Unknown'] + sorted(set(v for _, _, v in sc_entries))
sc = boundaries(sc_entries, SCRIPTS, 0)
fold = []
for line in open(os.path.join(D, 'CaseFolding.txt'), encoding='utf-8'):
    line = line.split('#')[0].strip()
    if not line:
        continue
    p = [x.strip() for x in line.split(';')]
    if p[1] in ('C', 'S'):
        fold.append((int(p[0], 16), int(p[2], 16)))
fold.sort()

def emit_u32(name, vals, per=12):
    s = f'const {name}: &[u32] = &[\n'
    for i in range(0, len(vals), per):
        s += '    ' + ' '.join(f'0x{v:X},' for v in vals[i:i+per]) + '\n'
    return s + '];\n'

out = '// --- Tabelas geradas do Unicode 15.1 (UCD: DerivedGeneralCategory.txt, Scripts.txt, CaseFolding.txt C+S). ---\n'
out += 'const GC_NAMES: &[&str] = &[' + ', '.join(f'"{n}"' for n in CATS) + '];\n'
out += '/// `início << 5 | índice em GC_NAMES`; vale até a próxima entrada.\n'
out += emit_u32('GC_BOUNDS', [(c << 5) | v for c, v in gc])
out += 'const SCRIPT_NAMES: &[&str] = &[\n'
for i in range(0, len(SCRIPTS), 8):
    out += '    ' + ' '.join(f'"{n}",' for n in SCRIPTS[i:i+8]) + '\n'
out += '];\n'
out += '/// `início << 8 | índice em SCRIPT_NAMES` (0 = Unknown); vale até a próxima entrada.\n'
out += emit_u32('SCRIPT_BOUNDS', [(c << 8) | v for c, v in sc])
out += '/// Dobra simples de caixa (origem, alvo), ordenada pela origem.\n'
out += 'const FOLD: &[(u32, u32)] = &[\n'
for i in range(0, len(fold), 8):
    out += '    ' + ' '.join(f'(0x{a:X}, 0x{b:X}),' for a, b in fold[i:i+8]) + '\n'
out += '];\n'
open(os.path.join(D, 'tables.rs'), 'w', encoding='utf-8', newline='\n').write(out)
print(len(gc), len(SCRIPTS), len(sc), len(fold), len(out))
assert len(SCRIPTS) < 256
