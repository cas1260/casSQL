// Roda todos os *.test.mjs desta pasta: node casStudio/ui/tests/run.mjs
// Cada arquivo exporta funções de teste (export function nome() { assert... }), síncronas ou async.
// Testes só importam módulos que não tocam o DOM ao carregar.
import { readdirSync } from 'node:fs';
import { dirname } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const dir = dirname(fileURLToPath(import.meta.url));
let passed = 0, failed = 0;
for (const f of readdirSync(dir).filter((n) => n.endsWith('.test.mjs')).sort()) {
  let mod;
  try {
    mod = await import(pathToFileURL(`${dir}/${f}`).href);
  } catch (e) {
    failed++;
    console.error(`FALHOU ${f} (não carregou)\n  ${e.stack || e}`);
    continue;
  }
  for (const [name, fn] of Object.entries(mod)) {
    if (typeof fn !== 'function') continue;
    try { await fn(); passed++; } catch (e) { failed++; console.error(`FALHOU ${f} > ${name}\n  ${e.stack || e}`); }
  }
}
console.log(`${passed} ok, ${failed} falha(s)`);
process.exit(failed ? 1 : 0);
