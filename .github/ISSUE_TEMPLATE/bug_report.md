---
name: Relato de Bug
about: Reporte um erro, crash, regressão ou comportamento incorreto no casSQL
title: "[Bug]: "
labels: ["bug"]
assignees: []
---

## Descrição do Problema
Descreva de forma clara e objetiva qual erro ocorreu.

## Passos para Reproduzir
1. Inicialize o servidor com: `cassql ...`
2. Conecte usando o cliente/driver: `...`
3. Execute o comando/script SQL:
```sql
-- Cole aqui o exemplo mínimo reproduzível (sem dados sensíveis)
```
4. Observe o erro retornado.

## Comportamento Esperado
O que deveria ter acontecido.

## Comportamento Obtido
Cole a mensagem de erro exata (incluindo número de erro SQL, código de saída ou trecho relevante de log sem credenciais).

```text
Cole aqui o erro ou log relevante
```

## Ambiente
- **Versão do casSQL:** (ex.: `0.1.1` ou saída de `cassql --version`)
- **Sistema Operacional e Arquitetura:** (ex.: Windows 11 x64, macOS ARM64, Ubuntu 24.04 x64, Docker)
- **Cliente / Driver utilizado:** (ex.: `cassql-cli`, `sqlcmd`/ODBC 17, SSMS 20, DBeaver `mssql-jdbc`, `Microsoft.Data.SqlClient`, FreeTDS)
- **TLS habilitado?** (Não / TDS 7.4 / TDS 8.0 Strict)

## Contexto Adicional
Adicione qualquer outra informação útil (configuração `ServerConfig` sem senhas, nível de isolamento, etc.).
