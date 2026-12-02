## Resumo da Alteração
Descreva objetivamente o problema resolvido ou a funcionalidade implementada.

## Motivação e Contexto
- Issue relacionada: `#...` (se aplicável)
- Camadas/crates afetados: (ex.: `cassql-sql-parser`, `cassql-exec`, `cassql-tds`, `tools/cassql-cli`)

## Tipo de Alteração
- [ ] Correção de bug (`fix`)
- [ ] Compatibilidade T-SQL / MS-TDS (`compat`)
- [ ] Segurança / Hardening (`security`)
- [ ] Nova funcionalidade (`feat`)
- [ ] Documentação (`docs`)
- [ ] Refatoração / Testes / CI (`chore` / `test`)

## Checklist de Validação Obrigatória
- [ ] Mantive o diff mínimo e alinhado aos padrões do workspace.
- [ ] **Não** adicionei novas dependências externas fora das 21 crates autorizadas em `Cargo.toml` (ou abri discussão prévia justificando a necessidade).
- [ ] Adicionei ou atualizei testes unitários/de integração cobrindo a mudança (com dados reais, sem mocks artificiais).
- [ ] `RUSTFLAGS="-D warnings" cargo test --workspace --locked` passou com 0 falhas e 0 warnings.
- [ ] `cargo clippy --workspace --locked -- -D warnings` passou com 0 warnings.
- [ ] Atualizei a documentação relevante (`README.md`, `CHANGELOG.md`, `docs/*.md`) quando aplicável.
- [ ] Confirmei que nenhum arquivo de runtime, segredo, certificado ou `.bak` pessoal foi incluído no PR.

## Evidência dos Testes Executados
```text
Cole aqui o resumo dos comandos de teste executados localmente
```
