# Comunicado — casSQL 0.2.0

Três versões do mesmo anúncio, prontas para postar. Links:

- Downloads (público): https://github.com/cas1260/casSQL/releases/tag/v0.2.0
- Repositório público: https://github.com/cas1260/casSQL

---

## 1. LinkedIn

**casSQL 0.2.0 está disponível.**

O casSQL é um banco de dados relacional que escrevi em Rust e que fala o protocolo e a linguagem do Microsoft SQL Server. SSMS, DBeaver, `sqlcmd` e os drivers ODBC, JDBC e .NET conectam nele sem driver próprio.

A 0.1.1 se apresentava como SQL Server 2022. A 0.2.0 se apresenta como **SQL Server 2025** (versão 17.0.1000.7, nível de compatibilidade 170) e traz o que essa versão trouxe para o T-SQL:

🔹 Expressões regulares: `REGEXP_LIKE`, `REGEXP_REPLACE`, `REGEXP_SUBSTR` e outras quatro, com motor próprio e limites de memória e CPU
🔹 Comparação aproximada de texto: `EDIT_DISTANCE` e `JARO_WINKLER`
🔹 `BASE64_ENCODE`/`DECODE`, `UNISTR`, `CURRENT_DATE` e o operador `||`
🔹 Agregados `PRODUCT`, `JSON_OBJECTAGG` e `JSON_ARRAYAGG`
🔹 Funções de vetor: `VECTOR_NORM`, `VECTOR_NORMALIZE`, `VECTORPROPERTY`

Além da linguagem:

🔐 Autenticação do Windows (SSPI sobre TLS) e permissões conferidas em cursores, subconsultas, funções, DMVs e comandos administrativos
💾 Restauração de `.bak` do SQL Server com vários arquivos e filegroups, e restauração nativa que valida os dados antes de trocar
🧱 `COMMIT` durável, WAL mais robusto e `READ COMMITTED` sem leitura suja
🛠️ "Excluir banco" com "Fechar conexões existentes" do SSMS passou a funcionar
🌐 Cluster Raft, roteamento TDS e sharding, experimentais e opcionais

Na 0.1.1 eram 466 testes automatizados. Agora são 703 em Rust e 313 em JavaScript, todos passando, com Clippy sem erros em Windows, Linux e macOS. A biblioteca SMO do SSMS 21/22 passa 43 de 43 cenários.

Sigo transparente com o que falta: Microsoft Entra está experimental e não foi homologado num tenant real; a interface gráfica do SSMS 21/22 e o Kerberos em domínio não foram testados; os pacotes macOS não são assinados. Continua sendo Alpha/Beta: para desenvolvimento, homologação e cargas leves, com backup fora dele.

Instaladores para Windows, macOS e Linux:
👉 https://github.com/cas1260/casSQL/releases/tag/v0.2.0

#Rust #SQLServer #BancoDeDados #OpenSource #TSQL

---

## 2. Notas do release / blog

# casSQL 0.2.0: do SQL Server 2022 ao 2025

A `0.2.0` é a maior atualização do casSQL desde a primeira versão. Ela muda a identidade do servidor, acrescenta as funções do SQL Server 2025, reforça a integridade dos dados e a segurança e traz o primeiro modo de cluster. Este texto reúne tudo o que mudou em relação à `v0.1.1`.

**Downloads:** https://github.com/cas1260/casSQL/releases/tag/v0.2.0

## Em números

| | `v0.1.1` | `0.2.0` |
|---|---|---|
| Identidade anunciada | SQL Server 2022 (`16.0.1000.6`) | SQL Server 2025 RTM (`17.0.1000.7`) |
| Nível de compatibilidade padrão | 160 | 170 |
| Versão interna do banco | 957 | 998 |
| Testes automatizados | 466 | 703 Rust + 313 JavaScript |
| Biblioteca SMO do SSMS 21/22 | — | 43 de 43 cenários |
| Autenticação | SQL Server | SQL Server, Windows (SSPI) e Entra (experimental) |
| Modos de operação | standalone | standalone, cluster Raft e sharding (experimentais) |

## Compatibilidade com o SQL Server 2025

- **Identidade:** `@@VERSION`, `SERVERPROPERTY`, PreLogin e LOGINACK anunciam `17.0.1000.7`. O protocolo continua MS-TDS 7.4 e 8.0.
- **Nível 170** nos bancos novos. `ALTER DATABASE ... SET COMPATIBILITY_LEVEL` aceita de 100 a 170; valor inválido dá o erro 15048.
- **Migração do catálogo:** ao abrir dados da `v0.1.1`, só `tempdb`, `model` e `msdb` sobem para 170; `master` e os bancos de usuário mantêm o nível.
- **Catálogo:** `sys.columns` informa dimensão e tipo-base de `vector`, e `sys.databases` expõe `is_optimized_locking_on`. O SMO do SQL Server 2025 consulta essas colunas.

## T-SQL novo

- **Expressões regulares:** `REGEXP_LIKE`, `REGEXP_REPLACE`, `REGEXP_SUBSTR`, `REGEXP_INSTR`, `REGEXP_COUNT`, `REGEXP_MATCHES` e `REGEXP_SPLIT_TO_TABLE`. O motor foi escrito em Rust, com a sintaxe do RE2 e sem backtracking. Cada chamada tem teto de memória e de trabalho e pode ser cancelada pelo cliente.
- **Texto:** `EDIT_DISTANCE`, `EDIT_DISTANCE_SIMILARITY`, `JARO_WINKLER_DISTANCE`, `JARO_WINKLER_SIMILARITY`, `BASE64_ENCODE`, `BASE64_DECODE`, `UNISTR` e `SUBSTRING` com dois argumentos.
- **Sintaxe:** operador `||`, atribuição `||=` e `CURRENT_DATE`.
- **Agregados:** `PRODUCT`, `JSON_OBJECTAGG` e `JSON_ARRAYAGG` (com `NULL ON NULL`, `ABSENT ON NULL` e `ORDER BY`).
- **Vetores:** `VECTOR_NORM`, `VECTOR_NORMALIZE` e `VECTORPROPERTY`.
- **Datas:** `DATEADD` com `bigint`, e `DATEDIFF`/`DATEDIFF_BIG` que consideram o fuso horário.

## Resultados corretos onde antes havia valor cortado

Vários casos devolviam ou gravavam valores errados sem dar erro. Na `0.2.0`:

- Coluna `decimal` calculada (`SUM`, `AVG`, `PRODUCT`, multiplicação, `UNION`) chega inteira ao cliente.
- `ISNULL` converte o segundo argumento ao tipo do primeiro ou dá erro de estouro, sem cortar o valor.
- `UNION` com ramo vazio ou só com `NULL` mantém o tipo declarado.
- `CAST` e `CONVERT` sem tamanho usam 30, e não 1.
- `SELECT ... INTO ... UNION` cria a tabela; antes devolvia as linhas e não criava nada.
- `AVG` de `decimal` com muitas linhas e `float` gravado e relido voltaram a ser exatos.

## Backup, restauração e integridade

- **`.bak` e `FOR ATTACH` do SQL Server** com tabelas em vários `.ndf`, partições em filegroups diferentes, LOB em filegroup próprio, filegroup somente leitura, backup parcial e filegroup memory-optimized (as tabelas em disco são importadas).
- **Restauração nativa** valida os dados numa pasta temporária antes da troca e recupera a versão anterior se a troca for interrompida.
- **`COMMIT` durável:** os bloqueios só são liberados depois da gravação em disco.
- **WAL:** o registro `Relocate` permite refazer e desfazer linhas movidas; falha de checkpoint não descarta o log.
- **`MERGE`** com dados de recuperação e respeito às chaves estrangeiras; **`READ COMMITTED`** deixa de mostrar linhas de transações abertas.

## Segurança

- **Autenticação do Windows:** SSPI sobre TLS, logins `FROM WINDOWS` vinculados pelo SID e opção no casStudio.
- **Permissões conferidas também** em cursores, subconsultas, funções de usuário, `EXEC`, `OUTPUT`, `MERGE` e CTEs. `KILL`, `ALTER DATABASE`, `RECONFIGURE` e `DBCC` exigem a permissão certa. Catálogos e DMVs só mostram o que o login pode ver.
- **Logins:** `CREATE LOGIN` sem senha deixa de criar senha implícita; `DROP LOGIN` de login conectado dá 15434; `ALTER USER ... WITH LOGIN` exige `CONTROL`.
- **Regras iguais no standalone e no cluster:** `DENY` em `GRANT`, `ALTER ANY USER`, `ALTER ANY ROLE` e `ALTER ANY SERVER ROLE`, posse de papéis e auditoria obrigatória.
- **Microsoft Entra (FEDAUTH), experimental:** validação do token por um auxiliar .NET 10 e os seis métodos no casStudio, sem cair para a senha SQL.

## SSMS e ferramentas

- **"Excluir banco" com "Fechar conexões existentes"** funciona: `KILL` e `ALTER DATABASE ... WITH ROLLBACK IMMEDIATE` encerram as outras sessões, e `DROP DATABASE` espera o rollback delas.
- **Clientes testados contra o pacote Windows:** SqlClient 6.1.8, ODBC 17 e 18, JDBC 12.10, bibliotecas SMO dos SSMS 19, 20 e 21/22.
- **casStudio:** não repete lote de envio incerto, pede confirmação ao trocar de conexão com transação aberta, usa o banco padrão do login e cria logins Windows pela interface.
- **CLI:** `cassql-cli query` sai com código 1 em erro SQL.
- **SQL Agent:** passo que não abre o banco configurado falha, em vez de rodar em `master`.

## Cluster (experimental e opcional)

- **Raft:** gateway `rw` para o líder e `ro` para as réplicas, escrita confirmada por quórum, snapshots e recuperação após queda.
- **Routing TDS:** redirecionamento `ENVCHANGE` tipo 20 com destino TLS verificado.
- **Sharding:** grupos Raft separados, roteamento por chave `INT` e transações distribuídas de inserção.

O modo padrão continua standalone.

## Qualidade

- Rust fixado em 1.100.1; Clippy com `--all-targets` sem erros em Windows, Linux e macOS.
- 703 testes Rust e 313 JavaScript, 0 falhas.
- Seis pacotes gerados da mesma revisão e conferidos: versão, arquitetura e conteúdo. Nos pacotes Windows e Linux, também uma consulta real com o servidor e a CLI do próprio pacote.

## Limitações

- **Microsoft Entra:** testado só com emissor OIDC de teste; nenhum dos seis métodos foi homologado num tenant real. O auxiliar `cassql-entra` não vem nos pacotes.
- **Não testados:** interface gráfica do SSMS 21/22, login sem `sysadmin` em dados reais e Kerberos em domínio (só NTLM com conta local).
- **macOS:** pacotes sem assinatura nem notarização; na primeira abertura, use botão direito → Abrir.
- **Linux:** os binários exigem glibc 2.39 ou mais nova (Ubuntu 24.04 em diante). Não há `.rpm` nesta versão.
- **Problema conhecido:** queda do processo durante uma transação grande de `UPDATE` pode perder linhas já confirmadas. Mantenha transações de escrita pequenas e backup fora do casSQL.

## Atualizando da 0.1.1

Faça backup da pasta de dados antes. A `0.2.0` lê os dados da `0.1.1`. O caminho inverso não é garantido: a `0.1.1` não abre a pasta se houver registros `Relocate` no WAL, restauração pendente ou login Windows cadastrado.

---

## 3. WhatsApp / Telegram

🚀 *casSQL 0.2.0 saiu!*

Banco em Rust compatível com SQL Server, agora se apresentando como *SQL Server 2025*.

✅ `REGEXP_*`, `EDIT_DISTANCE`, `BASE64`, `||`, `PRODUCT`, `JSON_*AGG`
✅ Autenticação do Windows e permissões mais rígidas
✅ Restore de `.bak` com vários arquivos e filegroups
✅ `COMMIT` durável e WAL mais robusto
✅ SSMS: "Excluir banco" com conexões abertas funcionando
✅ Cluster Raft e sharding (experimentais)
✅ 703 testes Rust + 313 JS, 0 falhas

⚠️ Alpha/Beta. Entra experimental; macOS sem assinatura.

📦 Windows, macOS e Linux:
https://github.com/cas1260/casSQL/releases/tag/v0.2.0
