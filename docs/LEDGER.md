# Ledger (Livro-Razão) no casSQL

## O que é

Cada linha gravada numa tabela ledger entra numa cadeia de resumos SHA-256 (o "blockchain" do banco). A verificação recalcula a cadeia e a compara com os digests que você guardou.

**Atenção: o Ledger MOSTRA que os dados foram adulterados. Ele NÃO impede a adulteração.**

**Sem um digest guardado FORA do servidor, quem controla os arquivos inteiros pode refazer a cadeia toda, e nada acusa.**

Ele também não substitui permissões nem backup, e não desfaz a alteração: a correção vem de um backup.

## Exemplo completo

A tabela só de inclusão recusa `UPDATE`, `DELETE` e `MERGE` que altere (erro 37359). A atualizável aceita, e a versão anterior de cada linha vai para a tabela de histórico, na mesma transação.

```sql
CREATE DATABASE CofreDemo;
GO
USE CofreDemo;
GO
-- Só de inclusão
CREATE TABLE dbo.eventos (
    id int NOT NULL PRIMARY KEY,
    descricao nvarchar(200) NOT NULL
) WITH (LEDGER = ON (APPEND_ONLY = ON));

-- Atualizável, com nomes próprios para o histórico e a visão
CREATE TABLE dbo.contas (
    id int NOT NULL PRIMARY KEY,
    saldo decimal(12,2) NOT NULL
) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.contas_hist),
        LEDGER = ON (LEDGER_VIEW = dbo.contas_livro));
GO
INSERT INTO dbo.eventos (id, descricao) VALUES (1, N'abertura');
INSERT INTO dbo.contas (id, saldo) VALUES (1, 100.00);
UPDATE dbo.contas SET saldo = 80.00 WHERE id = 1;
GO
-- O UPDATE aparece como DELETE e INSERT
SELECT id, saldo, ledger_transaction_id, ledger_sequence_number,
       ledger_operation_type, ledger_operation_type_desc
FROM dbo.contas_livro
ORDER BY ledger_transaction_id, ledger_sequence_number;
GO
```

`ledger_operation_type` vale 1 para `INSERT` e 2 para `DELETE`.

- Forma curta da atualizável: `WITH (LEDGER = ON)`. O histórico se chama `MSSQL_TemporalHistoryFor<object_id>` e a visão, `<tabela>_Ledger`.
- Ninguém grava direto no histórico nem na visão.
- Colunas geradas, ocultas no `SELECT *`: `ledger_start_transaction_id`, `ledger_start_sequence_number`, `ledger_end_transaction_id` e `ledger_end_sequence_number`. A tabela só de inclusão tem apenas as duas primeiras.

Para que todo o banco seja ledger:

```sql
CREATE DATABASE Cofre WITH LEDGER = ON;
```

Toda tabela nova desse banco é ledger, e `LEDGER = OFF` é recusado. A opção não muda depois. Uma tabela comum não vira ledger, nem o contrário.

## Rotina recomendada

### 1. Gerar o digest

```sql
EXEC sys.sp_generate_database_ledger_digest;
```

Execute fora de transação. O comando fecha o bloco aberto e devolve um JSON com `database_name`, `block_id`, `hash`, `last_transaction_commit_time` e `digest_time`.

O que foi gravado depois do último digest **ainda não tem prova externa**. Escolha o intervalo de geração com isso em mente.

### 2. Guardar fora

Guarde cada JSON fora do servidor, num lugar em que o administrador do banco **não possa alterar** nem apagar. Não guarde apenas o mais recente. O armazenamento externo automático não existe (erro 40517).

### 3. Verificar periodicamente

```sql
DECLARE @d nvarchar(max) = N'<JSON guardado>';
EXEC sys.sp_verify_database_ledger @d;
```

- `@d` aceita um digest ou uma lista JSON de digests. Use a cópia guardada fora.
- Para uma tabela só: `EXEC sys.sp_verify_database_ledger @d, @table_name = N'dbo.contas';`
- Sucesso devolve `last_verified_block_id`. Qualquer divergência é erro.
- A verificação copia os arquivos do banco para uma pasta temporária dentro da pasta de dados: deixe livre o tamanho de `casdata.db`.
- O catálogo fica preso durante a cópia.
- Com gravação pendente em tabela ledger, é recusada (erro 1222): tente de novo depois do `COMMIT`.
- `sp_verify_database_ledger_from_digest_storage` não é suportada (40517).

## Se a verificação acusar

Antes, leia o erro: falta de espaço ou gravação pendente (1222) não indicam adulteração. Se houver divergência:

1. Pare de gravar no banco.
2. Preserve a pasta de dados como está (faça uma cópia) e os digests.
3. Restaure um backup com outro nome, verifique-o com os mesmos digests e compare os dados. Um backup antigo pode não alcançar os digests mais novos: use os digests anteriores a ele.
4. Registre quem tinha acesso ao servidor e aos arquivos.

## Permissões e acompanhamento

| Permissão no banco | Libera |
| --- | --- |
| `ENABLE LEDGER` | criar tabela ledger |
| `ALTER LEDGER` | alterar, renomear e remover |
| `VIEW LEDGER CONTENT` | views e verificação |
| `GENERATE LEDGER DIGEST` | gerar digest |

Histórico ou visão em outro schema exige também `ALTER` nesse schema (erro 2760).

Em SQL: `sys.database_ledger_transactions`, `sys.database_ledger_blocks`, `sys.ledger_table_history`, `sys.ledger_column_history` e, em `sys.tables`, `ledger_type_desc` e `is_dropped_ledger_table`.

No casStudio: pasta "Tabelas de Livro-Razão" e menu "Livro-Razão" do banco.

## O que muda no dia a dia

- `DROP TABLE` **não apaga os dados**: renomeia tabela, histórico e visão (`MSSQL_DroppedLedgerTable_...`).
- Remover coluna também só renomeia.
- Coluna nova precisa aceitar `NULL`.
- Como nada é descartado, conte com o crescimento do banco e evite gravar dado que precise ser apagado depois.

## Backup e restauração

- Depois de `BACKUP`, `RESTORE` (com o mesmo nome ou outro) ou renomear o banco, a cadeia continua válida.
- Digest gerado com o nome antigo ainda é aceito.
- Pasta de dados com ledger não abre em versão anterior à 0.2.4. Para voltar, use um backup feito antes.

## Limites

- `TRUNCATE`, `SWITCH` e alterações de coluna que mudam o tipo base continuam recusados, como no [SQL Server][limites-ms]. O erro 37391 indica alteração que reescreveria dados imutáveis ([mensagens do SQL Server][erros-ms]).
- `ALTER TABLE` pode adicionar e remover `DEFAULT`, `CHECK` e `FOREIGN KEY` na tabela principal. `CHECK`/`NOCHECK CONSTRAINT` segue a validação do [SQL Server][alter-table-ms]. Restrições e gatilhos não são instalados no histórico; chaves estrangeiras não podem referenciá-lo. Para chaves estrangeiras em Ledger só de inclusão, apenas `NO ACTION` é permitido ([37375–37377][erros-ms]).
- Tabela atualizável não aceita gatilho ([37381][erros-ms]). Na [tabela só de inclusão][inclusao-ms], `ALTER TABLE ... ENABLE/DISABLE TRIGGER` alterna gatilhos existentes conforme a [sintaxe do SQL Server][alter-table-ms]. Restrições e estado de gatilho não geram eventos em [`sys.ledger_table_history`][tabela-ms] nem [`sys.ledger_column_history`][coluna-ms].
- [`ALTER SCHEMA ... TRANSFER`][schema-ms] na tabela Ledger ativa mantém a identidade e registra `RENAME` com o novo schema ([histórico de tabelas][tabela-ms]). A visão e o histórico permanecem nos próprios schemas; a definição da visão acompanha a tabela. As permissões explícitas da tabela transferida são removidas. Transferir diretamente a visão ou o histórico permanece bloqueado: comportamento específico não confirmado na documentação. Objetos Ledger removidos não podem mudar de schema ([37430][erros-ms]).
- `xml`, `sql_variant`, `filestream`, `vector` e tipos criados pelo usuário permanecem recusados ([limites][limites-ms]); a referência de erros também lista a recusa do `json` nativo ([37379][erros-ms]).
- Coluna calculada é aceita, `PERSISTED` ou não: o histórico a guarda como coluna comum, do tipo deduzido da expressão, com o valor da versão antiga. Expressão sem tipo conhecido, `sql_variant`, `xml` ou `rowversion` dá 37379; não determinística dá 4936, inclusive função do usuário sem `SCHEMABINDING` ou com corpo não determinístico, função CLR e conversão entre texto e data sem estilo determinístico; função que lê tabela dá 4934, e `ALTER`/`DROP FUNCTION` de função usada dá 3729. `CHECKSUM(*)` dá 1789 em qualquer tabela. Diferença: texto calculado sai como `(max)`, não no tamanho exato do SQL Server.
- `ALTER TABLE` pode adicionar `PRIMARY KEY` ou `UNIQUE` à tabela principal e remover `PRIMARY KEY` ou `UNIQUE` dos dois tipos de Ledger. A adição valida as linhas existentes mesmo com `WITH NOCHECK`, conforme o [ALTER TABLE][restricao-ms]. O [Q&A da Microsoft][chaves-qa-ms] confirma a remoção de restrições em Ledger só de inclusão, incluindo `PRIMARY KEY`.
- O histórico não aceita adição de `PRIMARY KEY`, `UNIQUE` ou `CHECK` ([37375][erros-ms]) nem de coluna (13550), nem criação de índice `UNIQUE` ([37380][erros-ms]). `TRUNCATE TABLE` nele dá 13545. A chave referenciada por uma FK deve permanecer enquanto a dependência existir. Índices comuns da tabela principal continuam disponíveis. O histórico aceita índice comum e recusa o único. Na tabela removida e no histórico dela, os comandos de índice são aceitos (`UNIQUE` só na tabela); `ALTER TABLE` na tabela removida dá 37427 e `TRUNCATE TABLE`, 13545.

[restricao-ms]: https://learn.microsoft.com/en-us/sql/t-sql/statements/alter-table-table-constraint-transact-sql?view=sql-server-ver17
[chaves-qa-ms]: https://learn.microsoft.com/en-us/answers/questions/6078113/append-only-ledger-tables-are-foreign-key-unique-a
- Não vale para tabela temporária nem banco de sistema.
- Raft 0.2.4, sem sharding: criação em banco de usuário, `INSERT`, `UPDATE`, `DELETE`, `DROP TABLE`, transações e geração de digest são ordenados pelo líder. A verificação com digest informado roda no nó consultado. Use `USE` para selecionar o banco. Veja [formato e atualização do cluster](CLUSTER_RECURSOS_024.md).
- No Raft, a lista de comandos é restrita: alterações de esquema do Ledger, `SELECT INTO`, subconsultas de escrita e armazenamento externo de digest ficam fora do subconjunto.
- Desde a 0.2.7, com o T-SQL ampliado ativo, a gravação em tabela Ledger aceita `SELECT`, junção, `MERGE` e procedures. Alteração de esquema, `SELECT INTO` e armazenamento externo de digest continuam fora.
- Cadeia criada no SQL Server da Microsoft não é importada, e o digest do casSQL não é igual ao dele.

[limites-ms]: https://learn.microsoft.com/en-us/sql/relational-databases/security/ledger/ledger-limits?view=sql-server-ver17
[erros-ms]: https://learn.microsoft.com/en-us/sql/relational-databases/errors-events/database-engine-events-and-errors-31000-to-41399?view=sql-server-ver17
[create-table-ms]: https://learn.microsoft.com/en-us/sql/t-sql/statements/create-table-transact-sql?view=sql-server-ver17
[alter-table-ms]: https://learn.microsoft.com/en-us/sql/t-sql/statements/alter-table-transact-sql?view=sql-server-ver17
[schema-ms]: https://learn.microsoft.com/en-us/sql/t-sql/statements/alter-schema-transact-sql?view=sql-server-ver17
[atualizavel-ms]: https://learn.microsoft.com/en-us/sql/relational-databases/security/ledger/ledger-updatable-ledger-tables?view=sql-server-ver17
[inclusao-ms]: https://learn.microsoft.com/en-us/sql/relational-databases/security/ledger/ledger-append-only-ledger-tables?view=sql-server-ver17
[tabela-ms]: https://learn.microsoft.com/en-us/sql/relational-databases/system-catalog-views/sys-ledger-table-history-transact-sql?view=sql-server-ver17
[coluna-ms]: https://learn.microsoft.com/en-us/sql/relational-databases/system-catalog-views/sys-ledger-column-history-transact-sql?view=sql-server-ver17
