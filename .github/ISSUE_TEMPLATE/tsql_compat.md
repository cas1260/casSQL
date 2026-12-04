---
name: Lacuna de Compatibilidade T-SQL / Driver
about: Reporte um comando T-SQL, função, view de sistema ou comportamento de driver que diverge do Microsoft SQL Server
title: "[Compatibilidade T-SQL]: "
labels: ["compatibility", "tsql"]
assignees: []
---

## Recurso / Comando Afetado
Informe o comando T-SQL, função nativa, view `sys.*` / `INFORMATION_SCHEMA.*`, procedure `sp_*`, tipo de dado ou protocolo MS-TDS envolvido.

## Script SQL Mínimo Reproduzível
```sql
-- Cole aqui um script SQL autocontido que reproduz a divergência
```

## Comportamento no Microsoft SQL Server (Referência)
Informe a versão/nível de compatibilidade do SQL Server usado como referência (ex.: SQL Server 2022 / compat `160`) e o resultado esperado (colunas, tipos, linhas ou número de erro SQL).

## Comportamento Atual no casSQL
Informe o resultado ou número de erro obtido no casSQL.

```text
Cole aqui a saída obtida no casSQL
```

## Driver / Ferramenta Cliente
- **Driver / Ferramenta:** (ex.: SSMS 19/20, DBeaver `mssql-jdbc`, `sqlcmd`/ODBC 17/18, `Microsoft.Data.SqlClient`, EF Core, Dapper, `cassql-cli`)
- **Versão do casSQL:** (ex.: `0.1.1`)
- **Sistema Operacional:** (ex.: Windows x64, macOS ARM64, Linux x64)

## Impacto
- [ ] Impede conexão ou descoberta de metadados no driver/ferramenta
- [ ] Quebra consultas ou migrações existentes
- [ ] Funcionalidade desejada / melhoria de compatibilidade
