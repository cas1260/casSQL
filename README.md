# casSQL

[![Release](https://img.shields.io/github/v/release/cas1260/casSQL?label=release)](https://github.com/cas1260/casSQL/releases/latest)
[![CI](https://github.com/cas1260/casSQL/actions/workflows/ci.yml/badge.svg)](https://github.com/cas1260/casSQL/actions/workflows/ci.yml)
[![Licença](https://img.shields.io/github/license/cas1260/casSQL)](LICENSE)

**Português** | [English](README.en.md)

**Banco de dados relacional escrito em Rust que fala o protocolo e a linguagem do Microsoft SQL Server.** SSMS, DBeaver, `sqlcmd` e os drivers ODBC, JDBC e .NET conectam nele sem driver próprio: o casSQL implementa o **MS-TDS 7.4 / 8.0**, o **T-SQL**, armazenamento próprio com **WAL** e **MVCC**, backup em **`.bak`**, **RBAC** e **SQL Agent**. Acompanha o **cas Management Studio** (`casstudio`), ferramenta gráfica no estilo do SSMS, e instaladores para Windows, macOS e Linux.

> **Alpha / Beta.** Serve hoje para desenvolvimento, homologação, automação e cargas leves. **Não use como único lugar de dados que você não pode perder:** a recuperação foi testada com quedas do processo, mas não com corte físico de energia, e ainda há limites conhecidos. Leia as [Limitações conhecidas](#limitações-conhecidas) antes de decidir.

---

## Sumário

- [Situação atual](#situação-atual)
- [O que mudou na 0.2.8](#o-que-mudou-na-028)
- [O que mudou da 0.2.6 para a 0.2.7](#o-que-mudou-da-026-para-a-027)
- [O que mudou da 0.2.5 para a 0.2.6](#o-que-mudou-da-025-para-a-026)
- [O que mudou da 0.2.4 para a 0.2.5](#o-que-mudou-da-024-para-a-025)
- [O que mudou da 0.2.3 para a 0.2.4](#o-que-mudou-da-023-para-a-024)
- [O que mudou da 0.2.2 para a 0.2.3](#o-que-mudou-da-022-para-a-023)
- [O que mudou da 0.2.1 para a 0.2.2](#o-que-mudou-da-021-para-a-022)
- [O que mudou da 0.2.0 para a 0.2.1](#o-que-mudou-da-020-para-a-021)
- [O que mudou da 0.1.1 para a 0.2.0](#o-que-mudou-da-011-para-a-020)
- [Correções da auditoria](#correções-da-auditoria)
- [Início rápido](#início-rápido)
- [O que vem no projeto](#o-que-vem-no-projeto)
- [Downloads](#downloads)
- [Instalação](#instalação-1)
  - [Docker](#docker)
- [Como usar](#como-usar)
- [Trazer um banco do SQL Server](#trazer-um-banco-do-sql-server)
- [Principais recursos](#principais-recursos)
- [Compatibilidade verificada](#compatibilidade-verificada)
- [Notas de segurança](#notas-de-segurança)
- [Limitações conhecidas](#limitações-conhecidas)
- [Compilar a partir do código-fonte](#compilar-a-partir-do-código-fonte)
- [Estrutura do repositório](#estrutura-do-repositório)
- [Como contribuir](#como-contribuir)
- [Publicar uma nova versão](#publicar-uma-nova-versão)
- [Documentação](#documentação)
- [Licença](#licença)

---

## Situação atual

| | |
| :--- | :--- |
| **Versão** | [`v0.2.8`](https://github.com/cas1260/casSQL/releases/tag/v0.2.8), de 2027-01-01, para Windows, Linux e macOS. Anterior: [`v0.2.7`](https://github.com/cas1260/casSQL/releases/tag/v0.2.7). |
| **Novo na `0.2.8`** | `RESTORE` de backup do SQL Server 2016, 2019, 2022 e 2025 com compressão, com o banco em uso, em vários arquivos e diferencial, com chaves, índices e módulos. Criação e alteração de tabelas pelo SSMS 19.2 e 20.2. Veja o [resumo](#o-que-mudou-na-028) e o [CHANGELOG](CHANGELOG.md#028---2027-01-01). |
| **Testes da `0.2.8`** | Resultados por sistema nas [notas da versão](https://github.com/cas1260/casSQL/releases/tag/v0.2.8). `RESTORE` de backups do SQL Server 2016, 2019, 2022 e 2025: 368 backups feitos com o banco em uso, iguais à origem; 275 casos de recusa, todos certos; 163 quedas do processo durante o comando, sem banco incompleto. Comparação de estrutura e valores com a origem: 48 casos, inclusive um banco de 545 MB nas quatro versões, sem diferença que o comando não avise. Interface do SSMS 19.2 e 20.2: criação e alteração de tabelas. |
| **Não testado na `0.2.8`** | Interface gráfica do SSMS 21 e 22, corte físico de energia, FILESTREAM, cluster em três computadores separados, instaladores gráficos e serviço do macOS, macOS num Mac Intel e o serviço em um Linux com systemd. |
| **Novo na `0.2.7`** | Procedures, gatilhos e lotes com várias gravações no cluster Raft, e grupo de disponibilidade com ouvinte e failover manual. Veja o [resumo](#o-que-mudou-da-026-para-a-027) e o [CHANGELOG](CHANGELOG.md#027---2026-12-31). |
| **Testes da `0.2.7`** | Windows: 1.485 testes Rust aprovados, 0 falhas e 72 ignorados. Ubuntu 24.04: 1.433 aprovados, 0 falhas e 67 ignorados. macOS 27.3.1 (Apple Silicon): 1.433 aprovados, 0 falhas e 69 ignorados. Clippy sem erros nos três. No Windows, os testes de C#, mTLS, reposição de nó e shards passaram à parte. Cluster de três nós no mesmo computador, com quedas, rede cortada (Linux) e JDBC 13.6.3. Medido em 2026-12-30 e 2026-12-31. |
| **Não testado na `0.2.7`** | Cluster em três computadores separados, corte físico de energia, instaladores gráficos e serviço do macOS, macOS num Mac Intel, o serviço em um Linux com systemd e a interface gráfica do SSMS. |
| **Novo na `0.2.6`** | Consultas, bancos de usuário e mais opções de tabela no cluster Raft. Painel Always On no casStudio, cópia inicial retomável e entrada de servidor existente. Veja o [resumo](#o-que-mudou-da-025-para-a-026) e o [CHANGELOG](CHANGELOG.md#026---2026-12-29). |
| **Novo na `0.2.4`** | Service Broker, CLR (C#) e Ledger (blockchain), e correções em tabelas temporárias, colunas calculadas, conversões e permissões. Veja o que mudou, o que conferir antes de atualizar e os limites no [`CHANGELOG.md`](CHANGELOG.md#024---2026-12-28). |
| **Novo na `0.2.3`** | Versão de correções: `MERGE` e restrições, travas e índices únicos, TDS e reset do pool, DDL interrompido, permissões e pacote RPM. Veja [o que mudou e os limites](#o-que-mudou-da-022-para-a-023). |
| **Testes da `0.2.3`** | Windows: 1.091 testes Rust aprovados, 0 falhas e 16 ignorados. Ubuntu 24.04: 1.041 aprovados, 0 falhas e 14 ignorados. macOS 27.3.1 (M1 Pro): 1.041 aprovados, 0 falhas e 14 ignorados, em 2026-12-27. 313 da interface; os três testes de cluster que exigem OpenSSL passaram à parte; Clippy sem erros nos dois; 400 cenários de queda sorteados no Ubuntu; SqlClient 8.0.0, ODBC 17 e 18, JDBC 13.6.3 e SMO 181.48.0 no Windows; pastas e backups da `0.2.0`, `0.2.1` e `0.2.2` conferidos com `DBCC CHECKDB`. Medido em 2026-12-27. |
| **Não testado na `0.2.3`** | Instaladores gráficos e serviço do macOS, macOS num Mac Intel, interface gráfica do SSMS, corte físico de energia, execução do instalador `.exe` de ponta a ponta, o serviço em um Linux com systemd e a imagem Docker em servidor Linux real ou acessada de outro computador. |
| **Novo na `0.2.2`** | Versão de correções: falha ao gravar o log, arquivo preso por outro programa, `ROLLBACK`, `sp_getapplock`, reset do pool, `RESTORE`, cluster e permissões. Acrescenta a opção `--listen-local-ips` para `localhost` no Windows. Veja [o que mudou e os limites](#o-que-mudou-da-021-para-a-022). |
| **Testes da `0.2.2`** | 996 testes Rust aprovados, 0 falhas e 14 ignorados; 313 da interface; os três testes de cluster que exigem OpenSSL passaram à parte; Clippy sem erros no Windows. Medido em 2026-12-25. Imagem Docker testada em 2026-12-25, com Docker Desktop no Windows: 24 verificações, 0 falhas (subir do zero, manter dados ao recriar, queda com transação aberta, backup e `RESTORE`, `CHECKDB`, TLS e pasta da `0.2.0`). |
| **Drivers externos na `0.2.2`** | SqlClient, ODBC 17 e 18, JDBC e as bibliotecas SMO do SSMS foram testados no Windows. |
| **Não testado na `0.2.2`** | Linux, macOS, imagem Docker em servidor Linux real ou acessada de outro computador, a interface gráfica do SSMS e o corte físico de energia. |
| **Novo na `0.2.1`** | Versão de correções: gravações simultâneas, deadlock, cancelamento, recuperação após queda, `RESTORE`, busca por texto com índice, `JOIN` entre tipos diferentes e permissões. Traz a imagem [Docker](#docker) `webfinan/cassql`. Veja [o que mudou](#o-que-mudou-da-020-para-a-021). |
| **Testes da `0.2.1`** | 931 testes Rust aprovados, 0 falhas e 13 ignorados; os três de cluster (sharding, reposição de nó e mTLS) rodaram à parte e passaram. Os 13 arquivos de teste da interface passaram. Clippy sem erros no Windows e no Linux. Com os executáveis do pacote Windows: SqlClient, ODBC 17 e 18, JDBC e bibliotecas SMO; 8 sessões gravando a mesma linha sem perder alteração; 12 cenários de queda do processo sem perder linha confirmada. Medido em 2026-12-24. |
| **Não testado na `0.2.1`** | Corte físico de energia, interface gráfica do SSMS e imagem Docker em servidor Linux real ou acessada de outro computador. |
| **Novo na `v0.1.1`** | Serviço nativo do Windows · `datetime2(7)` com precisão de 100 ns · `json` e `vector` binários no TDS · `RESTORE` de `.bak` do Microsoft SQL Server (parcial) · `FOR ATTACH` corrigido. Detalhes no [`CHANGELOG.md`](CHANGELOG.md). |
| **Testes da `v0.1.1`** | 466 passando, 0 falhas, 4 ignorados (dependem de arquivos reais do SQL Server). Clippy com `--all-targets -D warnings` sem avisos. Medido em 2026-12-04, no Windows x64. |
| **Novo na `0.2.0`** | Servidor anunciado como SQL Server 2025 RTM (`17.0.1000.7`, nível 170): `REGEXP_*`, funções fuzzy, `BASE64_*`, `UNISTR`, `\|\|`, `PRODUCT`, `JSON_*AGG`, conferência de permissões no caminho procedural e [autenticação do Windows](#autenticação-do-windows) (SSPI sobre TLS, logins `FROM WINDOWS`). Veja as [correções da auditoria](#correções-da-auditoria) e o [`CHANGELOG.md`](CHANGELOG.md). |
| **Testes da `0.2.0`** | 703 testes Rust e 313 JavaScript aprovados, 0 falhas e 13 testes Rust ignorados; três deles são E2E de cluster (sharding, reposição de nó e mTLS), que rodam à parte, em job manual ou noturno. Clippy sem erros em `--workspace --all-targets --locked -- -D warnings` no Windows, Linux e macOS, com Rust 1.100.1. O Cargo emite 14 avisos de manifesto: 4 campos e 10 dependências declarados e não usados. Biblioteca SMO 181.48.0: 43 de 43 cenários, contra o ZIP Windows candidato. Medido em 2026-12-20 e 2026-12-21. |
| **Não homologado na `0.2.0`** | Microsoft Entra em tenant real (só com emissor de teste), interface gráfica do SSMS 21/22, login sem `sysadmin` em cópia de dados real e Kerberos em domínio. Pacotes macOS sem assinatura nem notarização. |
| **Auditoria T-SQL** | 462 comandos: 247 `PASS`, 76 `PARTIAL`, 0 `FAIL`, 131 `UNSUPPORTED`, 8 `DEPRECATED`. Feita em 2026-11-30, na `v0.1.0`, e **não repetida** na `v0.1.1` nem na `0.2.0`. Placar completo na [Matriz de Compatibilidade](docs/MATRIZ_COMPATIBILIDADE.md). |

> **Não volte da `v0.1.1` para a `v0.1.0` com os mesmos dados.** O formato em disco de datas e de `vector` mudou, e a `v0.1.0` não recusa o formato novo: ela abre a pasta de dados sem erro e devolve `NULL` no lugar das linhas, e restaura um `.bak` novo sem avisar. No sentido contrário funciona: a `v0.1.1` lê pastas de dados e `.bak` da `v0.1.0` (os valores que ela gravou continuam com 6 casas decimais). Faça backup antes de atualizar.

---

## O que mudou na 0.2.8

- **Backups do SQL Server:** o `RESTORE` aceita `.bak` do 2016, 2019, 2022 e 2025 com ou sem compressão, feito com o banco em uso, em vários arquivos e diferencial. Veja [Trazer um banco do SQL Server](#trazer-um-banco-do-sql-server).
- **Mais do banco é importado:** chaves, índices, `DEFAULT`, `CHECK`, views, procedures, funções, gatilhos, sequences, sinônimos, tipos e tabelas com compressão `ROW` e `PAGE`. A mensagem do `RESTORE` lista o que ficou de fora, com nome e motivo.
- **Recusa em vez de dado errado:** backup danificado, cortado, criptografado ou de outro conjunto é recusado, e o banco existente fica intacto. Uma queda do servidor no meio do `RESTORE` não deixa banco incompleto.
- **`RESTORE` sem o peso dos outros bancos:** os índices são montados depois dos dados, com uma gravação só.
- **SSMS 19.2 e 20.2:** crie e altere tabelas pelo designer.
- **`FOR ATTACH` mais seguro:** arquivos que dependem do log, incompletos ou com TDE são recusados.

**Atenção ao atualizar:**

- Pare o servidor e copie a pasta de dados antes de instalar.
- Na 0.2.7 e nas anteriores, um backup do SQL Server feito com o banco em uso podia entrar com a contagem de linhas errada, sem aviso. **Refaça esses `RESTORE` com a 0.2.8.**
- Nessas versões, um `.mdf` incompleto podia entrar com zero tabelas. Confira os bancos anexados com `FOR ATTACH`.
- Script que soma `sys.partitions.rows` precisa filtrar `index_id IN (0, 1)`.

A lista completa e os limites estão no [`CHANGELOG.md`](CHANGELOG.md#028---2027-01-01).

## O que mudou da 0.2.6 para a 0.2.7

- **T-SQL ampliado no [cluster Raft experimental](#cluster-raft-experimental):** procedures, views, funções, gatilhos, `MERGE`, `OUTPUT`, tabelas temporárias e lotes com várias gravações. O `setAutoCommit(false)` do JDBC funciona.
- **[Grupo de disponibilidade](#grupo-de-disponibilidade):** criação, adesão, failover manual, ouvinte e rota de leitura, por T-SQL ou pelo painel do casStudio.
- **Manutenção do cluster:** troca do certificado de um nó reposto sem mudar o ID, limpeza automática das cópias antigas do motor e parada de todos os nós com um só pedido.
- **Correções fora do cluster:** parâmetros de saída no JDBC e em `sp_executesql`, senha que aparecia em `sys.dm_exec_query_stats` e verificação do Ledger com transações cruzadas.

**Atenção ao atualizar:** em um cluster vindo da 0.2.6, os recursos novos dependem de `EXEC cassql_enable_raft_v4`, com todos os nós na 0.2.7. Depois disso, a volta exige o backup.

A lista completa e os limites estão no [`CHANGELOG.md`](CHANGELOG.md#027---2026-12-31).

## O que mudou da 0.2.5 para a 0.2.6

- O [cluster Raft experimental](#cluster-raft-experimental) aceita consultas mais completas, conexão direta em bancos de usuário, chaves, restrições e índices em tabelas `dbo`.
- O casStudio mostra o painel Always On. A cópia inicial aceita mais de 1 GiB e pode ser retomada. Um servidor casSQL existente pode entrar no cluster sem alterar a pasta original.
- Cada nó sem sharding cria sua primeira imagem de recuperação logo ao entrar no grupo. O log do líder e o painel avisam quando um nó volta vazio com o mesmo ID.
- A recusa de um comando do formato novo informa a causa conhecida e orienta a repetir quando a recusa for temporária. No casStudio em inglês, a descrição de “Verificar existência do objeto” foi traduzida.

## O que mudou da 0.2.4 para a 0.2.5

**Novidades:**

- **Repositório de Consultas (Query Store):** guarda o texto, o plano, a duração, as linhas e as execuções de cada consulta, e o histórico continua depois de reiniciar. Vem desligado: ligue por banco com `ALTER DATABASE [banco] SET QUERY_STORE = ON`. `sp_query_store_force_plan` força a varredura ou a busca por índice.
- **Logs de erros reais:** `sp_readerrorlog` e `xp_readerrorlog` leem o log do servidor e o do Agent, com filtro de texto, período e ordem. `sp_enumerrorlogs` lista os arquivos, e `sp_cycle_errorlog` e `sp_cycle_agent_errorlog` começam outro.
- **Instalador só do casStudio:** para Windows, macOS e Linux, sem servidor nem serviço. Veja [Só o casStudio](#só-o-casstudio).
- **casStudio:** relatórios de maior consumo e de consultas em regressão, Repositório de Consultas nas propriedades do banco e logs arquivados.
- **Idioma:** no Windows, o idioma escolhido no instalador, português ou inglês, vale também no casStudio e no configurador do serviço. Veja [Idioma do casStudio](#idioma-do-casstudio).

**Correções:**

- Divisão de `decimal` com a precisão do tipo declarado, como no SQL Server.
- Coluna calculada em visão, CTE, subconsulta, união e `VALUES` recebe o tipo da expressão.
- `CREATE` e `ALTER FUNCTION` recusam tabela `#temp` (2772) e comandos com efeito colateral (443). Subconsulta em `OUTPUT` dá 10705.
- A instalação silenciosa no Windows aceita `/GENERATEPASSWORD` sozinho.

**Atenção ao atualizar:**

- Pare o servidor e copie a pasta de dados antes de instalar.
- Divisões com `decimal` podem ter mais casas, e a última pode mudar: `2/3.0` dá `0.666666`. Confira relatórios e comparações por igualdade.
- Script que recria uma função que grava em tabela passa a dar 443. Leve a gravação para uma procedure.

**Limites:** o Repositório de Consultas não mede CPU, leituras nem esperas, usa até 32 MB para todos os bancos, não vai no backup e, ligado, deixa consultas muito curtas mais lentas. No cluster Raft, ele e as procedures de log dão erro 40510.

A lista completa está no [`CHANGELOG.md`](CHANGELOG.md#025---2026-12-29).

## O que mudou da 0.2.3 para a 0.2.4

- **Service Broker:** filas, serviços e conversas no mesmo banco, entre bancos e entre servidores casSQL ([guia](docs/SERVICE_BROKER.md)).
- **CLR (C#):** funções, procedures, agregados, gatilhos e tipos em processo isolado, com .NET 10 ([guia](docs/CLR.md)).
- **Ledger, o Livro-Razão:** tabelas com histórico, digest e verificação ([guia](docs/LEDGER.md)).
- **Correções:** tipo das colunas calculadas, conversão ao atribuir variáveis, subconsultas em `UPDATE` e `MERGE`, e permissões.

Os avisos para atualizar e os limites estão no [`CHANGELOG.md`](CHANGELOG.md#024---2026-12-28).

## O que mudou da 0.2.2 para a 0.2.3

**Principais correções:**

- `MERGE` executa os gatilhos e aceita tabelas temporárias e variáveis de tabela; `WITH CHECK` valida as linhas existentes.
- Travas e concorrência: reservas de leitura, `READPAST`, isolamento, deadlocks e `DEADLOCK_PRIORITY`. Índices únicos seguem a colação e consultas parametrizadas podem usar o índice.
- TDS descarta lote cancelado durante o envio, o reset do pool restaura banco e opções, e as DMVs mostram IP e porta reais.
- O log protege DDL interrompido, e o pacote RPM pode ser atualizado e removido.
- Segurança: LEDGER não implementado é recusado, o pool fecha a conexão sob `EXECUTE AS` sem `REVERT` e o `ROLLBACK` de permissões não as transfere a usuários ou papéis recriados.

**Atenção ao atualizar:**

- A espera por trava não tem prazo por padrão; configure `SET LOCK_TIMEOUT` quando necessário.
- Erros como o 245 encerram o lote; com `XACT_ABORT ON`, faça `ROLLBACK` no `CATCH` antes de gravar.
- `ADD CONSTRAINT` pode retornar 547 ou 2714, `MERGE` passa a executar gatilhos, `IDENTITY` pode saltar números após queda e `sp_executesql` e `EXEC(...)` deixam de ver variáveis do chamador.
- `sp_executesql` retorna 8114 quando o valor não converte para o tipo do parâmetro; antes, usava o valor original sem aviso. `READPAST` com `HOLDLOCK` ou `SERIALIZABLE`, ou em sessão `SERIALIZABLE` ou `READ UNCOMMITTED`, retorna 650.
- Quem tem o RPM da `0.2.2` precisa de um comando próprio para atualizar ou remover. O DEB passa a exigir `libc6` 2.39 ou mais nova.

**Limites:** gatilhos ainda compartilham variáveis do chamador; dicas de tabela no alvo de `UPDATE` e `DELETE` são ignoradas; sem teste dos instaladores gráficos do macOS, da interface gráfica do SSMS ou de corte físico de energia.

A lista completa, com os comandos do RPM, está no [`CHANGELOG.md`](CHANGELOG.md).

## O que mudou da 0.2.1 para a 0.2.2

Versão só de correções. Detalhes no [`CHANGELOG.md`](CHANGELOG.md).

- **Falha ao gravar o log de transações:** a mudança não vai mais para o arquivo de dados. As gravações ficam suspensas até o servidor ser reiniciado. Fora do cluster, a leitura continua, menos depois de um `ROLLBACK` interrompido ou de um `COMMIT` com resultado indeterminado. No cluster, o nó encerra e se recupera ao ser reiniciado, com as exceções do item Cluster, abaixo.
- **Arquivo da pasta de dados preso por outro programa:** no Windows, a troca do arquivo é repetida por um instante, menos quando o cluster aplica o log Raft: nesse caso não há repetição, e o nó encerra. Fora do cluster, se continuar preso, o comando dá erro, e o que ele mudou é desfeito na memória ou fica para o próximo `COMMIT` (veja os limites abaixo). Um `DROP INDEX` recusado não tem efeito: o índice continua valendo.
- **`ROLLBACK` com um arquivo da pasta de dados preso, fora do cluster:** desfazer uma transação podia perder dados: um `DROP TABLE` desfeito voltava vazio, e uma alteração confirmada depois podia sumir numa queda. `DROP INDEX` podia responder sucesso sem ter valido. Agora o desfazer é completo, ou o servidor pede para reiniciar e termina de desfazer ao abrir. O que muda para quem usa:
  - se o desfazer parar no meio, o servidor inteiro fica suspenso, com todos os bancos, inclusive para leitura, até ser reiniciado;
  - um `ROLLBACK` desfeito na memória, mas ainda não gravado, responde sucesso. Ele é gravado antes do próximo `COMMIT` ou de comandos como `DENY`, `DROP TABLE`, `DROP DATABASE` e `NEXT VALUE FOR`. Quando o que se desfaz é `CREATE`, `ALTER` ou `DROP` e o arquivo está preso, o `ROLLBACK` até um savepoint dá erro e pode ser repetido depois que o arquivo for solto;
  - com um `ROLLBACK` ainda por gravar e o arquivo ainda preso, `DENY`, `DROP TABLE`, `DROP DATABASE`, `NEXT VALUE FOR` e parecidos são recusados, sem efeito. `INSERT`, `UPDATE`, `DELETE` e `COMMIT` também dão erro até o arquivo ser solto; no `COMMIT` explícito, a transação continua aberta.
- **`sp_getapplock`:** a trava da sessão é solta quando a conexão fecha e no reset do pool. Fora do cluster, o reset agora vale também quando preserva a transação (`RESETCONNECTIONSKIPTRAN`) e quando chega junto com o `BeginTransaction`. Se a transação anterior não puder ser desfeita, o cliente recebe erro e a conexão é fechada.
- **`RESTORE`:** uma página já ilegível, que o banco restaurado não usa, não impede mais a restauração.
- **Permissões:** o comando que esperava uma tabela confere a permissão de novo depois da espera.
- **`localhost` no Windows:** nova opção `--listen-local-ips`, desligada de fábrica. Veja [localhost no Windows](#localhost-no-windows).
- **Cluster:** nó que caía instalando um snapshot ou gravando o log volta a abrir, com três exceções: membro do grupo que ainda não tem snapshot próprio; pasta que já tem três gerações `engine-<uuid>`, quando a recuperação precisa criar outra; e aprendiz (nó novo que substitui outro) que cai instalando o primeiro snapshot, depois de trocar o motor e antes de gravar o novo estado. Veja [Cluster Raft experimental](#cluster-raft-experimental). Nó atrasado não para mais antes de alcançar o líder por prazo curto de gravação.

**Limites da `0.2.2`:** o [histórico da 0.2.2](CHANGELOG.md#022---2026-12-25) registra também os casos corrigidos na candidata. Entre os limites que continuam:

- **Depois de uma falha ao gravar o log,** as gravações só voltam quando o servidor é reiniciado. Se o erro disser que o `COMMIT` teve resultado indeterminado, a transação pode ter sido confirmada: confira os dados depois de reiniciar, antes de repetir.
- **`CREATE PROCEDURE`, `CREATE DATABASE` e comandos parecidos** recusados por causa de um arquivo preso ainda podem valer, e são gravados no próximo `COMMIT`.
- **Página danificada sem dono** continua aparecendo no `DBCC CHECKDB` depois do `RESTORE`.
- **`localhost`:** a recusa a outro computador ainda não foi vista a partir de um segundo aparelho real.
- **Cluster, réplica que sumiu da rede:** com um envio do log pendente para ela, a parada do nó pode demorar cerca de 2 s, ou até 34 s se o envio for muito grande. Um envio perto de 64 MiB em rede lenta pode ser repetido sem concluir.

---

## O que mudou da 0.2.0 para a 0.2.1

Versão de correções, sem grandes recursos novos. O detalhe de cada item, os avisos e os limites estão no [`CHANGELOG.md`](CHANGELOG.md).

> **Antes de atualizar:** faça uma cópia da pasta de dados com o servidor parado. A atualização não conserta valores que a `0.2.0` já gravou errado: confira saldos, estoques e contadores que várias sessões alteram ao mesmo tempo. A primeira abertura refaz os índices e pode demorar mais.

### Dados e transações

- **Gravações simultâneas:** duas sessões na mesma linha não apagam mais a alteração uma da outra, e valor desfeito não volta para a tabela.
- **Leitura:** consultas não mostram mais dado ainda não confirmado por outra transação.
- **Chaves e FK:** transações simultâneas não geram mais chave duplicada nem linha filha sem pai, e a exclusão em cascata alcança todos os níveis.
- **Deadlock (1205):** encerra a transação da vítima, como no SQL Server.
- **`XACT_ABORT ON`:** vale também em procedure chamada pelo programa.
- **Cancelar a consulta:** para o lote inteiro e desfaz o comando em curso.
- **`SET LOCK_TIMEOUT` e `sp_getapplock`:** respeitam o prazo pedido.
- **`KILL`:** interrompe o comando em execução.
- **`OUTPUT ... INTO`:** respeita a transação e as restrições da tabela de destino.

### Consultas

- **Busca em texto com índice:** acha também as linhas que só diferem em maiúsculas.
- **`JOIN` entre tipos diferentes:** acha os pares; número com texto que não converte passa a dar erro 245.
- **`UPDATE`, `DELETE` e `MERGE`:** alvo ambíguo é recusado.
- **`WHILE` e `GOTO`:** não param mais em 100.000 voltas.

### Estrutura do banco

- **`ALTER TABLE`:** regrava as linhas existentes, sem valor na coluna errada.
- **`sp_rename`:** não apaga mais o objeto que já tinha o nome novo.
- **`ROLLBACK` de `CREATE`, `DROP` e índices:** não desfaz o que outra sessão confirmou.
- **Renomear banco:** usuários, permissões e chaves acompanham.
- **Dono do banco:** `ALTER AUTHORIZATION ON DATABASE` e `sp_changedbowner` funcionam.
- **`READ_ONLY` e `OFFLINE`:** recusam também a gravação vinda de outro banco.

### Backup, queda e parada

- **Recuperação depois de uma queda:** corrigidos casos de linhas perdidas, duplicadas ou ilegíveis e de servidor que não abria.
- **`RESTORE`:** refaz os índices, inclusive os únicos.
- **Backup:** leva só dados confirmados; o cifrado pode ser restaurado, e o incompleto é recusado.
- **Parada do servidor:** termina mesmo com um comando demorado em curso.

### Segurança

- **Permissões:** seguem o objeto, e não o nome. Coluna negada, view, papel e usuário passam a ser conferidos em mais comandos.
- **SQL Agent:** criar e executar trabalhos exige `sysadmin`.
- **Senhas:** não aparecem mais no log de depuração.
- **Arquivos secretos no Windows:** acesso restrito a SYSTEM, Administradores e ao dono.
- **TDE:** é recusado, em vez de aceito sem cifrar nada.

### Instalação

- **Docker:** imagem pronta [`webfinan/cassql`](https://hub.docker.com/r/webfinan/cassql), só com o motor e a linha de comando. Veja [como executar](#docker).
- **casStudio:** acompanha a versão, sem mudança visível.

---

## O que mudou da 0.1.1 para a 0.2.0

Resumo das mudanças da `0.2.0` em relação à `v0.1.1`. Para casos específicos e diferenças em relação ao SQL Server, consulte também o [changelog](CHANGELOG.md) e as [limitações conhecidas](#limitações-conhecidas).

### Compatibilidade com SQL Server 2025

- **Identificação do servidor:** `@@VERSION`, `SERVERPROPERTY`, PreLogin e LOGINACK anunciam SQL Server 2025 RTM (`17.0.1000.7`), em lugar de SQL Server 2022. O protocolo continua MS-TDS 7.4 e 8.0.
- **Nível de compatibilidade 170:** padrão em bancos novos. `ALTER DATABASE ... SET COMPATIBILITY_LEVEL` aceita os níveis de 100 a 170 em passos de 10; níveis inválidos retornam 15048.
- **Migração do catálogo:** ao abrir dados anteriores, `tempdb`, `model` e `msdb` passam para 170. `master` e bancos de usuário preservam o nível registrado; quando esse campo não existe, o padrão legado é 160.
- **Versão interna 998:** anunciada pelo catálogo e gravada nos backups nativos novos, junto com a versão principal 17. O código da `0.2.0` continua restaurando backups nativos da `0.1.1` (versão interna 957).
- **Validação de SMO:** a biblioteca dos SSMS 21 e 22 passou em 43 de 43 cenários; as bibliotecas dos SSMS 19.2 e 20.2 passaram em 15 de 15 por combinação, com limites na geração de scripts e na alteração do nível de compatibilidade. A validação se refere às bibliotecas; veja [Compatibilidade verificada](#compatibilidade-verificada).
- **Metadados de vetores e bloqueio otimizado:** `sys.columns` e `sys.all_columns` informam dimensão e tipo-base de `vector` (`float32`). `sys.databases` expõe `is_optimized_locking_on`, sempre `0`: a otimização em si não foi implementada.
- **Tipos adicionais no catálogo:** `TYPE_ID` e `TYPE_NAME` reconhecem `image`, `text`, `ntext`, `json`, `sql_variant`, `vector` e `sysname`.
- **Identificação da autenticação externa:** `SERVERPROPERTY('IsExternalAuthenticationOnly')` retorna `0`, pois o servidor aceita autenticação SQL.

### Backup, restauração e integridade

- **Múltiplos arquivos e filegroups:** a importação por `.bak` e `FOR ATTACH` abrange tabelas distribuídas por `.ndf`, partições em filegroups diferentes, LOB em filegroup próprio e filegroups somente leitura.
- **Backup parcial `READ_WRITE_FILEGROUPS`:** o `RESTORE DATABASE` importa os grupos presentes. Tabelas de grupos ausentes são ignoradas com aviso.
- **Localização de `.ndf` no `FOR ATTACH`:** ao informar só o `.mdf`, o servidor tenta abrir os `.ndf` pelos caminhos registrados. Se um deles faltar, o erro 5120 identifica o arquivo.
- **Filegroup memory-optimized:** o leitor aceita o contêiner e importa as tabelas em disco. As tabelas memory-optimized são ignoradas com aviso.
- **Metadados de `RESTORE FILELISTONLY`:** `IsReadOnly`, `IsPresent` e `BackupSizeInBytes` vêm do `.bak` Microsoft. O contêiner memory-optimized é identificado como tipo `S`; arquivos removidos deixam de ser listados.
- **Lista de arquivos de `DBCC CHECKPRIMARYFILE`:** arquivos removidos do banco deixam de aparecer mesmo quando ainda constam no `.mdf`.
- **Restauração nativa:** o `RESTORE` valida os dados em uma pasta temporária antes da troca. Se a troca for interrompida, o marcador `restore.pending.json` orienta a recuperação da versão anterior antes da abertura do catálogo.
- **`COMMIT` durável:** os bloqueios da transação são mantidos até a confirmação da gravação durável.
- **Recuperação WAL:** `Relocate` registra origem e destino de linhas movidas, para refazer ou desfazer atualizações sucessivas. Falha de checkpoint preserva o WAL. Veja o alcance da validação em [Problemas conhecidos](#problemas-conhecidos).
- **Integridade do `MERGE`:** as alterações registram informações para recuperação, respeitam ações de chaves estrangeiras e são revertidas em caso de conflito de índice único.
- **Visibilidade em `READ COMMITTED`:** linhas inseridas e apagadas por outra transação ainda aberta deixam de aparecer na leitura.

### T-SQL e desempenho

- **Expressões regulares:** `REGEXP_LIKE`, `REGEXP_REPLACE`, `REGEXP_SUBSTR`, `REGEXP_INSTR`, `REGEXP_COUNT`, `REGEXP_MATCHES` e `REGEXP_SPLIT_TO_TABLE`, com limites de recursos e cancelamento. `REGEXP_LIKE` e as duas funções de tabela exigem nível 170.
- **Base64:** `BASE64_ENCODE` e `BASE64_DECODE` convertem entre bytes e texto Base64; entrada inválida na decodificação retorna 9803.
- **Escapes Unicode:** `UNISTR` converte sequências de escape em caracteres Unicode e valida escapes inválidos.
- **Comparação aproximada de texto:** `EDIT_DISTANCE`, `EDIT_DISTANCE_SIMILARITY`, `JARO_WINKLER_DISTANCE` e `JARO_WINKLER_SIMILARITY` calculam distância e similaridade. O limite de distância opcional permite encerrar cedo o cálculo de `EDIT_DISTANCE`.
- **`SUBSTRING` com comprimento opcional:** a forma com dois argumentos retorna do início indicado até o final do valor.
- **`DATEADD` com `bigint`:** aceita deslocamentos inteiros de 64 bits e retorna 517 quando o cálculo excede a faixa suportada, incluindo o cálculo de meses.
- **Funções de vetor:** `VECTOR_NORM`, `VECTOR_NORMALIZE` e `VECTORPROPERTY` operam sobre vetores `float32`.
- **Concatenação ANSI:** `||` concatena e `||=` faz a atribuição composta. `NULL` em qualquer lado resulta em `NULL`, independentemente de `CONCAT_NULL_YIELDS_NULL`.
- **Data atual:** `CURRENT_DATE` retorna a data local, sem hora.
- **Agregado `PRODUCT`:** calcula o produto dos valores e reporta overflow. O tipo de retorno depende do argumento.
- **Agregados JSON:** `JSON_OBJECTAGG` e `JSON_ARRAYAGG` aceitam as opções de tratamento de `NULL`. O agregado de arrays aceita `ORDER BY`.
- **Decimais calculados:** a precisão no TDS e no `SELECT INTO` comporta os valores das linhas posteriores, sem depender da primeira linha. Nesses casos, metadados calculados usam `decimal(38, s)`; tipos declarados e `CAST` explícito preservam precisão e escala.
- **Conversões em `ISNULL`:** na projeção, casos tipados convertem o segundo argumento ao tipo do primeiro. Isso corrige truncamento numérico, sinaliza overflow e preserva valores válidos de data, hora, GUID e `bit`.
- **Inferência de tipos em `VALUES`:** nos casos numéricos corrigidos, o tipo e a escala consideram as linhas seguintes para evitar truncamentos em combinações de inteiros e decimais.
- **`SELECT INTO` com operações de conjunto:** a tabela recebe o resultado completo de `UNION`, `UNION ALL`, `EXCEPT` ou `INTERSECT` quando o `INTO` está no primeiro `SELECT`, com as mesmas verificações de permissão do caso simples.
- **Tipos em operações de conjunto:** a combinação considera o tipo declarado mesmo em ramos vazios ou com `CAST(NULL AS tipo)`. Texto e binário usam comprimento compatível entre os ramos; conversões inválidas dos casos corrigidos retornam erro em vez de produzir zero.
- **Comprimento padrão em `CAST` e `CONVERT`:** tipos textuais e binários sem comprimento explícito usam 30. O padrão de `DECLARE` permanece 1.
- **Expressões persistidas:** a semântica de comprimento 30 de `CAST` e `CONVERT` é preservada também em `DEFAULT` e colunas computadas.
- **Funções de tabela inline:** `RETURNS TABLE AS RETURN SELECT ...` armazena o corpo sem exigir parênteses, inclusive com parâmetros e com `RETURN WITH ... SELECT`.
- **Funções embutidas mais rápidas:** a preparação de `IDENT_CURRENT` ocorre apenas quando a função é chamada, evitando copiar o catálogo para cada chamada de outras funções por linha.
- **Mensagens longas no TDS:** erros acima de 2047 unidades UTF-16 são truncados com reticências. `PRINT` é limitado a 8000 unidades UTF-16; o corte preserva caracteres suplementares.
- **Proteção da pilha:** cadeias excessivamente longas de `COLLATE` ou operadores bit a bit retornam 8631.
- **Precedência de operadores bit a bit:** `&`, `^` e `|` ficam no mesmo nível de `+`, `-` e `||`, com avaliação da esquerda para a direita.
- **`DISTINCT` em funções de janela:** combinações como `SUM(DISTINCT x) OVER (...)` retornam 10759.
- **`SUM` de inteiros pequenos:** `SUM(tinyint)` e `SUM(smallint)` acumulam e retornam `int`, evitando overflow prematuro.
- **Precisão de `AVG(decimal)`:** o agregado comum acumula sem descartar a escala à medida que lê as linhas. O caso com `OVER` continua usando `float`.
- **Leitura exata de `float`:** a desserialização preserva o valor binário que foi gravado, sem alteração no formato em disco.
- **Atribuição simultânea em `UPDATE`:** `SET @v = coluna = expressão` atribui à coluna e à variável. Ainda há avaliação dupla da expressão.
- **Sintaxe de procedures e triggers:** `WITH EXECUTE AS` é aceito nos casos corrigidos de procedure e trigger, e `WITH ENCRYPTION` é aceito no trigger. Essas opções são aceitas pela sintaxe e ignoradas na execução.
- **Subconsultas em expressões de tabela:** `DEFAULT`, `CHECK` e colunas computadas rejeitam subconsultas com o erro 1046.
- **`ALTER TABLE` em tabelas temporárias:** suporta `ADD`/`DROP` de colunas e constraints. Um `DEFAULT` de coluna `NOT NULL` pode preencher as linhas existentes conforme a operação.
- **Destino de `OUTPUT INTO`:** a lista explícita seleciona as colunas de destino, e cada valor é convertido ao tipo da coluna correspondente.
- **CTE como alvo de `UPDATE` e `DELETE`:** nos casos de uma tabela base, a operação atinge as linhas selecionadas pela CTE e confere a permissão na tabela base.
- **Fuso horário em `DATEDIFF` e `DATEDIFF_BIG`:** o cálculo considera o deslocamento de fuso dos valores temporais.
- **Tipo de retorno de `POWER`:** bases inteiras preservam o tipo de retorno, inclusive com expoente negativo.
- **Overflow da aritmética `datetime`:** soma, subtração e conversão de dias para ticks retornam erro SQL 8115 quando excedem a faixa, sem interromper o servidor.

### Segurança e autenticação

- **Permissões no caminho procedural:** cursores, subconsultas, funções de usuário e expressões de comandos procedurais passam pelas verificações de acesso correspondentes.
- **Permissões administrativas:** `KILL`, `ALTER DATABASE`, `RECONFIGURE`, os comandos `DBCC` revisados e `xp_readerrorlog` exigem as permissões aplicáveis. As exceções conhecidas em procedures estão documentadas em [Problemas conhecidos](#problemas-conhecidos).
- **Permissões por coluna e aliases:** as verificações distinguem comandos que precisam de acesso a alguma coluna e operações que leem colunas específicas. `ORDER BY` pelo alias da projeção deixa de ser confundido com acesso a outra coluna homônima.
- **Encadeamento de propriedade em triggers:** quando os objetos têm o mesmo dono, o trigger segue a regra de encadeamento usada por procedures.
- **Procedures temporárias por sessão:** uma `#procedure` pertence à conexão que a criou e é removida ao encerrar a sessão.
- **Visibilidade de metadados e sessões:** catálogos e funções revisados filtram objetos conforme as permissões; sem `VIEW SERVER STATE`, as DMVs e procedimentos revisados mostram só a própria sessão.
- **Proteção de SPID:** novas conexões recebem IDs de 52 a 32767 sem reutilizar IDs ativos. O encerramento limpa cursores e estado de cancelamento da sessão.
- **Autenticação Windows:** o servidor Windows aceita SSPI sobre TDS 8.0 Strict com TLS e vínculo ao certificado. A validação foi feita com conta local (NTLM) pelo casStudio.
- **Logins Windows por SID:** `CREATE LOGIN ... FROM WINDOWS` vincula a conta individual pelo SID, sem senha SQL.
- **Sem senha implícita para novos logins:** `CREATE LOGIN` pela autenticação SQL exige senha; uma origem externa não suportada não vira login SQL.
- **Microsoft Entra, experimental:** FEDAUTH no TDS 8.0 com validação do token por um auxiliar .NET 10 e os seis métodos no casStudio. Testado só com emissor OIDC de teste; veja [Microsoft Entra (experimental)](#microsoft-entra-experimental).
- **Rejeição de autenticação indisponível:** pedidos Microsoft Entra sem configuração e SSPI fora das condições suportadas são rejeitados no logon, sem cair para a senha SQL.
- **Mesmas regras de segurança no standalone e no Raft:** `DENY` em `GRANT` e em `ALTER ANY USER/ROLE/SERVER ROLE`, posse de papéis e auditoria obrigatória valiam só no Raft. O logon SQL do Raft passa a seguir o bloqueio por tentativas falhas.
- **Remoção de login conectado:** `DROP LOGIN` retorna 15434 se o login tem sessão aberta. Uma sessão de login removido continua sujeita à autorização.
- **Remapeamento de usuários:** `ALTER USER ... WITH LOGIN` exige `CONTROL` no banco e valida se o remapeamento preserva o tipo do usuário e se o destino está disponível.
- **Identidade e auditoria do logon:** `auth_scheme` e o SID nas DMVs refletem a autenticação real. Falhas de logon Windows entram na auditoria.
- **Escuta externa:** com autenticação habilitada, o servidor verifica a senha persistida do `sa` antes de aceitar escuta fora de loopback.

### Ferramentas e operação

- **Banco dos passos do SQL Agent:** se não for possível abrir o banco configurado, o passo falha em vez de executar em `master`.
- **Histórico do Agent durante jobs:** o agendador libera o bloqueio do Agent durante a execução do SQL, permitindo consultar o histórico nesse intervalo.
- **Reenvio de lotes no casStudio:** o cliente evita repetir automaticamente um lote cujo envio ficou indeterminado.
- **Edição de dados no casStudio:** a grade limita a edição aos dados da consulta original.
- **Troca de conexão no casStudio:** pede confirmação quando há uma transação aberta.
- **Banco padrão e reuso de conexão no casStudio:** deixar o banco em branco usa o banco padrão do login. Projetos só reutilizam conexão com o mesmo método de autenticação e a mesma CA.
- **Criação de login Windows no casStudio:** a tela de logons gera `CREATE LOGIN ... FROM WINDOWS`.
- **Código de saída da CLI:** `cassql-cli query` retorna `1` em caso de erro SQL, permitindo detectá-lo em scripts.
- **Instalação no Linux:** o instalador usa o caminho da unit systemd que gerou.
- **Serviço do macOS:** depois da instalação, o serviço não depende do DMG montado.
- **Cluster Raft experimental:** opcional. O gateway encaminha novas conexões `rw` ao líder e distribui conexões `ro` às réplicas, com fallback pela porta somente leitura do líder. O líder confirma a escrita após o quórum e aplicação local. Após failover entre nós ativos, o cliente reconecta. Veja [Cluster Raft experimental](#cluster-raft-experimental).
- **Reinício e trava de dados:** o próprio nó pode reabrir seu diretório após desligamento limpo. Depois de uma queda, o Raft pode reconstruir a partir de snapshot local e log confirmado, sob as condições descritas em [Cluster Raft experimental](#cluster-raft-experimental). A trava exclusiva impede que duas instâncias, em standalone ou Raft, abram simultaneamente a mesma pasta de dados.

![Diagrama conceitual: aplicações TDS acessam um gateway casSQL conectado a três nós; a camada Raft coordena a replicação e o consenso.](docs/cluster-raft-arquitetura.svg)

*Reprodução do diagrama conceitual. No modo experimental, o gateway encaminha conexões pelas portas `rw` e `ro`; não inspeciona nem roteia consultas individuais. Os nós são réplicas. A indicação “Shard / Réplica” ilustra o desenho; o sharding experimental tem configuração própria, descrita na seção do cluster. Os clientes no topo são exemplos do ecossistema TDS, não uma lista de clientes homologados para o cluster.*

---

## Correções da auditoria

Mudanças de 13/12/2026 no código da `0.2.0`, mais as de autenticação e logins de 17/12/2026. **Não estão nos downloads da `v0.1.1`.** As correções da revisão de 20/12/2026 estão no [`CHANGELOG.md`](CHANGELOG.md).

| Área | O que mudou |
| :--- | :--- |
| Transações e WAL | O `COMMIT` mantém os bloqueios até a gravação durável. Um checkpoint que falha não descarta o log. O registro `Relocate` guarda a origem e o destino da linha para refazer ou desfazer atualizações sucessivas. |
| Restauração nativa | O `RESTORE` valida os dados em uma pasta temporária antes da troca. Se a troca for interrompida, o motor usa `restore.pending.json` para recuperar a versão anterior antes de abrir o catálogo. |
| `MERGE` e isolamento | As alterações registram informações de recuperação, respeitam as ações das chaves estrangeiras e são desfeitas em caso de conflito de índice único. `READ COMMITTED` deixa de exibir linhas inseridas e apagadas por outra transação ainda aberta. |
| SQL Agent | Se a seleção do banco falhar, o passo não roda em `master`. O agendador libera o bloqueio do Agent enquanto executa o SQL, permitindo consultar o histórico durante o trabalho. |
| casStudio | Não repete automaticamente um lote cujo envio ficou incerto. A grade restringe a edição à consulta original. A troca de conexão pede confirmação se houver transação aberta. |
| CLI e T-SQL | `cassql-cli query` retorna código de saída `1` em erro SQL. `DATEDIFF` e `DATEDIFF_BIG` consideram o fuso horário. `POWER` preserva o tipo de retorno de bases inteiras, inclusive com expoente negativo. |
| Segurança e instalação | Com autenticação ativa, a escuta externa depende da senha persistida do `sa`. No Linux, a instalação usa o caminho da unidade gerada. No macOS, o serviço não depende do DMG montado. |
| Autenticação e logins (17/12) | Nova [autenticação do Windows](#autenticação-do-windows). `CREATE LOGIN` sem senha deixa de criar login com senha implícita. A sessão de um login removido continua sujeita às permissões, e `DROP LOGIN` de login conectado dá 15434. `ALTER USER ... WITH LOGIN` exige `CONTROL` no banco (33016, 33017, 15063). Pedidos FEDAUTH (Microsoft Entra) e SSPI sem TLS são recusados no logon, sem cair para a senha SQL. |

**Resultado indeterminado:** se o servidor não puder confirmar a gravação de um `COMMIT` ou `RESTORE`, ele bloqueia novas gravações. Reinicie o motor e confira o estado dos dados antes de repetir a operação. Não apague o WAL nem `restore.pending.json`.

**Compatibilidade:** o motor novo lê os registros `Update` antigos. Não abra um WAL com `Relocate` em uma versão anterior. Mantenha um backup independente antes de atualizar.

---

## Início rápido

**1. Suba o servidor** com o Docker:

```bash
docker run -d --name cassql --restart unless-stopped -p 127.0.0.1:1433:1433 -e CASSQL_SA_PASSWORD='MinhaSenhaForte!2026' -v cassql_data:/var/lib/cassql webfinan/cassql:0.2.8
```

Ou com o [pacote portável](#downloads):

```bash
# Linux
tar -xzf cassql-0.2.8-amd64-linux.tar.gz && cd cassql-0.2.8-amd64
export CASSQL_SA_PASSWORD='MinhaSenhaForte!2026'
./cassql --data-dir ./data --log-dir ./logs
```

```powershell
# Windows, dentro da pasta do .zip descompactado
$env:CASSQL_SA_PASSWORD = 'MinhaSenhaForte!2026'
.\bin\cassql.exe --data-dir .\data --log-dir .\logs
```

**2. Conecte com qualquer cliente SQL Server**, em `127.0.0.1,1433`, login `sa`:

```bash
sqlcmd -S 127.0.0.1,1433 -U sa -P 'MinhaSenhaForte!2026'
```

**3. Rode T-SQL:**

```sql
CREATE DATABASE Loja;
GO
USE Loja;
GO
CREATE TABLE dbo.pedidos (
    id      int IDENTITY PRIMARY KEY,
    cliente nvarchar(40)  NOT NULL,
    valor   decimal(10,2) NOT NULL
);
INSERT dbo.pedidos (cliente, valor) VALUES (N'Ana', 120.50), (N'Bruno', 80), (N'Ana', 39.90);

SELECT cliente, SUM(valor) AS total, RANK() OVER (ORDER BY SUM(valor) DESC) AS posicao
FROM dbo.pedidos GROUP BY cliente ORDER BY posicao;
GO
```

```text
cliente  total   posicao
Ana      160.40  1
Bruno    80.00   2
```

Para os clientes, o servidor se apresenta como SQL Server 2025 RTM (`17.0.1000.7`, nível de compatibilidade 170 nos bancos novos). Isso vale desde a `0.2.0`: a `v0.1.1` publicada se apresenta como SQL Server 2022 (`16.0.1000.6`, nível 160). Desde a `0.2.8`, o SSMS 19 e o 20 recebem `16.0.1000.6`, porque o designer deles recusa servidores 17.x. Eles mostram o nível 170 como 160: confira o nível nos scripts que gerarem.

---

## O que vem no projeto

O workspace Cargo gera **quatro executáveis**:

| Executável | Crate | Função |
| :--- | :--- | :--- |
| `cassql` | `crates/cassql-server` | O servidor de banco de dados (escuta MS-TDS na porta 1433). |
| `cassql-cli` | `tools/cassql-cli` | CLI administrativa: consultas, backup/restore offline, `CHECKDB`, geração de serviço. |
| `cassql-installer` | `install/cassql-installer` | Instala o serviço (systemd, launchd ou Windows) e define a senha do `sa`. Tem interface gráfica (navegador) e linha de comando. |
| `casstudio` | `casStudio` | **cas Management Studio**: Pesquisador de Objetos, editor T-SQL com IntelliSense, plano de execução, designers, backup/restore, segurança, SQL Agent, Monitor de Atividades. |

Os outros 21 crates em `crates/` são as bibliotecas do motor. Veja a [Estrutura do repositório](#estrutura-do-repositório).

---

## Downloads

Pacotes da **`0.2.8`** (página do release: [`v0.2.8`](https://github.com/cas1260/casSQL/releases/tag/v0.2.8)).

| Sistema | Arquivo | Conteúdo |
| :--- | :--- | :--- |
| Windows x64 | [`casSQL-0.2.8-x86_64-setup.exe`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/casSQL-0.2.8-x86_64-setup.exe) | Instalador gráfico: servidor, serviço e ferramentas, com o casStudio opcional |
| Windows x64 | [`casSQL-0.2.8-x86_64.zip`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/casSQL-0.2.8-x86_64.zip) | Pacote portátil, sem instalação (executáveis em `bin\`) |
| macOS (Intel + Apple Silicon) | [`casSQL-0.2.8-universal.dmg`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/casSQL-0.2.8-universal.dmg) | `casSQL Setup.app`, `cas Management Studio.app` e os binários |
| macOS (Intel + Apple Silicon) | [`casSQL-0.2.8-universal.pkg`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/casSQL-0.2.8-universal.pkg) | Instalador nativo da Apple (instala em `/usr/local/bin`) |
| Debian / Ubuntu | [`cassql_0.2.8_amd64.deb`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/cassql_0.2.8_amd64.deb) | Pacote `.deb` com unit systemd e usuário `cassql` |
| Fedora / RHEL / openSUSE | [`cassql-0.2.8-1.x86_64.rpm`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/cassql-0.2.8-1.x86_64.rpm) | Pacote `.rpm` com unit systemd e usuário `cassql` |
| Linux x86-64 (glibc 2.39 ou mais nova) | [`cassql-0.2.8-amd64-linux.tar.gz`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/cassql-0.2.8-amd64-linux.tar.gz) | Pacote portátil (pasta `cassql-0.2.8-amd64`) |
| Windows x64 | [`casStudio-0.2.8-x86_64-setup.exe`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/casStudio-0.2.8-x86_64-setup.exe) | Só o casStudio |
| macOS (Intel + Apple Silicon) | [`casStudio-0.2.8-universal.dmg`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/casStudio-0.2.8-universal.dmg) | Só o casStudio |
| Debian / Ubuntu | [`casstudio_0.2.8_amd64.deb`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/casstudio_0.2.8_amd64.deb) | Só o casStudio |
| Fedora / RHEL / openSUSE | [`casstudio-0.2.8-1.x86_64.rpm`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/casstudio-0.2.8-1.x86_64.rpm) | Só o casStudio |

Os binários Linux da `0.2.8` (`.deb`, `.rpm` e `.tar.gz`) exigem glibc 2.39 ou mais nova, como no Ubuntu 24.04. Os pacotes macOS da `0.2.8` não são assinados nem notarizados (veja [macOS](#macos)). O auxiliar do Microsoft Entra não vem nos pacotes (veja [Microsoft Entra (experimental)](#microsoft-entra-experimental)).

Pacotes das versões anteriores: [Releases](https://github.com/cas1260/casSQL/releases).

Os pacotes portáveis trazem `cassql`, `cassql-cli`, `cassql-installer`, `casstudio`, `LICENSE`, `config.example.json` e este README (como `README-casSQL.md`).

**Verificar a integridade.** Toda release traz um `.sha256` por arquivo e o consolidado [`SHA256SUMS.txt`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/SHA256SUMS.txt):

```bash
sha256sum -c SHA256SUMS.txt --ignore-missing                # Linux
shasum -a 256 -c casSQL-0.2.8-universal.dmg.sha256          # macOS
```

```powershell
# Windows: compare com o conteúdo do .sha256
(Get-FileHash .\casSQL-0.2.8-x86_64-setup.exe -Algorithm SHA256).Hash
Get-Content .\casSQL-0.2.8-x86_64-setup.exe.sha256
```

---

## Instalação

O instalador exige uma senha do `sa` com **no mínimo 12 caracteres**, com maiúscula, minúscula, dígito e símbolo. Enquanto a senha do `sa` não for definida, o servidor só aceita escutar em `127.0.0.1`.

### Windows

1. Baixe e execute `casSQL-<versão>-x86_64-setup.exe`.
2. Escolha o tipo de instalação:
   - **Completa:** servidor, serviço do Windows, casStudio e ferramentas.
   - **Somente ferramentas:** casStudio e linha de comando (para conectar em outro servidor).
   - **Personalizada.**
3. Defina a senha do `sa`, a porta, o endereço de escuta e as pastas de dados e logs.
4. Ao final, o instalador grava a senha, registra o serviço `casSQL` (via [WinSW](https://github.com/winsw/winsw)) e inicia o servidor.

Pasta padrão: `C:\Program Files\casSQL`. A desinstalação para e remove o serviço, mas **preserva a pasta de dados**.

Instalação silenciosa:

```bat
casSQL-0.2.8-x86_64-setup.exe /VERYSILENT /SAPASSWORD="SuaSenhaForte!2026"
casSQL-0.2.8-x86_64-setup.exe /VERYSILENT /GENERATEPASSWORD
casSQL-0.2.8-x86_64-setup.exe /VERYSILENT /SAPASSWORD="..." /PORT=1433 /LISTEN=127.0.0.1 ^
    /DATADIR="D:\casSQL\data" /LOGDIR="D:\casSQL\logs"

rem Aceitar também "localhost" nos drivers do Windows (só a partir da 0.2.2; veja "localhost no Windows"):
casSQL-0.2.8-x86_64-setup.exe /VERYSILENT /SAPASSWORD="..." /MERGETASKS="localips"

rem Somente casStudio e ferramentas, sem serviço:
casSQL-0.2.8-x86_64-setup.exe /VERYSILENT /TYPE=tools
```

Com `/GENERATEPASSWORD` em modo silencioso, a senha gerada fica em `<destino>\sa-password.txt`. **Guarde-a e apague o arquivo.**

Em modo silencioso, `/LANG=english` ou `/LANG=brazilianportuguese` define o idioma do instalador e do casStudio.

> **Serviço sem wrapper.** Desde a `v0.1.1`, o `cassql.exe` implementa o protocolo de serviço do Windows: `sc.exe create` e `sc.exe start` funcionam direto, sem WinSW. Com o `cassql.exe` da `v0.1.0` isso falha com o erro 1053. `cassql-cli service-config --os windows` imprime os comandos `sc.exe` prontos; o passo a passo está em [`docs/OPERACAO_E_RESTORE.md`](docs/OPERACAO_E_RESTORE.md). O instalador continua usando o WinSW.

### macOS

**Opção A, `.dmg`:** abra `casSQL-<versão>-universal.dmg`, execute `casSQL Setup.app` (assistente de instalação) e arraste `cas Management Studio.app` para `/Applications`.

**Opção B, `.pkg`:**

```bash
sudo installer -pkg casSQL-0.2.8-universal.pkg -target /
sudo cassql-installer install --generate-password --system-wide
```

O instalador grava o `plist` do launchd e imprime os comandos `launchctl` para você revisar e executar.

> Builds sem assinatura Apple são bloqueados pelo Gatekeeper na primeira abertura. Use **botão direito → Abrir**, ou `xattr -dr com.apple.quarantine "/Applications/cas Management Studio.app"`.

### Linux

```bash
# Debian / Ubuntu
sudo apt install ./cassql_0.2.8_amd64.deb
# Fedora / RHEL / openSUSE
sudo dnf install ./cassql-0.2.8-1.x86_64.rpm
# Quem tem o RPM da 0.2.2: o comando acima falha; use o comando de atualização que está no CHANGELOG.md.

sudo cassql-installer install --generate-password   # ou --sa-password '<senha>'
sudo systemctl enable --now cassql.service
```

O pacote instala os binários em `/usr/bin`, a unit em `/lib/systemd/system/cassql.service`, cria o usuário `cassql` e as pastas `/var/lib/cassql` e `/var/log/cassql` (permissão `0750`). O serviço **não** inicia sozinho: a senha do `sa` precisa ser definida antes.

Interface gráfica do instalador: `cassql-installer gui`.

### Só o casStudio

Desde a `0.2.5`, toda versão tem também um instalador só do cas Management Studio, para conectar a um servidor em outra máquina. Não instala servidor nem serviço e não pede senha.

| Sistema | Arquivo |
| :--- | :--- |
| Windows x64 | `casStudio-<versão>-x86_64-setup.exe` (pode ser instalado só para o usuário atual, sem administrador) |
| macOS | `casStudio-<versão>-universal.dmg` (arraste para `/Applications`) |
| Debian / Ubuntu | `casstudio_<versão>_amd64.deb` |
| Fedora / RHEL / openSUSE | `casstudio-<versão>-1.x86_64.rpm` |

O instalador completo já traz o casStudio como opção: não é preciso instalar os dois.

### Idioma do casStudio

No Windows, vale o idioma escolhido ao abrir o instalador, no completo e no só do casStudio. Os pacotes do macOS e do Linux não perguntam o idioma e abrem em português. Para mudar em qualquer sistema, grave `en` ou `pt-BR` no arquivo `language.txt` da sua pasta de configuração e abra o casStudio de novo:

| Sistema | Arquivo |
| :--- | :--- |
| Windows | `%APPDATA%\casStudio\language.txt` |
| macOS | `~/Library/Application Support/casStudio/language.txt` |
| Linux | `~/.config/casstudio/language.txt` |

Esse arquivo vale mais que a escolha do instalador, e a variável `CASSTUDIO_LANG` vale mais que os dois. O idioma muda só a interface: o servidor continua com `us_english`, e parte das mensagens próprias dele segue em português.

### Pacote portável

Sem instalação e sem serviço: descompacte e rode, como no [Início rápido](#início-rápido). A pasta de dados é a que você indicar em `--data-dir`.

### Docker

Imagem pronta para Intel/AMD de 64 bits: [`webfinan/cassql`](https://hub.docker.com/r/webfinan/cassql). Contém só o motor (`cassql`) e a linha de comando (`cassql-cli`); o casStudio é instalado à parte.

**Com Docker Compose:** baixe o [`docker-compose.yml`](docker-compose.yml), crie ao lado dele um arquivo `.env` com a senha do `sa` entre aspas simples e suba:

```bash
# .env
CASSQL_SA_PASSWORD='UmaSenhaForteSua'
```

```bash
docker compose up -d
docker compose logs -f cassql
```

**Só com a linha de comando:**

```bash
docker run -d --name cassql --restart unless-stopped \
  -p 127.0.0.1:1433:1433 -e CASSQL_SA_PASSWORD='UmaSenhaForteSua' \
  -v cassql_data:/var/lib/cassql webfinan/cassql:0.2.8
```

Conecte em `127.0.0.1,1433` com o login `sa`. Sem a senha, o contêiner recusa iniciar. A variável só vale na primeira vez; depois, troque com `ALTER LOGIN sa WITH PASSWORD = '...'`.

**Comandos do dia a dia:**

| Para | Comando |
| :--- | :--- |
| Baixar a imagem | `docker pull webfinan/cassql:0.2.8` |
| Ver se está no ar e saudável | `docker ps --filter name=cassql` |
| Ver o log | `docker logs --tail 50 cassql` |
| Parar | `docker stop cassql` |
| Iniciar de novo | `docker start cassql` |
| Remover o contêiner (os dados ficam no volume) | `docker rm -f cassql` |

- **Porta ocupada:** ponha `CASSQL_PORT=14330` no `.env` e conecte em `127.0.0.1,14330`.
- **Atualizar:** faça um backup, troque a versão no `docker-compose.yml` e rode `docker compose up -d`. Os dados ficam no volume `cassql_data`. **`docker compose down -v` apaga os dados.**
- **Backup para fora do contêiner:** `BACKUP DATABASE loja TO DISK = '/var/lib/cassql/loja.bak'` e depois `docker cp cassql:/var/lib/cassql/loja.bak .`

**Abrir para a rede ou para a internet.** Ligue o TLS antes, senão a senha e os dados passam sem cifra. Ponha o certificado e a chave em `certs/`, legíveis pelo usuário do contêiner (no Linux, `sudo chown -R 999:999 certs`), e crie um `docker-compose.override.yml`:

```yaml
services:
  cassql:
    command: ["--data-dir", "/var/lib/cassql", "--log-dir", "/var/log/cassql", "--listen", "0.0.0.0", "--port", "1433", "--tls-cert", "/tls/server.crt.pem", "--tls-key", "/tls/server.key.pem"]
    volumes:
      - ./certs:/tls:ro
```

Depois ponha `CASSQL_BIND=0.0.0.0` no `.env` e rode `docker compose up -d`. Libere a porta no firewall só para os endereços que precisam dela: o Docker publica portas sem passar pelas regras do `ufw`.

**Gerar a imagem a partir do código:** `docker build -t webfinan/cassql:0.2.8 .`

Detalhes do instalador: [`install/README.md`](install/README.md). Operação completa: [`docs/OPERACAO_E_RESTORE.md`](docs/OPERACAO_E_RESTORE.md).

---

## Como usar

### O servidor

```bash
export CASSQL_SA_PASSWORD='MinhaSenhaForte!2026'
export RUST_LOG=info
cassql --data-dir ./data --log-dir ./logs
```

```powershell
$env:CASSQL_SA_PASSWORD = "MinhaSenhaForte!2026"
$env:RUST_LOG = "info"
.\cassql.exe --data-dir .\data --log-dir .\logs
```

| Opção | Padrão | Descrição |
| :--- | :--- | :--- |
| `--config <arquivo.json>` | — | Carrega a configuração de um JSON. Modelo: [`config.example.json`](config.example.json). |
| `--data-dir <pasta>` | `./data` | Catálogo, páginas, WAL e arquivos de segurança. |
| `--log-dir <pasta>` | `./logs` | Logs; o servidor grava `<log_dir>/cassql.log`. |
| `--listen <ip>` | `127.0.0.1` | Interface de rede. |
| `--listen-local-ips` | desligado | Aceita `localhost` nos drivers do Windows. Desde a `0.2.2`. Veja [localhost no Windows](#localhost-no-windows). |
| `--port <n>` | `1433` | Porta MS-TDS. |
| `--max-connections <n>` | `100` | Conexões simultâneas. |
| `--tls-cert <pem>` / `--tls-key <pem>` | — | Ativa TLS (MS-TDS 7.4 e TDS 8.0 Strict). Obrigatório para a autenticação do Windows. |
| `--sa-password <senha>` | — | Redefine a senha do `sa` **a cada partida**. |
| `--no-auth` | desligado | Desativa a autenticação. **Somente para testes locais isolados.** |

**A variável `CASSQL_SA_PASSWORD` só vale na primeira inicialização de uma pasta de dados.** Numa pasta que já existe ela não troca a senha: use `ALTER LOGIN sa WITH PASSWORD = '...'`.

No Windows, a partir do código-fonte, `.\run.ps1` compila e inicia o servidor (exige `CASSQL_SA_PASSWORD`).

### cas Management Studio

```bash
casstudio                                  # abre a janela de conexão
casstudio -S 127.0.0.1,1433 -U sa -d master
casstudio consulta1.sql consulta2.sql      # abre arquivos no editor
```

A interface é servida em `127.0.0.1` e abre em modo aplicativo no navegador Chromium do sistema (Edge, Chrome, Chromium ou Brave). Senhas salvas são cifradas com AES-256-GCM. A janela de conexão oferece **Autenticação do SQL Server** e, no Windows, **Autenticação do Windows**; os seis modos do Microsoft Entra ficam desabilitados até o ambiente ser configurado (veja [Microsoft Entra (experimental)](#microsoft-entra-experimental)). Com o banco em branco, a sessão abre no banco padrão do logon. Detalhes: [`casStudio/README.md`](casStudio/README.md).

### `cassql-cli`

```bash
export CASSQL_PASSWORD='MinhaSenhaForte!2026'

cassql-cli query --host 127.0.0.1 --user sa --database master \
  --sql "SELECT @@VERSION AS versao, DB_NAME() AS banco"

cassql-cli query --host 127.0.0.1 --user sa --file ./meu_script.sql

# TDS 8.0 Strict TLS com validação do certificado
cassql-cli query --host 127.0.0.1 --user sa --tls --ca-cert ./certs/ca.pem --sql "SELECT 1"
```

| Subcomando | Função |
| :--- | :--- |
| `query` | Executa T-SQL num servidor via MS-TDS 7.4 / 8.0. |
| `backup` | Backup offline de um banco casSQL para `.bak` (`--compress`, `--key` para AES-256-GCM). |
| `restore` | Restaura um `.bak` **do casSQL** numa pasta de dados (`--replace`, `--norecovery`, `--file`). |
| `inspect-backup` / `header-only` / `file-list` / `verify-backup` | Inspeção de arquivos `.bak` do casSQL e, desde a `v0.1.1`, do Microsoft SQL Server. |
| `checkdb` | `DBCC CHECKDB` offline sobre uma pasta de dados. |
| `service-config` | Gera unit systemd, plist launchd ou os comandos `sc.exe` do serviço Windows (e o XML opcional do WinSW). |

Use `cassql-cli <subcomando> --help` para ver todas as opções.

### Outros clientes

No SSMS, DBeaver ou Azure Data Studio, use servidor `127.0.0.1,1433`, autenticação SQL Server e o login `sa`. A autenticação do Windows só foi validada com o casStudio: SSMS e drivers com `Integrated Security` ainda não foram testados.

### localhost no Windows

Com `localhost`, `(local)` ou `.`, os drivers nativos do Windows (ODBC, SqlClient, `sqlcmd`, SMO) procuram o servidor nos IPs de rede da máquina, e não em `127.0.0.1`. Por isso a conexão falha na instalação padrão. **Use `127.0.0.1,1433`**, que não abre nada na rede.

Se a aplicação só aceita `localhost`, a `0.2.2` (a `0.2.1` não tem a opção) permite resolver: ligue `--listen-local-ips` (ou `"listen_local_ips": true` no arquivo passado em `--config`, ou a opção do instalador). O servidor abre a mesma porta nos IPs da máquina e fecha, antes do logon, toda conexão que venha de outro computador.

- Vale só no Windows, no servidor comum e com `listen_addr` em loopback. Não vale com `--no-auth` nem enquanto o `sa` usar a senha padrão.
- Abre só em IPv4 de faixa privada e em rede que o Windows classifica como Privada ou de Domínio.
- **Outros computadores dessas redes veem a porta aberta.** Ao trocar de rede, ela pode levar cerca de 1 minuto para fechar. Um Wi-Fi público marcado como Privado no Windows também conta.
- Um programa da própria máquina que repasse conexões de fora (proxy, túnel, roteador de sub-rede) passa pela recusa, porque a conexão sai daqui. O logon continua exigido.
- Só com o Tailscale ligado, sem outra rede, `localhost` continua falhando: use `127.0.0.1,1433`.
- Não é preciso liberar a porta no Firewall do Windows.

**Numa instalação que já existe**, a atualização não oferece a opção, e o serviço não lê o `config.json`. Como administrador:

1. Abra `bin\cassql-service.xml` na pasta de instalação (por padrão, `C:\Program Files\casSQL\bin\cassql-service.xml`).
2. Acrescente ` --listen-local-ips` no fim da linha `<arguments>`, antes de `</arguments>`.
3. Reinicie o serviço: `Restart-Service casSQL` no PowerShell.

Para desligar, retire o argumento e reinicie. O `cassql.log` diz em que IP a porta abriu ou por que não abriu.

---

### Cluster Raft experimental

O padrão continua `standalone`. Para um cluster novo, use `cassql --bootstrap-raft --config <arquivo.json>` em cada nó na primeira partida. Nas seguintes, omita `--bootstrap-raft`. Use diretórios `data_dir` **novos, vazios e distintos**, `log_dir` fora da pasta de dados e a mesma versão do casSQL. Configure em todos os nós a mesma senha forte de bootstrap em `CASSQL_SA_PASSWORD` e o mesmo segredo aleatório de pelo menos 32 bytes em `cluster.secret_file` ou `CASSQL_CLUSTER_SECRET`. Prefira um arquivo protegido pelas permissões do sistema. `--no-auth` e `--sa-password` são recusados no cluster. A maioria dos nós votantes precisa estar ativa.

**Antes de atualizar da 0.2.6:** faça backup das pastas de dados com os nós parados. Atualize todos os nós. O cluster continua aceitando os comandos da 0.2.6 até você executar, na porta `rw`, com `CONTROL SERVER` e fora de transação:

```sql
EXEC cassql_enable_raft_v4;
```

Só então o T-SQL ampliado, descrito abaixo, fica disponível. A ativação exige todos os nós na 0.2.7, inclusive os nós em macOS. **Depois disso, voltar à 0.2.6 exige restaurar o backup de todos os nós.** Um cluster novo ou convertido pela 0.2.7 já começa assim.

Exemplo do bloco `cluster` do nó 1 em laboratório local (`listen_addr: "127.0.0.1"`, `port: 17601`):

```json
{
  "mode": "raft",
  "node_id": 1,
  "raft_listen": "127.0.0.1:17600",
  "peers": [
    { "id": 1, "raft_addr": "127.0.0.1:17600", "tds_addr": "127.0.0.1:17601" },
    { "id": 2, "raft_addr": "127.0.0.1:17603", "tds_addr": "127.0.0.1:17604" },
    { "id": 3, "raft_addr": "127.0.0.1:17606", "tds_addr": "127.0.0.1:17607" }
  ],
  "gateway_rw_listen": "127.0.0.1:17609",
  "gateway_ro_listen": "127.0.0.1:17610"
}
```

Nos demais nós, ajuste `node_id`, `raft_listen` e a porta TDS local. Mantenha a lista completa e idêntica. Reserve também `tds_addr + 1` de cada nó para TDS somente leitura. Os anúncios devem ser IPs concretos com portas distintas. Omita os listeners do gateway onde não forem necessários; para tolerar a queda do host do gateway, configure outro endpoint e permita reconexão do cliente. Um gateway fora de loopback exige ao menos um backend TDS anunciado fora de loopback. Se houver um backend anunciado fora de loopback, todos os nós exigem `--tls-cert` e `--tls-key`. O gateway não termina TLS; os certificados dos backends devem ser válidos para o nome que o cliente usa.

- **`rw`:** o gateway usa o líder conhecido. A gravação só é confirmada depois do quórum e da aplicação local. Depois de failover, reconecte. Erro 40511 indica resultado indeterminado; confira o estado antes de reenviar. Cancelar no cliente não cancela uma proposta já enviada.
- **`ro`:** distribui novas conexões entre seguidores, com fallback para a porta somente leitura do líder. A conexão permanece somente leitura após promoção; operações de escrita retornam 3906.
- **Leitura:** roda no nó depois de confirmar quórum e esperar a aplicação local, sem gravar a consulta no log Raft. Sem essa confirmação, retorna 976 sem dados. `NOLOCK`, `READUNCOMMITTED` e `READCOMMITTED` leem dados confirmados de outras sessões. Em uma transação, a sessão também vê suas próprias alterações. Uma consulta em duas tabelas pode refletir confirmações diferentes. Uma consulta na porta `rw` de um seguidor retorna 976. A porta `ro` aceita junções, agrupamento, `TOP`, CTEs, funções de janela, views de sistema, lotes só de leitura e opções `SET` de sessão.
- **Routing TDS opcional:** para clientes compatíveis com `ENVCHANGE` tipo 20, configure `cluster.routing` com `rw_listen` e/ou `ro_listen`, `ca_file` e `server_names` (`ID do nó` → `nome TLS`). Use `--tls-cert` e `--tls-key`; os nomes anunciados devem resolver para o IP do endpoint direto e constar no certificado. Reserve portas diferentes das entradas TCP e dos endpoints diretos. O cliente abre uma segunda conexão, com TLS e logon próprios. O `rw` aponta para o líder; o `ro` prefere seguidores e, se necessário, usa a porta somente leitura do líder. Para clientes sem suporte, use `gateway_rw_listen` ou `gateway_ro_listen`. Consulte os [modos verificados](docs/MATRIZ_COMPATIBILIDADE.md#54-protocolo-ms-tds-7480-tls-e-drivers-externos).
- **Sharding experimental:** `cluster.sharding` configura grupos Raft separados, com comunicação interna mTLS e entrada SQL no líder coordenador. O recorte usa chave primária `INT`, `SELECT` por igualdade e `INSERT ... VALUES` por chave; `BEGIN`, `COMMIT` e `ROLLBACK` abrangem inserções em grupos diferentes, sem expor confirmações parciais. Com sharding, o T-SQL ampliado e o grupo de disponibilidade não estão disponíveis.
- **Bancos de usuário:** conecte diretamente no banco ou use o banco padrão do login. `USE`, `CREATE DATABASE`, `DROP DATABASE` e parte de `ALTER DATABASE` são aceitos. As opções de alteração são `ONLINE`, `OFFLINE`, `READ_ONLY`, `READ_WRITE`, `RECOVERY` e `COMPATIBILITY_LEVEL`. A permissão por banco é reavaliada a cada comando, inclusive em conexões e comandos preparados já abertos.
- **Tabelas e índices:** em tabelas `dbo`, use inteiros, `bit`, `char`, `varchar`, `nchar`, `nvarchar`, `decimal`, `numeric`, `money`, `smallmoney`, `real`, `float`, `binary`, `varbinary`, tipos de data e hora e `uniqueidentifier`. São aceitos `PRIMARY KEY`, `UNIQUE`, `FOREIGN KEY`, `CHECK`, `DEFAULT`, `IDENTITY` e `SCOPE_IDENTITY()`. Use `CREATE TABLE`, `DROP TABLE`, `ALTER TABLE` para as operações de coluna e restrição aceitas, `CREATE INDEX` e `DROP INDEX`. A chave estrangeira exige `NO ACTION`, tabelas distintas e colunas de tipos iguais de inteiro ou `uniqueidentifier`. Índices aceitam `INCLUDE` e `DESC`, mas não filtro nem `ALTER INDEX`.
- **T-SQL na porta `rw`:** o líder executa o comando e envia aos outros nós as linhas alteradas. São aceitos procedures, views, funções, gatilhos, `MERGE`, `OUTPUT`, gravação com `SELECT` e junção, cursores, tabelas temporárias, `TRY`/`CATCH` e lotes com várias gravações. O corpo de uma procedure, função ou gatilho roda só no líder. O `INSERT` simples em autocommit ficou cerca de 2% mais lento que na `0.2.6` (três nós no mesmo PC com Windows, 2.000 gravações por versão).
- **Continua recusado com 40510:**
  - `CREATE`, `ALTER` e `DROP` permanentes dentro de transação, gatilho, procedure ou `EXECUTE AS`, ou com `IMPLICIT_TRANSACTIONS ON`;
  - `SELECT INTO` em tabela permanente: use `CREATE TABLE` e `INSERT ... SELECT`, ou uma tabela `#temporária`;
  - coluna calculada em tabela permanente;
  - nova coluna `IDENTITY`, ou com `DEFAULT NEWID()` que preencheria linhas existentes, em tabela com dados;
  - `BACKUP`, `RESTORE`, `sp_rename`, propriedades estendidas, Repositório de Consultas e a maioria dos comandos `DBCC`.
- **Limites de tamanho:** até 32 MiB de alterações por transação; divida as maiores. Um `UPDATE` ou `DELETE` sozinho, fora de transação, pode passar desse valor quando o resultado não depende da ordem das linhas. O texto de uma definição vai até 64 KiB, cada linha serializada até 1 MiB, e cada chave de índice até 1.700 bytes. `CREATE ASSEMBLY` e `ALTER ASSEMBLY` têm limite próprio.
- **Transações:** `BEGIN`, `SAVE`, `ROLLBACK` (total ou para savepoint) e `COMMIT` em SQL Batch ou TDS Transaction Manager. Envie em `ALL_HEADERS` o descritor recebido no `ENVCHANGE` de início; ele fica vinculado à conexão. Um conflito de escrita espera a trava, conforme `SET LOCK_TIMEOUT`, e um impasse retorna 1205. A transação não migra de líder: a troca desfaz o trabalho não confirmado, e a continuação falha com 40512. `SET IMPLICIT_TRANSACTIONS ON`, usado pelo `setAutoCommit(false)` do JDBC, é aceito na porta `rw`. Um valor de `IDENTITY` ou sequência lido antes do `COMMIT` pode se repetir depois de uma troca de líder; o de uma linha confirmada, não. MARS e DTC ficam indisponíveis. A porta `ro` não abre transações e retorna 3906.
- **RPC parametrizado e preparados:** na porta `rw`, chame procedures pelo nome, com parâmetros de saída, e use `sp_executesql` e comandos preparados com as regras do servidor comum. **O restante deste item vale para a porta `ro`.** `sp_executesql` (ID 10 ou nome `sp_executesql` / `sys.sp_executesql`) aceita consultas do subconjunto. SQL (`@stmt` ou `@statement`) e declaração não vazia (`@params`) são os dois primeiros argumentos, em `nvarchar` não nulo. Até 2.098 argumentos escalares seguem em ordem posicional antes dos nomeados. Os valores são vinculados por tipo, sem interpolação; `NULL` precisa de tipo compatível. `sp_prepare`, `sp_execute`, `sp_prepexec` e `sp_unprepare` são aceitos, com até **64 handles ativos por conexão**. Só `@handle` pode ser de saída em `sp_prepare`/`sp_prepexec`; TVP e outros parâmetros de saída não são suportados. Nas duas portas, o reset invalida todos os handles sem reutilizar seus IDs: `RESETCONNECTION` desfaz a transação, enquanto `RESETCONNECTIONSKIPTRAN` preserva a transação e o descritor válidos. Handle ausente ou obsoleto retorna 8179.
  - **Tipos:** `bit`, `tinyint`, `smallint`, `int` (`integer`), `bigint`, `uniqueidentifier`, `real` e `float`/`float(53)`; valores de ponto flutuante devem ser finitos. `decimal` (`dec`) e `numeric` aceitam precisão 1–38 e escala 0–precisão (padrões 18 e 0), com a mesma escala no fio e na declaração; o valor deve caber em ambas as precisões. `datetime2` e `datetimeoffset` aceitam escala 0–7 (padrão 7), igual no fio e na declaração, e datas de 0001 a 9999. Para `datetimeoffset`, o deslocamento deve ser em minutos inteiros até ±14h, com horário UTC e local dentro da faixa.
  - **Texto:** `varchar(1–8000|max)` e `nvarchar(1–4000|max)` exigem tamanho explícito; o valor deve caber nos limites do fio e da declaração. `varchar` usa CP1252 e só aceita os bytes de collation `09 04 D0 00 34` no TDS. `nvarchar` exige UTF-16LE válido, mede o tamanho em unidades UTF-16 e não restringe os bytes de collation.
  - **Limites e respostas:** na porta `ro`, o listener encerra a conexão se a remontagem de uma mensagem autenticada exceder **132 KiB agregados**, incluindo cabeçalhos e argumentos, antes do processamento de RPC e sem erro SQL 40510. Dentro desse teto, `ALL_HEADERS` tem limite de 4 KiB, e o SQL e `@params` têm limite individual de 64 KiB decodificados. RPC fora do contrato retorna 40510; `INSERT` em `ro` retorna 3906. O erro 976 indica recusa pelo nó antes de anexar a proposta; 40511 indica resultado indeterminado e não autoriza reenvio automático.
  - **Tokens de conclusão:** no sucesso, quando há resultado ou contagem de linhas, `DONEINPROC` informa a contagem com `DONE_MORE | DONE_COUNT`. Seguem `RETURNSTATUS = 0`, o handle de saída quando aplicável e `DONEPROC` final. Erros retornam `ERROR` e `DONEPROC` com `DONE_ERROR`, sem `RETURNSTATUS`; quando o RPC já passou da decodificação, há também `DONEINPROC` com `DONE_MORE | DONE_ERROR`. Durante transação ativa, os tokens `DONE` carregam `DONE_INXACT`.
- **Segurança replicada:** criação, alteração e remoção admitidas de logins SQL, usuários e papéis, mais `GRANT`, `DENY` e `REVOKE`, em SQL Batch fora de transação explícita. Novos comandos com `WITH GRANT OPTION` ou `REVOKE ... CASCADE` são recusados com 40510. LOGIN7 aceita apenas logins SQL autorizados no banco solicitado, sem troca de senha no logon, política de bloqueio/expiração ativa ou provedor externo. A negação de `CONNECT` também vale para conexões que dependem de `guest`. Credenciais de DDL trafegam no log Raft cifrado e ficam fora dos diagnósticos SQL.
- **Agent Raft:** use `EXEC msdb.dbo.sp_*` com argumentos nomeados para criar/alterar jobs, passos e agendas UTC, disparar e consultar histórico. Exige `sysadmin`; cada passo revalida o proprietário pelo nome e ID de principal. `sp_start_job` confirma o registro do disparo; consulte `sp_help_jobhistory` para saber se terminou. Cada passo é um só `SELECT`, `INSERT`, `UPDATE` ou `DELETE` do subconjunto em `master`, sem `EXEC`, retry ou outros subsistemas. O passo não grava em tabela com gatilho ou Ledger, nem usa tabela `#temporária` (40510). `sp_add_jobserver` também retorna 40510: retire essa linha dos scripts gerados pelo SSMS, porque o job roda sem ela. Com o T-SQL ampliado ativo, a gravação e o avanço do trabalho são confirmados juntos, e o passo falha se esperar uma trava por mais de 5 segundos. Use `@on_success_action = 3` para seguir ao próximo passo. Só o líder agenda; o progresso confirmado fica em `msdb_agent.json`, de modo que o novo líder não repete um passo confirmado.
- **Painel Always On:** no casStudio, conecte com `VIEW SERVER STATE` e abra o painel no Pesquisador de Objetos. As views `sys.availability_*` e `sys.dm_hadr_*` mostram os nós, o líder e o atraso conhecido. O painel também cria e exclui o [grupo de disponibilidade](#grupo-de-disponibilidade), adere nós e faz failover; essas ações exigem `CONTROL SERVER`. Se o cluster avisar que um nó voltou vazio com o mesmo ID, siga [Repor um nó perdido](#repor-um-nó-perdido). Não reinicie um votante com a pasta vazia e o ID antigo.
- **Snapshots e compactação:** cada nó sem sharding cria sua primeira imagem de recuperação logo depois de entrar no grupo. Até ela ser gravada, uma queda pode impedir a reabertura do nó. A captura é adiada com transações abertas e pede espaço livre de cerca de duas vezes o tamanho dos dados. Depois da primeira imagem, a política tenta capturar após 1.024 entradas desde o último snapshot e reage ao volume do log. No limite de 4 GiB de log não compactado, novos lotes avulsos podem ser recusados.
  - **Instalação no seguidor:** a transferência autenticada aceita imagens acima de 1 GiB, em blocos de 256 KiB. A cópia interrompida pode ser retomada para a mesma imagem e o mesmo remetente. O seguidor confere o espaço antes de receber e verifica a imagem inteira por SHA-256 antes de instalar. Com um nó antigo, só uma imagem de formato compatível pode ser enviada, até 1 GiB e sem retomada. Após a instalação, reconecte e refaça sessões, transações e comandos preparados.
  - **Limpeza automática e auditoria:** instalar uma imagem, ou voltar de uma queda com gravação nova, cria outra pasta `engine-<uuid>`. O nó remove sozinho as que não usa mais, sem limite de quantidade. Ele preserva a pasta ativa, a que serve de prova de recuperação e qualquer pasta com arquivo desconhecido, e registra o motivo no log.
    - A auditoria e os arquivos de segurança de cada pasta removida ficam em `<data_dir>/retired-audit-<uuid>`. **Essas pastas podem conter hashes de senha:** restrinja o acesso e inclua-as na sua política de retenção.
    - A auditoria original está em `<data_dir>/security_audit.log`, e a da pasta ativa em `<data_dir>/engine-<uuid>/security_audit.log`.
- **Persistência e reabertura:** o log Raft é cifrado. Após encerramento limpo, o mesmo membro pode reabrir seu diretório com a mesma identidade, endereços iniciais e segredo Raft. A senha persistida é preservada; `CASSQL_SA_PASSWORD` só é necessária no bootstrap. O selo de encerramento exige leitura integral dos arquivos do motor e do Raft no desligamento e na reabertura. A abertura invalida o selo antes de iniciar. Após queda com disco preservado, a recuperação exige snapshot local publicado e log confirmado íntegro; o nó recompõe o estado numa geração separada e só libera TDS após a barreira de quórum. Marcador inválido, lacuna no sufixo ou falta de snapshot impedem esse caminho. Versões sem suporte a snapshots não reabrem um nó que já publicou um. Não remova o marcador `cluster-v1` nem abra a pasta do cluster em modo standalone.
  - **Perda de disco:** a reposição opcional exige identidade nova, TLS mútuo por nó e autorização do quórum. O candidato inicia com `replacement_learner: true`, sem `--bootstrap-raft`. Só atende TDS depois de aplicar a promoção e confirmar quórum. Em caso de resposta pendente, repetir o mesmo pedido. Veja [Repor um nó perdido](#repor-um-nó-perdido).
  - **Parada planejada:** o nó espera até 5 segundos pelas transações abertas nele e depois desfaz as que sobrarem; a sessão delas recebe 40512. A drenagem leva até 10 segundos, com a replicação ativa. Você pode pedir a parada de todos os nós ao mesmo tempo. O último normalmente fica sem a maioria: se não houver transação nem gravação pendente nele, ele começa a parar em 5 a 10 segundos, sem o selo de encerramento limpo, e se recupera quando for religado com a maioria. Se houver, o pedido é recusado e o nó continua no ar. No serviço nativo do Windows, o SCM já aceitou o `STOP`; nesse último caso, o serviço encerra com erro. Em um cluster ainda no formato da 0.2.6, o último nó continua recusando a parada sem a maioria; conclua as transações abertas no líder antes de parar um seguidor por esse meio.

#### Grupo de disponibilidade

O cluster já copia todos os bancos para todos os nós e elege outro líder sozinho. O grupo acrescenta nomes, ouvinte, regra de leitura e failover manual. Exige o T-SQL ampliado ativo e `CONTROL SERVER`, e não funciona com `cluster.sharding`. No casStudio, use o painel Always On; por T-SQL, na primária:

```sql
CREATE AVAILABILITY GROUP vendas WITH (CLUSTER_TYPE = EXTERNAL)
FOR REPLICA ON
  N'no1' WITH (ENDPOINT_URL = N'TCP://192.0.2.11:17600', AVAILABILITY_MODE = SYNCHRONOUS_COMMIT, FAILOVER_MODE = AUTOMATIC,
    SECONDARY_ROLE (ALLOW_CONNECTIONS = READ_ONLY, READ_ONLY_ROUTING_URL = N'TCP://no1.example:1434'),
    PRIMARY_ROLE (READ_ONLY_ROUTING_LIST = ((N'no2', N'no3'), N'no1'))),
  N'no2' WITH (ENDPOINT_URL = N'TCP://192.0.2.12:17600', AVAILABILITY_MODE = SYNCHRONOUS_COMMIT, FAILOVER_MODE = AUTOMATIC,
    SECONDARY_ROLE (ALLOW_CONNECTIONS = READ_ONLY, READ_ONLY_ROUTING_URL = N'TCP://no2.example:1434'),
    PRIMARY_ROLE (READ_ONLY_ROUTING_LIST = ((N'no1', N'no3'), N'no2'))),
  N'no3' WITH (ENDPOINT_URL = N'TCP://192.0.2.13:17600', AVAILABILITY_MODE = SYNCHRONOUS_COMMIT, FAILOVER_MODE = AUTOMATIC,
    SECONDARY_ROLE (ALLOW_CONNECTIONS = READ_ONLY, READ_ONLY_ROUTING_URL = N'TCP://no3.example:1434'),
    PRIMARY_ROLE (READ_ONLY_ROUTING_LIST = ((N'no1', N'no2'), N'no3')))
LISTENER N'vendas' (WITH IP ((N'192.0.2.20', N'255.255.255.0')), PORT = 1500);
```

- **Um grupo por cluster**, com todos os nós votantes, no mínimo três, e todos os bancos de usuário. `ENDPOINT_URL` é o `raft_addr` do nó. Só valem `SYNCHRONOUS_COMMIT` e `FAILOVER_MODE = AUTOMATIC` ou `EXTERNAL`.
- **Adesão:** conecte na porta `ro` de cada secundária, que é a do TDS mais um, e execute `ALTER AVAILABILITY GROUP vendas JOIN;`. A porta principal também aceita esse comando e o de failover, mas recusa consultas com 976, e por isso o casStudio não conecta por ela. Não use o ouvinte: ele leva à primária. Sem isso, o nó não aceita failover manual nem entra na rota de leitura. A eleição automática não depende da adesão.
- **Failover manual:** na secundária que deve assumir, execute `ALTER AVAILABILITY GROUP vendas FAILOVER;`. O comando espera as transações abertas; se não terminarem, retorna 1222 e nada muda. O erro 41131 indica que a troca pode ter começado sem confirmação: confira o painel antes de repetir. Cancelar o comando, ou estourar o tempo limite no cliente, não interrompe a troca, e o driver pode descartar a resposta: confira o painel também nesse caso. Os aplicativos precisam reconectar. `FORCE_FAILOVER_ALLOW_DATA_LOSS` não existe: a troca exige a maioria dos nós.
- **Ouvinte:** cada nó abre os IPs do ouvinte que já pertencem à máquina e leva a conexão à primária. O casSQL não cria IP nem DNS; mova o endereço com a ferramenta da sua rede. Fora do loopback, os nós exigem TLS.
- **Leitura:** `ApplicationIntent=ReadOnly` segue a lista da primária, para um banco de usuário informado em uma conexão com TLS. Sem TLS, não há redirecionamento: conecte direto na porta `ro` da secundária. `READ_ONLY_ROUTING_URL` aponta para a porta `ro` do nó, que é a do TDS mais um. O casSQL não confere esse endereço, e o cliente envia o logon para ele: confira-o e exija a validação do certificado no cliente. Secundária com `ALLOW_CONNECTIONS = NO`, que é o padrão, recusa os bancos de usuário com 976; com `READ_ONLY`, recusa com 978 quem não declarar a intenção. A primária só atende leitura declarada se estiver na própria lista e não usar `ALLOW_CONNECTIONS = READ_WRITE`; senão, retorna 979. Mudar essas regras não interrompe um lote em andamento: elas valem a partir do próximo.

#### Repor um nó perdido

Use quando um nó perdeu o disco ou voltou vazio com o mesmo ID. A maioria dos votantes precisa estar ativa, e o líder não pode ser o nó retirado.

1. **Prepare o TLS por nó antes de precisar dele.** Em cada nó, inclua `replacement_transport` no bloco `cluster`, com a CA, o certificado e a chave daquele nó. Em `peers`, liste os nós atuais, inclusive o próprio, e o ID reservado para a reposição, com um certificado diferente para cada um. Caminhos relativos partem da pasta em que o processo foi iniciado; em serviço, use caminhos absolutos. Depois de ligado, a pasta do nó não abre mais sem esse TLS.

```json
"replacement_transport": {
  "ca_file": "raft-ca.pem",
  "cert_file": "node1.pem",
  "key_file": "node1.key",
  "peers": {
    "1": { "server_name": "node1.example", "cert_file": "node1.pem" },
    "2": { "server_name": "node2.example", "cert_file": "node2.pem" },
    "3": { "server_name": "node3.example", "cert_file": "node3.pem" },
    "4": { "server_name": "node4.example", "cert_file": "node4.pem" }
  }
}
```

   Para gerar os certificados no PowerShell, com OpenSSL 3. O nome no certificado precisa ser igual ao `server_name`:

```powershell
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc -days 3650 -subj '/CN=casSQL Raft CA' -addext 'basicConstraints=critical,CA:TRUE' -addext 'keyUsage=critical,keyCertSign,cRLSign' -keyout raft-ca.key -out raft-ca.pem

foreach ($i in 1..4) {
    $n = "node$i"
    openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc -subj "/CN=$n.example" -addext "subjectAltName=DNS:$n.example" -addext 'extendedKeyUsage=serverAuth,clientAuth' -addext 'keyUsage=critical,digitalSignature' -keyout "$n.key" -out "$n.csr"
    openssl x509 -req -in "$n.csr" -CA raft-ca.pem -CAkey raft-ca.key -set_serial $i -copy_extensions copy -days 3650 -out "$n.pem"
}
```

   Guarde `raft-ca.key` fora dos nós. Cada nó recebe a própria chave, a CA e os certificados `.pem` da lista. Neste exemplo, a CA e os certificados valem 3.650 dias.

   **Em um cluster que já existe, ligue o TLS com todos os nós parados.** Um nó com TLS não forma maioria com outro sem TLS, então a troca nó a nó não funciona. Suspenda as gravações, encerre as transações e peça a parada de todos os nós enquanto ainda há maioria. Confirme que todos pararam, altere a configuração de todos e inicie-os sem `--bootstrap-raft`. Se algum recusar a parada, inicie de novo os que já pararam, com a configuração anterior, e repita.

2. Pare o nó perdido e preserve a pasta dele. Não o inicie de novo com o ID antigo.
3. Configure o nó novo com o ID reservado, `"replacement_learner": true`, uma pasta vazia, endereços IP concretos e o mesmo segredo do cluster, em `secret_file` ou `CASSQL_CLUSTER_SECRET`. Reserve também a porta seguinte à do TDS. Em `cluster.peers`, mantenha a lista original, sem o nó novo. Inicie com `cassql --config NO4.json`, sem `--bootstrap-raft`.
4. Pela porta `rw`, com um login que tenha `CONTROL SERVER`, envie o pedido em um lote só, fora de transação. Gere um UUID novo para `request`:

```sql
EXEC cassql_replace_raft_node {"request":"fdb05c9e-37cb-4ab8-bfa6-7fc1b2421d24","retired_id":3,"new_id":4,"raft_addr":"192.0.2.14:17600","tds_addr":"192.0.2.14:1433"}
```

5. Se a resposta for “Resultado pendente”, repita o mesmo pedido, com o mesmo UUID, até receber “Substituição Raft confirmada.” O nó novo passa a votar, e o aviso sai do painel.

**Se algum nó atual já entrou por reposição**, inclua no bloco `cluster` do nó novo a lista dos votantes de agora, com o endereço Raft de cada um. Todos precisam estar em `replacement_transport.peers`:

```json
"replacement_voters": { "1": "192.0.2.11:17600", "2": "192.0.2.12:17600", "4": "192.0.2.14:17600" }
```

Depois da promoção, retire `replacement_voters`.

**Se houver grupo de disponibilidade**, inclua o nó novo com `ADD REPLICA`, retire o antigo com `REMOVE REPLICA` e execute `JOIN` no nó novo. Até ser incluído, ele recusa os bancos de usuário com 976 enquanto for secundária.

**Validade dos certificados.** Certificado vencido impede novas conexões entre os nós. Troque antes do vencimento:

- **Nós originais:** pare todos, troque o certificado e a chave deles, emitidos pela mesma CA, atualize a lista em todos os nós e inicie.
- **Nó que entrou por reposição:** troque o certificado sem mudar o ID, com todos os nós na 0.2.7 e antes do vencimento:
  1. Emita o certificado novo pela mesma CA, com o mesmo nome. Calcule os números do antigo e do novo:

```powershell
$cert = [Security.Cryptography.X509Certificates.X509Certificate2]::new((Resolve-Path .\node4.pem).Path)
[Security.Cryptography.SHA256]::Create().ComputeHash($cert.RawData) -join ','
```

  2. Pela porta `rw`, com `CONTROL SERVER`, envie o pedido em um lote só. Coloque os 32 números do certificado antigo em `old_leaf`, os do novo em `new_leaf`, e gere um UUID para `request`:

```sql
EXEC cassql_rotate_raft_leaf {"request":"0c6f0f0e-1f0b-4f0e-9d5a-6a3f4f4f2b10","node_id":4,"old_leaf":[...],"new_leaf":[...],"finalize":false}
```

  3. Pare esse nó, troque o certificado e a chave dele, também na lista `peers`, e inicie.
  4. Envie o mesmo pedido, com o mesmo UUID e `"finalize":true`. O certificado antigo deixa de valer.
  5. Atualize a lista `peers` dos outros nós, reiniciando um por vez.

  Depois da primeira troca, a 0.2.6 não abre mais a pasta. Se o certificado venceu antes do passo 2 e o nó ficou inacessível, reponha-o por um ID novo.
- **Lista de certificados:** mantenha o `.pem` de todos os nós ativos. O de um nó aposentado pode sair da lista depois que a substituição for confirmada.

#### Entrada de um servidor casSQL existente

1. Pare o servidor de origem e faça backup. Confira a pasta com `cassql --check-convert-from ORIGEM`. A conferência usa uma cópia temporária e lista os impedimentos sem alterar a origem.
2. Em `NO1.json`, configure o nó de menor ID e um `data_dir` vazio, separado da origem. Rode `cassql --config NO1.json --convert-from ORIGEM`. A origem continua intacta.
3. Inicie esse nó sem `--bootstrap-raft`. Inicie os outros nós com pastas vazias e `--bootstrap-raft`. Eles recebem a imagem do grupo.

O teste no Windows converteu 5 GiB e enviou a cópia aos outros nós.

## Trazer um banco do SQL Server

**Desde a `v0.1.1`.** Há dois caminhos, e os dois usam o mesmo leitor de páginas do SQL Server.

**A partir de um `.bak`.** Desde a `0.2.8`, o casSQL restaura backups completos e diferenciais do SQL Server 2016, 2019, 2022 e 2025, com compressão padrão (MS_XPRESS) ou sem compressão. O banco de origem pode estar em uso: o log contido no backup é aplicado.

O caminho do arquivo é lido pelo servidor, não pelo cliente:

```sql
RESTORE HEADERONLY FROM DISK = 'C:\bak\Vendas.bak';
RESTORE DATABASE Vendas FROM DISK = 'C:\bak\Vendas.bak';
RESTORE DATABASE Vendas FROM DISK = 'C:\bak\Vendas.bak' WITH FILE = 2, REPLACE;
```

**Backup em vários arquivos.** Informe todos os arquivos do conjunto, em qualquer ordem:

```sql
RESTORE DATABASE Vendas FROM DISK = 'C:\bak\Vendas_1.bak', DISK = 'C:\bak\Vendas_2.bak';
```

**Completo e diferencial.** O diferencial precisa ter sido tirado a partir desse mesmo completo:

```sql
RESTORE DATABASE Vendas FROM DISK = 'C:\bak\Vendas_full.bak' WITH NORECOVERY;
RESTORE DATABASE Vendas FROM DISK = 'C:\bak\Vendas_dif.bak' WITH RECOVERY;
```

Entre os dois comandos o banco fica em `RESTORING`. Mantenha os arquivos do completo no lugar: os dados só são importados no segundo comando. Com `REPLACE`, o banco existente fica sem acesso até lá.

**A partir dos arquivos de dados** (`.mdf` e `.ndf`):

```sql
CREATE DATABASE Legado ON (FILENAME = 'C:\dados\Legado.mdf'), (FILENAME = 'C:\dados\Legado_2.ndf') FOR ATTACH;
```

O `.ldf` nunca é lido. Anexe arquivos de um banco desanexado ou de um servidor parado normalmente; os que dependem do log são recusados com o erro 1813, e os incompletos com o 5172. Copie o `.mdf` e todos os `.ndf` juntos: arquivos de momentos diferentes são recusados (5173) quando a diferença é detectada, mas **um `.ndf` mais velho em que só linhas mudaram ainda pode ser aceito, com dados desatualizados**. Banco com TDE é recusado (33111). Como no SQL Server, basta o `.mdf`: os `.ndf` que ele registra e que não foram informados são abertos no caminho gravado no `.mdf`, e se algum não estiver lá o comando falha com o erro 5120 citando o arquivo (informe-o então em outro `FILENAME`).

**Vários arquivos e filegroups:** tabelas em vários `.ndf`, em filegroups diferentes, particionadas entre filegroups, LOB em filegroup próprio e filegroup somente leitura são importados. Backup parcial (`READ_WRITE_FILEGROUPS`) é aceito: a tabela de um filegroup ausente do backup é ignorada com nota, não criada vazia. Em banco com filegroup memory-optimized, as tabelas em disco entram e as memory-optimized não (a mensagem avisa). FILESTREAM não foi testado.

| É importado | Não é importado |
| :--- | :--- |
| Tabelas com o esquema original, colunas e linhas, inclusive com compressão `ROW` ou `PAGE` | Tabelas em memória e tabelas com índice columnstore clusterizado |
| Chaves primárias e estrangeiras, `UNIQUE`, `DEFAULT`, `CHECK` e índices | Índices columnstore, XML, espaciais e de views |
| Views, procedures, funções e gatilhos | Módulos com T-SQL que o casSQL não aceita ou criados `WITH ENCRYPTION` |
| `IDENTITY`, sequences, sinônimos e tipos | Usuários, papéis, permissões e propriedades estendidas |
| Valores fora da linha: `text`/`ntext`/`image`, tipos `(max)`, row-overflow | Dados FILESTREAM |
| Arquivos de dados secundários e tabelas particionadas | Funções e esquemas de partição: a tabela entra com uma partição só |

**Leia a mensagem do `RESTORE` antes de usar o banco.** Ela lista, com nome e motivo, o que ficou de fora ou entrou diferente da origem.

**O que entra diferente:**

- `geography`, `geometry`, `hierarchyid` e `vector` entram como binário.
- `sql_variant` mantém os valores, mas alguns mudam de tipo: `money` vira `decimal`, e `varchar` vira `nvarchar`.
- Coluna esparsa perde a propriedade `SPARSE`. Coluna XML tipada perde a validação pelo esquema.
- Tabela temporal (`SYSTEM_VERSIONING`) vira tabela comum.
- **Coluna com máscara de dados (`MASKED WITH`) entra sem a máscara:** quem lê a tabela vê os valores reais.
- Módulos criados com `ANSI_NULLS` ou `QUOTED_IDENTIFIER` em `OFF` entram com um aviso. O casSQL não tem essas opções por módulo.

**O que é recusado, com mensagem própria:**

- Backup com compressão ZSTD, criptografado (`WITH ENCRYPTION`) ou de banco com TDE, e banco com tabelas Ledger.
- Backup danificado ou cortado, e conjunto com arquivo faltando (3132) ou de outro backup.
- Diferencial de outra base (3136) ou `WITH NORECOVERY`.
- `RESTORE LOG`, `STANDBY` e `STOPAT` sobre backup da Microsoft, e backup de arquivo ou filegroup (`FILEGROUP =`).
- Backup com log de tabela em memória (3013), como os arquivos `WideWorldImporters-Full` e `AdventureWorks2016_EXT`, da Microsoft. `WITH CONTINUE_AFTER_ERROR` importa as páginas como estão, sem aplicar o log: **os dados podem ficar inconsistentes**.

O cluster Raft não tem suporte a `.bak` da Microsoft.

Em todas as recusas testadas, o banco existente ficou intacto. Se o servidor cair no meio do `RESTORE`, o banco incompleto é removido na abertura seguinte.

**O que foi conferido:** 368 backups feitos com o banco em uso, no SQL Server 2016, 2019, 2022 e 2025, com e sem compressão, iguais à origem; conjuntos de 2 e 3 arquivos, iguais ao arquivo único; diferencial com o banco em uso, igual à origem; 275 casos de recusa. O maior banco usado tem cerca de 545 MB. De 2012, 2014 e 2017, só a contagem de linhas das amostras `AdventureWorksLT`.

Outras observações:

- Com `REPLACE`, o banco existente só é trocado depois que o novo foi importado por inteiro.
- `char`/`varchar`/`text` com collation fora da code page 1252 viram `nchar`/`nvarchar`/`ntext`. Fora do Windows, só 1252 e UTF-8 são decodificadas: os demais valores não ASCII entram como `NULL` e são contados na mensagem.
- `xml` no formato binário do SQL Server entra como bytes, não como texto.
- `cassql-cli restore` **não** restaura `.bak` da Microsoft; use o comando `RESTORE DATABASE` num servidor em execução.
- **Não use o `FOR ATTACH` da `v0.1.0`.** Ele existe, mas devolve dados errados sem avisar: colunas trocadas ou `NULL` em tabelas cuja chave clustered não é a primeira coluna, só uma partição das tabelas particionadas, linhas inválidas de tabelas comprimidas e `NULL` nos valores fora da linha.

Guia completo: [`docs/OPERACAO_E_RESTORE.md`](docs/OPERACAO_E_RESTORE.md), seção 6.5.

---

## Principais recursos

- **Protocolo MS-TDS 7.4 e 8.0 com TLS nativo (`rustls`):**
  - `PreLogin`, `Login7`, `SQL Batch`, `RPC` (`sp_executesql`, `sp_prepare`/`sp_execute`/`sp_prepexec`/`sp_unprepare`), `TransactionManager` e `Attention`.
  - MS-TDS 7.4 com TLS encapsulado e **TDS 8.0 Strict** (ALPN `tds/8.0`) na mesma porta.
  - Limite de conexões e proteção contra Slowloris (30 s no handshake, 600 s de inatividade).
  - Desde a `v0.1.1`, os tipos `json` e `vector(n)` do SQL Server 2025 trafegam em binário (`0xF4` / `0xF5`) para clientes que negociam o recurso; os demais continuam recebendo texto.
- **T-SQL relacional e procedural:**
  - `SELECT` com joins, `APPLY`, subqueries, `UNION`/`INTERSECT`/`EXCEPT`, `GROUP BY`/`HAVING`, `TOP`, `OFFSET ... FETCH`, **window functions**, **CTEs recursivas**, `PIVOT`/`UNPIVOT`, `FOR JSON PATH` e `FOR XML`.
  - DML completo (`INSERT`/`UPDATE`/`DELETE` com `OUTPUT`, `SELECT INTO`, `INSERT EXEC`, `MERGE`, `TRUNCATE`) e DDL multi-database (`DATABASE`, `SCHEMA`, `TABLE`, `INDEX`, `VIEW`, `PROCEDURE`, `FUNCTION`, `TRIGGER`, `SEQUENCE`, `SYNONYM`, `SERVER ROLE`).
  - Constraints verificadas em runtime (`PRIMARY KEY`, `FOREIGN KEY` com ações `ON DELETE`/`ON UPDATE`, `UNIQUE`, `CHECK`, `DEFAULT`, `NOT NULL`, `IDENTITY`) com os códigos de erro do SQL Server (`2627`, `547`, `515`, `8115`, `8134`).
  - Blocos procedurais e cursores: `DECLARE`, `IF`/`ELSE`, `WHILE`, `WAITFOR`, `BEGIN TRY`/`CATCH`, `THROW`, `RAISERROR`, tabelas temporárias `#tmp`, parâmetros `OUTPUT`, aninhamento de módulos até 32 níveis (erro 217), como no SQL Server.
  - Tipos do SQL Server: `DECIMAL` até precisão 38, `MONEY`, `UNIQUEIDENTIFIER`, `NVARCHAR(MAX)`, collations, lógica de 3 valores, `PARSE`/`TRY_PARSE` com culturas, `json`, `vector(n)` (float32) e `VECTOR_DISTANCE`.
  - Desde a `v0.1.1`, `datetime2(7)`, `time(7)` e `datetimeoffset(7)` guardam os 100 ns do SQL Server (a `v0.1.0` trunca em microssegundos).
  - Desde a `0.2.0`, T-SQL do SQL Server 2025: expressões regulares (`REGEXP_LIKE`, `REGEXP_REPLACE`, `REGEXP_SUBSTR`, `REGEXP_INSTR`, `REGEXP_COUNT`, `REGEXP_MATCHES`, `REGEXP_SPLIT_TO_TABLE`), sem backtracking e sem dependência nova, com teto de memória e cancelamento pelo cliente (veja as [Limitações conhecidas](#limitações-conhecidas)); `BASE64_ENCODE`/`BASE64_DECODE`, `UNISTR`, `EDIT_DISTANCE`, `EDIT_DISTANCE_SIMILARITY`, `JARO_WINKLER_DISTANCE`, `JARO_WINKLER_SIMILARITY`, `SUBSTRING` com dois argumentos, `DATEADD` com `bigint`, `VECTOR_NORM`, `VECTOR_NORMALIZE` e `VECTORPROPERTY`; operador `||` e atribuição `||=`, `CURRENT_DATE`, `PRODUCT()`, `JSON_OBJECTAGG` e `JSON_ARRAYAGG`; nível de compatibilidade 170 como padrão de banco novo.
  - Mais de 170 views de sistema consultáveis (`sys.*` e `INFORMATION_SCHEMA.*`) e DMVs como `sys.dm_exec_sessions`, `sys.dm_exec_requests` e `sys.dm_tran_locks`.
- **Armazenamento, WAL e transações:**
  - Páginas de **8 KB** com **CRC32**, Buffer Pool **LRU** configurável, overflow **LOB** e índices B-Tree.
  - **WAL** com CRC32, reparo de cauda, `CHECKPOINT` e recuperação **ARIES** (Redo/Undo). Alcance dos testes de recuperação: veja [Problemas conhecidos](#problemas-conhecidos).
  - Os níveis de isolamento do SQL Server, incluindo `SNAPSHOT` e `READ_COMMITTED_SNAPSHOT`, 12 modos de lock, detector de deadlocks (erro `1205`) e **MVCC** (erro `3960`).
- **Backup e restore em `.bak` (MTF 1.0):**
  - `BACKUP DATABASE`/`LOG` (`FULL`, `DIFFERENTIAL`, `COPY_ONLY`, `COMPRESSION`, `CHECKSUM`, `INIT`/`NOINIT`) e `RESTORE DATABASE`/`LOG`/`HEADERONLY`/`FILELISTONLY`/`LABELONLY`/`VERIFYONLY` (`FILE`, `MOVE`, `REPLACE`, `RECOVERY`/`NORECOVERY`).
  - Criptografia **AES-256-GCM** de backups pelo `cassql-cli`.
  - Desde a `v0.1.1`: leitura de `.bak` e `.mdf` do Microsoft SQL Server. Veja [Trazer um banco do SQL Server](#trazer-um-banco-do-sql-server).
- **Segurança:**
  - Senhas com **PBKDF2-HMAC-SHA256** (100.000 iterações, salt aleatório, comparação em tempo constante) e bloqueio após 5 falhas de login (300 s).
  - **RBAC** (`GRANT`/`DENY`/`REVOKE`, roles fixas e customizadas) e trilha de auditoria JSONL (`security_audit.log`).
  - Desde a `0.2.0`, **autenticação do Windows** no servidor para Windows: SSPI (Negotiate) dentro de TDS 8.0 Strict, vinculada ao certificado TLS, com o login identificado pelo SID (`CREATE LOGIN [DOMÍNIO\usuário] FROM WINDOWS`). Veja [Autenticação do Windows](#autenticação-do-windows).
  - Hierarquia **SMK → DMK → chaves simétricas / certificados** com AES-256-GCM.
- **Operação:**
  - **SQL Agent** compatível com `msdb` (jobs multi-step, agendas, histórico, alertas, operadores).
  - `DBCC CHECKDB`, `sp_configure`, `sp_who`/`sp_who2`, `sp_help*`, `sp_spaceused`, `sp_rename` e logs estruturados com `RUST_LOG`.
  - Desde a `v0.1.1`, `cassql.exe` roda como serviço nativo do Windows.
- **Desde a `0.2.4`:**
  - Service Broker no mesmo banco, entre bancos e entre servidores casSQL, com filas, `SEND`, `RECEIVE` e ativação interna ([guia](docs/SERVICE_BROKER.md)).
  - CLR: funções, procedures, agregados, gatilhos e tipos em C#, em processo isolado com .NET 10 ([guia](docs/CLR.md)).
  - Ledger (blockchain): tabelas com histórico, digest e verificação, que mostram adulteração, mas não a impedem ([guia](docs/LEDGER.md)).
- **Desde a `0.2.5`:**
  - Repositório de Consultas (Query Store) por banco, com histórico, relatórios no casStudio e plano forçado.
  - Leitura, lista e reciclagem dos logs do servidor e do Agent por `sp_readerrorlog`, `sp_enumerrorlogs` e `sp_cycle_errorlog`.
- **Código auditável:** workspace Cargo com 25 membros e dependências travadas em `Cargo.lock`. As chamadas nativas para autenticação do Windows ficam em `cassql-tds` (SSPI e certificado) e `cassql-auth` (resolução do SID), condicionadas à plataforma.

---

## Compatibilidade verificada

| Cliente / driver | Pilha | O que foi verificado | Quando |
| :--- | :--- | :--- | :--- |
| **SSMS 19.2 e 20.2, interface gráfica** | Servidor informado como `16.0.1000.6` | Criar e alterar tabelas: colunas, tipos, chaves, `IDENTITY`, `CHECK`, `UNIQUE`, índices e chaves estrangeiras; recriação da tabela com dados; Object Explorer, "Script as CREATE" e "Edit Top 200"; login com e sem permissão | 2027-01-01, `0.2.8` |
| **SSMS 19 / 20 + Microsoft SMO (`172.64.0`)** | `Microsoft.Data.SqlClient 6.0.1` | Conexão, Object Explorer, `Table.Create()`/`Script()`, `View.Create()`, `BACKUP`/`RESTORE` | Auditoria de 2026-11 |
| **Biblioteca SMO do SSMS 21 / 22 (`181.48.0`)**, servidor se anunciando 2025 (desde a `0.2.0`) | .NET / MS-TDS 7.4 | 43 de 43 cenários: conexão, `Database.Create`, `Table.Create` (inclusive com `vector`), `Script()` com `LEDGER`, `OPTIMIZED_LOCKING` e `ADR`, alteração do nível de compatibilidade e `KillDatabase` com sessão aberta. Só a biblioteca: a interface gráfica do SSMS não foi testada | 2026-12-21, `0.2.0` |
| **SqlClient 8.0.0, ODBC 17 e 18, JDBC 13.6.3, SMO 181.48.0 e `sqlcmd`** | MS-TDS | Testes de drivers do projeto (`tools/driver-tests`), 0 falhas | 2026-12-29, `0.2.5` |
| **SqlClient 6.1.8, ODBC 17 e 18, JDBC 12.10, bibliotecas SMO dos SSMS 19 e 20** | MS-TDS 7.4 / 8.0, TLS | `LOGIN7` SQL, banco padrão e explícito, recusa de senha errada (18456) e enumeração de `master`, contra o servidor do ZIP Windows candidato (revisão `cfa2e41`) | 2026-12-21, `0.2.0` |
| **Bibliotecas SMO do SSMS 19.2 e 20.2 (`16.200` e `17.100`)**, servidor se anunciando 2025 (desde a `0.2.0`) | .NET / MS-TDS 7.4 | 15 de 15 cenários por combinação. São anteriores ao SQL Server 2025 (a Microsoft as declara até o 2022): tratam o servidor 17.x como `Version140`, o `Script()` do banco sai sem `LEDGER`, `COMPATIBILITY_LEVEL` e `ACCELERATED_DATABASE_RECOVERY`, e `Database.Alter()` do nível de compatibilidade não envia nada (por T-SQL funciona). `Encrypt=true` falha porque o servidor não sobe com TLS por padrão. A interface gráfica não foi testada | 2026-12 |
| **DBeaver** | `mssql-jdbc` 13.2.1 | 42/42 nas consultas do plugin `org.jkiss.dbeaver.ext.mssql` | Auditoria de 2026-11 |
| **`sqlcmd` (ODBC Driver 17)** | ODBC / MS-TDS 7.4 | Auditoria dos 462 comandos T-SQL; na `v0.1.1`, os testes ao vivo de `RESTORE`, `FOR ATTACH` e dos tipos novos | 2026-11 e 2026-12 |
| **`Microsoft.Data.SqlClient 8.0.0`** | .NET / MS-TDS 7.4 | `json` e `vector` binários: metadados e valores idênticos aos de um SQL Server 2025 real | 2026-12, `v0.1.1` |
| **unixODBC (`isql`)** e **FreeTDS (`tsql`)** | `libtdsodbc.so` / MS-TDS 7.4 | Conexão, DDL, DML e consultas de catálogo | Auditoria de 2026-11 |
| **`cassql-cli`** e **cas Management Studio** | MS-TDS 7.4 / 8.0 Strict | Ferramentas do próprio projeto, cobertas pelos testes do workspace | A cada mudança |
| **cas Management Studio, autenticação do Windows** | SSPI / TDS 8.0 Strict | Logon com conta local do Windows (NTLM), CA validada e identidade preservada em novas conexões. Vínculo TLS divergente e `trust_cert` são recusados | 2026-12-17, `0.2.0` |

Ainda **não testado** com os tipos `json` e `vector` binários: ODBC Driver 18, JDBC, sessões TDS 8.0 Strict e bulk copy. Elementos `float16` em `vector` não são suportados.

Desde a mudança de autenticação de 17/12/2026, o servidor recusa um `LOGIN7` cujo tamanho declarado difere do pacote recebido (17832). SqlClient, ODBC 17/18, JDBC e SMO foram testados de novo depois dela; DBeaver e FreeTDS não. A interface gráfica do SSMS 19.2 e 20.2 foi testada na `0.2.8`.

---

## Notas de segurança

- **Bind seguro por padrão:** o servidor escuta só em **`127.0.0.1:1433`**. `--listen-local-ips` abre a porta também nos IPs da máquina e recusa os outros computadores: ligue só se precisar de `localhost`.
- **Sem senha padrão em rede:** enquanto o `sa` estiver com a senha de bootstrap, o servidor **recusa iniciar** numa interface externa (ex.: `0.0.0.0`).
- **Defina a senha do `sa` antes da primeira inicialização.** `CASSQL_SA_PASSWORD` não troca a senha de uma pasta existente. Com autenticação habilitada, o servidor verifica a senha persistida mesmo com a variável definida. Para substituir a senha de bootstrap, conecte-se localmente e use `ALTER LOGIN` antes de liberar acesso remoto.
- **A política de 12 caracteres é do instalador.** O servidor não impõe esse mínimo em `--sa-password`: a escolha de uma senha forte é sua.
- **TLS em trânsito:** para acesso fora de `127.0.0.1`, use `--tls-cert` e `--tls-key`.
- **Nunca use `--no-auth`** fora de testes locais isolados.
- **Permissões conferidas também nos comandos procedurais (corrigido nesta versão; a `v0.1.1` não conferia):** `ALTER DATABASE` e `RECONFIGURE` exigem a permissão (erros 5011 e 5812); `KILL` exige `ALTER ANY CONNECTION` (erro 6102); cursor (`OPEN`) e subconsulta em `DECLARE`, `SET`, `IF`, `WHILE`, `PRINT`, `RETURN`, `THROW`, `RAISERROR`, `WAITFOR`, `VALUES`, `INSERT ... VALUES`, `TOP`, argumentos de função de tabela (`STRING_SPLIT`, `OPENJSON`), CTE e `SET` de `INSERT`/`UPDATE`/`DELETE`, e a origem e as cláusulas do `MERGE` exigem `SELECT` nas tabelas (erro 229). O mesmo vale para a subconsulta no argumento de `EXEC`, `sp_executesql` e `INSERT ... EXEC`, no `OUTPUT` (cujo `INTO` exige `INSERT` na tabela de destino), em `OFFSET`/`FETCH`, `WITHIN GROUP`, no limite do frame e no estilo do `CONVERT`, para `FETCH ABSOLUTE`/`RELATIVE` e os argumentos do `DBCC`, e para a coluna lida por subconsulta correlata (erro 230). A função de usuário exige `EXECUTE` (escalar) ou `SELECT` (de tabela). `DBCC CHECKDB`, `CHECKTABLE` e `SHRINK*` exigem `sysadmin` ou `db_owner` (erro 2571; o `CHECKTABLE` do casSQL verifica o banco inteiro, por isso não basta ser dono da tabela nem `db_ddladmin`, que o SQL Server aceita nesse comando) e `DBCC CHECKIDENT` exige `ALTER` na tabela (aproximação do dono), `db_owner` ou `db_ddladmin` (erro 2557). `CREATE VIEW #v` e `CREATE FUNCTION #g` dão 4103 e 1074, como no SQL Server, e a procedure temporária `#p` roda com a permissão de quem chama. Uma CTE com o nome de uma tabela sem `SELECT` não esconde mais a leitura dela (`WITH seg AS (SELECT * FROM seg) SELECT * FROM seg` devolvia a tabela). `UPDATE` e `DELETE` exigem `SELECT` nas colunas que o `SET` e o `WHERE` leem; função de usuário em `DEFAULT`, `CHECK` e coluna computada de `#temp` e `@tabela` exige `EXECUTE`; `sp_addextendedproperty` exige `ALTER` no objeto (ou `db_owner`/`db_ddladmin`); os demais `DBCC` e o `xp_readerrorlog` seguem a seção "Permissions" de cada página Learn (2571, 2557, 229). O trigger encadeia a propriedade como a procedure, e `SELECT` em só algumas colunas vale onde o comando pede "alguma coluna" (`COUNT(*)`, `MERGE`). Os catálogos seguem a visibilidade de metadados do SQL Server: sem permissão no objeto, `sys.*`, `INFORMATION_SCHEMA`, `OBJECT_DEFINITION` e `sp_helptext` não o mostram (`VIEW DEFINITION` libera o texto), e sem `VIEW SERVER STATE` as views de sessão e o `sp_who` mostram só a própria sessão. A procedure `#p` fica só na sessão que a criou. Na `v0.1.1` qualquer login alterava (e deixava `OFFLINE`) banco alheio, derrubava a sessão de outro login (inclusive a do `sa`) e um usuário sem `SELECT` lia a tabela por esses caminhos: atualize se você dá login a usuários sem `sysadmin`.
- Checklist de hardening e reporte de vulnerabilidades: [`SECURITY.md`](SECURITY.md).

### Autenticação do Windows

No casStudio para Windows, escolha **Autenticação do Windows**. O cliente usa a conta da sessão atual e exige TDS 8.0 Strict com certificado TLS validado. Configure `--tls-cert` e `--tls-key` no servidor casSQL para Windows e indique no casStudio a CA confiável em **Opções → Certificado CA**. O nome usado para conectar deve constar no certificado. A conta local foi validada; Kerberos de domínio ainda precisa de homologação com SPN `MSSQLSvc/<FQDN>:<porta>` registrado para a conta do serviço.

Um administrador cadastra a conta individual com `CREATE LOGIN [DOMÍNIO\usuário] FROM WINDOWS` e vincula o login aos bancos e permissões necessários. Em **Segurança → Logons → Novo**, o casStudio gera o mesmo comando. O vínculo usa o SID, e o login não tem senha SQL. Grupos do Windows não são aceitos como login. `sys.dm_exec_connections.auth_scheme` e `CONNECTIONPROPERTY('auth_scheme')` informam `NTLM` ou `KERBEROS` nessas sessões, e falhas de logon Windows ficam na auditoria.

Como no SQL Server, `DROP LOGIN` recusa com o erro 15434 um login que tem sessão aberta, e `ALTER USER ... WITH LOGIN` exige `CONTROL` no banco e não troca o tipo do usuário (33016/33017).

O servidor vincula a negociação ao certificado TLS da conexão (`tls-server-end-point`) e não aceita autenticação Windows sem TLS nem com `trust_cert`. Não há certificação completa de EPA (Extended Protection).

Antes de cadastrar o primeiro login Windows, preserve uma cópia da pasta de dados. Versões anteriores esperam um hash de senha em todos os logins e não abrem o `security.json` com um login Windows cadastrado.

### Microsoft Entra (experimental)

**Não homologado num tenant Entra real.** O FEDAUTH foi testado só com um emissor OIDC de teste (16 cenários: logins delegado e de aplicação, token ausente, vencido, de outro tenant ou audiência, assinatura inválida, chave desconhecida, principal desabilitado e ausência de fallback para senha SQL). Use em homologação antes de depender dele.

- **Servidor:** só no modo standalone, com TLS e autenticação ativa, e com a seção `entra` na configuração: `helper` (caminho absoluto do auxiliar `cassql-entra`, .NET 10), `tenant_id`, `audience` e `resource`. Sem a seção, o pedido FEDAUTH é recusado. O servidor aceita o FEDAUTH em TDS 8.0 Strict e em TDS 7.4 sob TLS. O auxiliar valida assinatura, emissor, audiência, tenant e validade. Ele guarda o metadata OIDC em `<data_dir>/entra-oidc-cache` por 12 h; quando o token traz uma chave desconhecida, força uma nova busca no máximo a cada 5 min. O auxiliar **não vem nos pacotes**: compile `tools/cassql-entra`.
- **casStudio:** usa só TDS 8.0 Strict. Os seis métodos (MFA, Senha legado, Integrado, Entidade de Serviço, Identidade Gerenciada e Padrão) aparecem habilitados quando o ambiente define `CASSQL_ENTRA_HELPER`, `CASSQL_ENTRA_TENANT_ID` e `CASSQL_ENTRA_RESOURCE` (mais `CASSQL_ENTRA_CLIENT_ID` nos métodos de cliente público). Integrado só no Windows. Senha legado (ROPC) só com `CASSQL_ENTRA_ALLOW_ROPC=1`.
- **Sessão:** quando faltam 120 s para o token vencer e não há transação aberta, o casStudio reconecta com um token novo; no método interativo, isso acontece no pedido seguinte. O servidor confere a validade ao receber cada pacote e encerra a sessão com token vencido (o SQL Server não faz isso).

**Autenticação do SQL Server** continua disponível.

---

## Limitações conhecidas

1. **Estágio Alpha / Beta:** não substitui o Microsoft SQL Server em produção crítica. Valide seu workload e mantenha backups fora do casSQL.
2. **Escalabilidade:** os índices persistidos em `indexes.json` operam em memória e o catálogo usa um `Mutex` global. O foco hoje são cargas leves e médias.
3. **`.bak` do Microsoft SQL Server (suporte parcial):** backups completos, em um ou mais arquivos, e diferenciais. Sem ZSTD, criptografia, TDE, `RESTORE LOG` nem uso no cluster. Nem tudo é importado: veja a lista em [Trazer um banco do SQL Server](#trazer-um-banco-do-sql-server).
4. **Não suportado:** Replication, Mirroring, Log Shipping, Linked Servers, MSDTC, In-Memory OLTP, Columnstore, Full-Text Search, `GEOGRAPHY`/`GEOMETRY`, `HIERARCHYID`, MARS, Bulk Load (`0x07`; por isso o `TransferData` do SMO copia só a estrutura e dá erro 102 nos dados), autenticação Windows em servidores Linux/macOS, grupos do Windows como login, TDE, Always Encrypted, RLS e Dynamic Data Masking. Para Always On, veja o [grupo de disponibilidade](#grupo-de-disponibilidade) do cluster Raft experimental. SQL CLR, Service Broker e Ledger existem desde a `0.2.4`, com os limites descritos em cada guia.
5. **Autenticação do Windows (`0.2.0`):** validada só com conta local (NTLM) e com o casStudio. Kerberos em domínio, com SPN `MSSQLSvc/<FQDN>:<porta>` registrado, ainda não foi homologado.
   **Microsoft Entra (`0.2.0`):** experimental, testado só com emissor OIDC de teste. Veja [Microsoft Entra (experimental)](#microsoft-entra-experimental).
   **SSMS 21/22 e login comum (`0.2.0`):** só a biblioteca SMO 181.48.0 foi testada; a interface gráfica e um login sem `sysadmin` numa cópia de dados real não foram homologados.
6. **SQL Server 2025 (`0.2.0`), fora do escopo:** recursos em preview no SQL Server (índice JSON, `JSON_CONTAINS`, `VECTOR_SEARCH`, `CREATE VECTOR INDEX`, `vector` com `float16`), os que dependem de serviço externo (`sp_invoke_external_rest_endpoint`, `CREATE EXTERNAL MODEL`, `AI_GENERATE_CHUNKS`, `AI_GENERATE_EMBEDDINGS`), Change Event Streaming, compressão ZSTD de backup e as otimizações internas do motor (bloqueio otimizado, ADR no `tempdb`; `is_optimized_locking_on` é sempre 0).
7. **SQL Server 2025 (`0.2.0`), diferenças conhecidas nas funções novas:**
   - `EDIT_DISTANCE` é Levenshtein: uma transposição de letras vizinhas conta 2, não 1. `JARO_WINKLER_SIMILARITY` arredonda (`Colour`/`Yellow` dá 56 e `Microsoft`/`Msft` dá 51; o exemplo F da página da Microsoft mostra 55 e 50, truncados, enquanto os outros exemplos da página arredondam).
   - As funções fuzzy (`EDIT_DISTANCE*`, `JARO_WINKLER_*`) calculam com collation `SQL_*` não binária, onde o SQL Server recusa, e estão sempre habilitadas (no SQL Server 2025 RTM elas eram preview).
   - Funções fuzzy recusam entrada acima de 8000 caracteres (erro 8116). Custo medido com duas entradas de 8000 caracteres: `EDIT_DISTANCE` levou 360 ms em release; passar `maximum_distance` interrompe o cálculo cedo, com o mesmo resultado. `EDIT_DISTANCE` e `EDIT_DISTANCE_SIMILARITY` atendem ao cancelamento do cliente (erro 3617).
   - `JSON_ARRAYAGG` e `JSON_OBJECTAGG` não aceitam `OVER` (erro 156); a gramática do SQL Server aceita `OVER (PARTITION BY ...)`.
   - `||` não aplica o corte em 8000 bytes com tipos que não são `max`.
   - `SELECT REGEXP_LIKE(...)` na lista do `SELECT` é aceito e devolve `bit`; o SQL Server recusa.
   - **Custo das expressões regulares:** o motor é uma Pike VM (sem backtracking), não um DFA como o RE2 do SQL Server; o custo cresce com o tamanho do texto vezes o do padrão, e padrões hostis levaram de 12 s a minutos por chamada em release. Cada chamada tem teto de 128 MiB de memória (erro 701 acima dele; sessões simultâneas somam, N × 128 MiB) e de trabalho: cerca de 2 bilhões de passos por busca e 3 bilhões somados entre todos os casamentos da chamada (uns 10 s de CPU; acima, erro 8623). `REGEXP_COUNT`, `REGEXP_REPLACE`, `REGEXP_MATCHES` e `REGEXP_SPLIT_TO_TABLE` somam o trabalho de todos os casamentos: `(?s).*b|a` sobre 20 mil caracteres `a` segue respondendo, em cerca de 6,5 s (quadrático); o limite desse padrão fica perto de 24 mil caracteres (24 mil responde, 25 mil dá 8623), e sobre 40 mil o erro sai em cerca de 10 s. A chamada pode ser cancelada pelo ATTENTION do cliente (erro 3617; `CommandTimeout` de 2 s e `SqlCommand.Cancel()` voltaram em cerca de 2 s e 1 s). Saída de `REGEXP_REPLACE` ou `REGEXP_MATCHES` acima de 16 MiB dá erro 8152; o `REGEXP_MATCHES` confere o teto a cada grupo, antes de montar o resto. O último padrão compilado (até 256 KiB de programa) fica em cache por thread: `WHERE REGEXP_LIKE(coluna, 'padrão')` não recompila a cada linha; padrões diferentes alternados na mesma consulta recompilam. O cache guarda também a memória de trabalho da última busca, até 32 MiB por thread, enquanto a thread existir (uma thread ociosa é encerrada em 10 s).
   - `RETURNING JSON` é aceito e ignorado (saída `nvarchar(max)`); a regra de collation UTF-8 do `UNISTR` (erro 9844) não é aplicada, e o `UNISTR` é sempre anunciado `nvarchar(max)` (a documentação diz que o tipo segue a entrada, sem dar a regra exata). As funções fuzzy aceitam `(n)varchar(max)` (a documentação diz que esses tipos não são aceitos), e `||` aceita operando numérico e de data (`'x' || 1` dá `x1`; a documentação restringe às categorias caractere e binário).
   - Mensagens longas: erro acima de 2047 unidades UTF-16 sai com as primeiras 2044 e reticências (como o `RAISERROR`) e `PRINT` é cortado em 8000. O SQL Server corta `PRINT` de `nvarchar` em 4000; aqui chegam até 8000, porque o corte é feito no protocolo, que não sabe o tipo de origem (a `v0.1.1` mandava o texto inteiro e, acima de 65535 bytes, corrompia a sessão).
   - `PRODUCT` de `money` só tem o tipo e o teto do `money` quando o tipo do argumento é conhecido (coluna de tabela, `CAST`); vindo de `VALUES` ou de uma expressão calculada numa subconsulta (`SELECT m * 1 AS x ...`) sai `decimal(38,6)`, sem o erro 8115 de faixa (o valor não é cortado); de uma coluna repassada pela subconsulta continua `money`. `JSON_OBJECTAGG` e `JSON_ARRAYAGG` embutem como JSON o resultado de `JSON_OBJECT`, `JSON_ARRAY`, `JSON_QUERY`, `JSON_MODIFY`, de outro agregado JSON e de `CAST(... AS JSON)`; uma coluna do tipo `json` entra como texto (`["{\"a\":1}"]`). `UNISTR` aceita o escape dobrado (`UNISTR(N'C:\\Logs')` dá `C:\Logs`), comportamento descrito fora da documentação da Microsoft e não conferido num SQL Server real.
8. **Voltar da `0.2.0` para a `v0.1.1`:** não reutilize a pasta de dados se houver registros `Relocate` no WAL, uma restauração pendente ou um login Windows cadastrado (a `v0.1.1` não abre esse `security.json`). O teste com 896 tabelas e 1.948.242 linhas, contagens e SHA-256 iguais e `CHECKDB` sem erros foi feito **antes** dessa mudança. Naquele teste, a `v0.1.1` também restaurou os `.bak` novos. Ressalva: se a `v0.1.1` gravar o catálogo (um `CREATE DATABASE`, por exemplo), o campo `catalog_version` do `catalog_meta.json` some, e ao reabrir na versão nova os níveis de compatibilidade de `tempdb`, `model` e `msdb` voltam para 170, mesmo que você tivesse escolhido outro. `master` e bancos de usuário não são afetados. Contorno: reaplicar os `ALTER DATABASE ... SET COMPATIBILITY_LEVEL`. Objetos criados com sintaxe nova (`||`, `||=`, `JSON_*AGG`, `PRODUCT`, `CURRENT_DATE`) falham na `v0.1.1` (erros 102 e 156); uma tabela com `DEFAULT` que usa `||` recusa qualquer `INSERT` lá.

### Problemas conhecidos

Os limites da `0.2.1` e da `0.2.2` estão no [`CHANGELOG.md`](CHANGELOG.md), em "Limites conhecidos"; os da `0.2.3`, da `0.2.4` e da `0.2.5`, na entrada de cada uma.

Os dois itens de `SET NOCOUNT` e metadados foram reproduzidos na `v0.1.0` e na `v0.1.1`.

- **Perda de linhas confirmadas após queda do processo, com transação aberta (`v0.1.0` e `v0.1.1`).** Não se repetiu na `0.2.0` nem na `0.2.1`. Medido em 2026-12-24 com 12 cenários de `UPDATE` aumentando as linhas, com até 12 MB alterados, 1024 e 16 páginas de buffer pool, e o processo morto com a transação aberta ou no meio do comando: a `v0.1.1` perdeu linhas em 4; a `0.2.0` e a `0.2.1`, em nenhum. O corte físico de energia não foi testado. Atualize e mantenha backups fora do casSQL.
- **`SET NOCOUNT ON` não suprime a contagem de um `SELECT`.** O `sqlcmd` continua mostrando `(n rows affected)`, o que o SQL Server não faz.
- **Metadados:** `sp_describe_first_result_set` não existe (erro 2812) e `DATALENGTH` devolve `bigint` onde o SQL Server devolve `int`.
- **Caracteres suplementares:** `LEN`, `LEFT`, `RIGHT`, `SUBSTRING`, `CHARINDEX`, `STUFF` e `REVERSE` operam sobre caracteres no casSQL; o SQL Server, com collation sem suporte a caracteres suplementares, usa unidades UTF-16 e pode dividir um par que o UTF-8 não representa. `LEN(N'😀')` retorna 2 no SQL Server nessa collation e 1 no casSQL.

Encontrados nos testes da `0.2.0` e ainda sem correção; quase todos anteriores a ela (os que não são dizem isso no próprio item). "Reproduz igual na `v0.1.1`" foi conferido contra a release `v0.1.1` (commit `7c2c42e`); nos itens abaixo, "esta versão" é a `0.2.0`:

- **`CREATE DATABASE` ignora o nível de compatibilidade do `model`:** o banco novo nasce com 170 mesmo que o `model` esteja em nível menor (o SQL Server usa o menor dos dois). Contorno: `ALTER DATABASE ... SET COMPATIBILITY_LEVEL = n` logo depois do `CREATE DATABASE` (o `CREATE DATABASE` não tem a opção `COMPATIBILITY_LEVEL`; o casSQL dá o erro 102). Reproduz igual na `v0.1.1` (que usava 160).
- **`RESTORE FILELISTONLY` de `.bak` gravado antes do commit `28816a7`** mostra `FileGroupId` 0 no arquivo `PRIMARY`.
- **`CHECKSUM(*)` colide** para linhas diferentes, e `CHECKSUM_AGG` dá erro 195.
- **`sqlcmd` falha com "Error reading column data"** em uma tabela de uma pasta de dados real; o `Microsoft.Data.SqlClient` lê a mesma tabela sem erro.
- **`catalog_meta.json` malformado (`v0.1.0` e `v0.1.1`):** elas abrem um catálogo vazio, e a primeira DDL grava por cima do arquivo, perdendo os metadados. Desde a `0.2.0`, a leitura do arquivo dá erro em vez de abrir vazio (conferido no código). Mantenha cópia da pasta de dados fora do casSQL.
- **`SET FMTONLY ON` é ignorado:** um `SELECT` devolve as linhas e um `INSERT` ou `UPDATE` sob `FMTONLY` grava de verdade (o `CommandBehavior.SchemaOnly` do `SqlClient` usa esse `SET`). Ferramentas que pedem só o esquema de um comando de escrita (designers antigos, alguns ORMs, SSIS) podem alterar dados sem querer. Reproduz igual na `v0.1.1`.
- **`AVG(...) OVER (...)`** (função de janela) devolve `float` para qualquer tipo: `AVG(int) OVER` dá `2.3333333333333335` onde o SQL Server dá `2`, e `AVG(decimal) OVER` perde a precisão de `decimal`. O agregado comum está certo. Reproduz igual na `v0.1.1`.
- **Tipo anunciado do `AVG` comum:** `AVG(money)` é anunciado como `decimal(38,6)` (o SQL Server anuncia `money`), e `AVG` sem nenhuma linha válida (tabela vazia ou só `NULL`) é anunciado como `nvarchar` (o SQL Server anuncia `decimal(38,6)`); o valor, `NULL`, está certo. Clientes tipados (ORM, `DataTable`, `SchemaOnly`) veem o tipo diferente. Reproduz igual na `v0.1.1`, que anunciava `decimal(p,6)` com `p` da primeira linha.
- **Parâmetro e `RETURNS` não conferem a faixa do tipo declarado:** o valor é arredondado para a escala, mas o que passa da precisão é aceito: um parâmetro `@a DECIMAL(5,3)` recebe `1234567890.12` (o SQL Server dá 8114), e uma função com `RETURNS DECIMAL(5,3)` devolve `1234567890.12000` (o SQL Server dá 8115). `SET @x = valor` e `SELECT @x = valor` convertem para o tipo declarado desde a `0.2.4`. O tipo da variável também não entra no `ISNULL`: `DECLARE @v DECIMAL(5,3) = NULL; SELECT ISNULL(@v, 0)` devolve `0` (`int`) onde o SQL Server devolve `0.000`, e `ISNULL(@v, 123456)` não dá o erro 8115.
- **A conversão do `ISNULL` ao tipo do 1º argumento só vale para a coluna projetada na lista do `SELECT`:** em `WHERE ISNULL(s, d) > 100` e dentro de agregado (`MAX(ISNULL(s, d))`) o 2º argumento não é convertido nem dá 8115, e o resultado fica mais permissivo que o do SQL Server. Não grava nem devolve valor cortado. Exceção, com valor errado gravado: com uma coluna `date` de tipo conhecido, `ISNULL(coluna_data, 0)` devolve `1970-01-01` onde o SQL Server dá o erro 257, e `SELECT ... INTO` grava essa data na tabela nova.
- **`VARCHAR`, `NVARCHAR` e `VARBINARY` sem tamanho em `CREATE TABLE` e `ALTER TABLE ... ADD` viram `(max)`:** o SQL Server cria `(1)` (`varchar(1)`, `nvarchar(1)`, `varbinary(1)`) e recusa um `INSERT` maior com o erro 8152; o casSQL aceita e grava o valor inteiro (nunca corta nem perde dado). `CHAR`, `NCHAR` e `BINARY` sem tamanho saem certos (1, 2 e 1 bytes). Em `DECLARE` o tamanho 1 é aplicado (`DECLARE @s VARCHAR = 'abcdef'` devolve `a`). O tipo anunciado de uma variável `VARCHAR`, da concatenação `CAST(a AS varchar) + CAST(b AS varchar)` e de `sys.objects.type` é `nvarchar(4000)`, onde o SQL Server anuncia `varchar(1)`, `varchar(61)` e `char(2)`; o valor está certo. Reproduz igual na `v0.1.1`. O `||` desta versão herda o mesmo tipo: `'a' || 'b'` e `varchar(3) || varchar(4)` são anunciados `nvarchar(4000)` (o SQL Server anuncia `varchar`).
- **`ISNULL` com `varchar(n)` não corta no tamanho do 1º argumento, e o `SELECT INTO` grava na tabela nova um valor maior que a coluna:** `ISNULL(varchar5_col, 'abcdefgh')` devolve `abcdefgh` numa coluna anunciada `varchar(5)` (o SQL Server corta em 5). O `sqlcmd` (ODBC 17) aborta a leitura com "Error reading column data", e `SELECT ... INTO` cria a coluna `varchar(5)` com o valor inteiro gravado: a tabela nova recusa os próprios dados (erro 2628 no `UPDATE`). Contorno: `CAST(ISNULL(...) AS varchar(n))` com o tamanho certo. Reproduz igual na `v0.1.1`.
- **Outras divergências de tipo, de catálogo e de sintaxe:** as colunas de uma `VIEW` não aparecem em `sys.columns`; `SELECT 1 UNION SELECT 2 INTO t` (o `INTO` fora do 1º `SELECT`) e `INSERT ... SELECT ... INTO` são aceitos e o `INTO` é ignorado (o SQL Server dá erro de sintaxe); `SELECT ... INTO ... FOR JSON` cria a tabela com uma coluna JSON (o SQL Server recusa); `CREATE FUNCTION f() RETURNS TABLE AS RETURN` sem consulta é aceita e devolve vazio; uma função escalar com `RETURN SELECT @x` é aceita e devolve `NULL` (o SQL Server rejeita no `CREATE`); `OUTPUT inserted.a` de coluna `varchar(30)` sai `nvarchar(4000)`; `OBJECT_DEFINITION` de uma default constraint é `NULL`; um literal binário (`0x010203`) numa união com `binary(n)` ou `varbinary(n)` anuncia `varbinary(8000)` (o SQL Server anuncia o tamanho do literal, `varbinary(3)`), e o `SELECT INTO` cria a coluna `varbinary(8000)`; o `sqlcmd` mostra uma coluna `varbinary(max)` como `0x0` (a largura do cabeçalho; o `SqlClient` lê os bytes inteiros, e a `v0.1.1` faz igual); numa `UNION` uma coluna ou expressão `nvarchar(max)` (`CONCAT`, `CAST(... AS NVARCHAR(MAX))`) SEM linhas, unida a `binary`/`varbinary`, anuncia o tipo binário (o SQL Server anuncia `nvarchar(max)`; o valor chega íntegro), porque uma expressão calculada sem linhas e de tipo desconhecido também é anunciada `nvarchar(max)` e as duas não se distinguem; `CAST(0x01 AS BIT)`, `CAST(0x0102 AS DECIMAL)`, `FLOAT`, `DATE` e `DATETIME` de um binário dão erro 245 ou 8114 (o SQL Server converte); `WHERE 0x0102 = 258` dá o erro 206 com texto interno do casSQL; `sys.columns.scale` é anunciado `smallint` (o SQL Server usa `tinyint`; o valor está certo). Reproduz igual na `v0.1.1`.
- **Coluna computada (`AS (expressão)`): precisão e texto da definição podem diferir do SQL Server:** desde a `0.2.4`, `sys.columns` mostra o tipo da expressão e `sys.computed_columns` traz a definição. Com literal inteiro, a precisão saía maior até a `0.2.7`: `b * 2` com `b` `decimal(9,2)` era `decimal(20,2)`, onde o SQL Server dá `decimal(11,2)`. A `0.2.8` corrige as colunas criadas a partir dela, menos no cluster Raft. O texto guardado é `([a] + 1)`, onde o SQL Server guarda `([a]+(1))`. Tabela criada até a `0.2.3` continua mostrando `sql_variant`: remova a coluna e adicione-a de novo. Confira o script que o SSMS gera para essa coluna antes de usar.
- **Texto com ponto decimal ou notação científica vira inteiro truncado, sem erro:** `CAST('3.5' AS INT)` devolve `3`, `CAST('1e3' AS INT)` devolve `1000`, `TRY_CAST('3.5' AS INT)` devolve `3`, `INSERT` de `'3.9'` em coluna `INT` grava `3` e `SELECT 1 UNION ALL SELECT '3.5'` devolve `1` e `3`. O SQL Server dá o erro 245 (e `TRY_CAST` devolve `NULL`). Texto sem fração (`'7'`) converte certo. Reproduz igual na `v0.1.1`.
- **`COLLATE` na definição da coluna:** desde a `0.2.1` a collation é guardada e aparece em `sys.columns`, mas as comparações ainda ignoram maiúsculas em colunas `_CS_AS` e binárias, e `UNIQUE` e `PRIMARY KEY` recusam `'A'` quando já existe `'a'`. `COLLATE` dentro da expressão (`WHERE cs COLLATE Latin1_General_CS_AS = 'A'`) funciona, e é o contorno.
- **Coluna `SYSNAME` em `CREATE TABLE` fica catalogada como `varchar` com `max_length` 0:** o valor é gravado e lido certo, mas `sys.columns` mostra `varchar` (167) no lugar de `nvarchar(128)` com `user_type_id` 256, e "Script Table as > CREATE" do SSMS (SMO 181) escreve `[s] [varchar] NULL`, que num SQL Server real cria `varchar(1)`. `Table.Create` do SMO com `DataType.SysName` dá o mesmo resultado. Contorno: declare `NVARCHAR(128) NOT NULL`. Reproduz igual na `v0.1.1`.
- **`ROWVERSION` (`timestamp`):** o valor vem do relógio do servidor, não de um contador por banco; se o relógio for atrasado, valores novos podem ser menores que os antigos. `@@DBTS` e `MIN_ACTIVE_ROWVERSION()` devolvem um valor fixo. No cluster Raft a coluna não é preenchida. Numa `UNION` com número o inteiro vira os bytes do texto (`rv UNION ALL SELECT 5` dá `0x35`).
- **`UNION` com `json` e número é aceita** (`js UNION ALL SELECT 5` devolve `nvarchar` com o `5`; o SQL Server recusa). Um `NULL` literal DEPOIS de um `*` na mesma lista do `SELECT` (`SELECT *, NULL ...`) não é reconhecido como sem tipo e impõe `int` ao outro ramo (antes do `*` funciona). `binary`/`varbinary` numa `UNION` com número, `bit` ou GUID dá erro onde o SQL Server converte (`int` com `varbinary(5)` dá 8115 e o SQL Server pega os 4 bytes da direita; `tinyint` com `0x0102` dá 8115 e o SQL Server dá 2; `bit` com `0x00` dá 245; `decimal`, `money` e GUID com binário dão 8114 ou 245); o erro substitui o `0` que a versão anterior devolvia.
- **`DATALENGTH` de `nvarchar` e `nchar` devolve o número de caracteres, não de bytes:** `DATALENGTH(CAST('abc' AS NVARCHAR(10)))` dá `3` (SQL Server: `6`), `DATALENGTH(CAST('ab' AS NCHAR(5)))` dá `5` (SQL Server: `10`) e o mesmo vale para coluna `nvarchar`/`nchar`. O literal `N'abc'` dá `6` certo; `varchar`, `char` e `varbinary` estão certos. Reproduz igual na `v0.1.1`.
- **`HASHBYTES` de `nvarchar`/`nchar` usa 1 byte por caractere, e o hash não bate com o do SQL Server:** `HASHBYTES('SHA2_256', N'senha')` devolve o mesmo valor que `HASHBYTES('SHA2_256', 'senha')` em `varchar` (o SQL Server calcula sobre os bytes UTF-16LE e devolve outro). Um hash de `nvarchar` gravado ou conferido num SQL Server (senha, assinatura, chave) não confere com o calculado no casSQL; o hash de `varchar` confere. É o mesmo defeito de representação que faz `DATALENGTH` de coluna `nvarchar(n)` devolver caracteres. Calcule o hash de `nvarchar` na aplicação. `CAST(... AS VARBINARY)` usa UTF-16LE desde a `0.2.4`.
- **`CONVERT(varchar, ..., 121 | 126 | 127)` de `datetime2(7)` e `datetimeoffset(7)` corta a fração em milissegundos:** `.1234567` sai `.123` (`CONVERT(VARCHAR(40), d7, 121)`, `CONVERT(VARCHAR(40), o7, 127)`); `CAST(d7 AS VARCHAR(40))` e o estilo 0 saem com as 7 casas certas. O valor não guarda a escala do tipo, então o formato com estilo usa 3 casas. Reproduz igual na `v0.1.1`.
- **`time` ou `datetime2` unido a `datetime` mantém a fração completa onde o SQL Server arredonda para 1/300 s** (`time(7)` `10:11:12.3456789` com `datetime` dá `.3456789`; o SQL Server dá `.347`; reproduz igual na `v0.1.1`). **`vector` unido a número dá o erro 529** (`sql_variant` para `int`) onde o SQL Server dá 206 (a `v0.1.0` dava 245; a `v0.1.1` já dava 529), e **`vector` unido a `vector` é anunciado `nvarchar(max)`** (o SQL Server anuncia `vector(n)`); os valores chegam certos.
- **`binário + binário` soma os bytes como número em vez de concatenar, e o valor errado é gravado:** `DECLARE @a varbinary(5) = 0xFF, @b varbinary(5) = 0xA5; SELECT @a + @b` devolve `420` (o SQL Server devolve `0xFFA5`), e `INSERT tb VALUES (0x01 + 0x02)` grava `0x00000003`. Contorno: use `||` (`@a || @b` dá `0xFFA5`) ou `CONCAT`. Reproduz igual na `v0.1.1`.
- **Cursor `LOCAL` e variável de cursor não são desalocados no fim do lote** (nem depois de erro ou cancelamento): o cursor continua visível no lote seguinte (`DECLARE` do mesmo nome dá 16915) e a memória cresce com cursores abertos sem `DEALLOCATE` (3000 lotes de `SET @c = CURSOR FOR SELECT TOP 1000 ...; OPEN @c` levaram o processo de 70 MB a 4 GB). O fim da conexão libera; desde a `0.2.3`, o reset do pool também. Use `DEALLOCATE`. Reproduz igual na `v0.1.1`.
- **`DECLARE @v tipo = <expressão que dá erro>` não declara a variável:** a instrução seguinte que usa `@v` dá 137 (o SQL Server declara `@v` com `NULL` e a seguinte segue). No SMO, ler `Server.Information.Properties` ou `Server.Properties` inteiro dá 2812, porque `xp_getnetname` não existe (`Server.NetName` sozinho funciona). Reproduzem igual na `v0.1.1`.
- **Logins simultâneos atrasam as funções por linha de todas as sessões**, porque a verificação da senha segura um lock que elas também consultam (uma consulta com `UPPER` em 300 linhas foi de 73 para 376 ms com 68 logins/s). Reproduzem igual na `v0.1.1`.
- **Sintaxe aceita onde o SQL Server recusa:** `VECTOR` sem dimensão em `CREATE TABLE` (a coluna vira `varbinary`); `CREATE`/`ALTER FUNCTION` e `PROCEDURE` depois de outra instrução no mesmo lote (o SQL Server dá 111; aqui a definição gravada inclui a instrução anterior); atribuição a variável não declarada (`SET @nd = 1`, `SELECT @nd = 1`; o SQL Server dá 137). Uma expressão com mais de cerca de 256 operandos encadeados (`'a' + 'a' + ...`) dá 8631 na execução, embora o parser aceite até 2000. Reproduzem igual na `v0.1.1`.
- **Literal inteiro acima de 2147483647 é `bigint`, não `decimal`:** `SELECT 2147483649 / 2` devolve `1073741824` (o SQL Server devolve `1073741824.500000`, porque o literal vira `decimal`), e `SQL_VARIANT_PROPERTY(2147483649, 'BaseType')` dá `bigint`. Num `VALUES` com decimal, a escala depende da ordem: `VALUES (12345678901), (0.1234...899)` reserva os 19 dígitos do `bigint` e dá escala 19; na ordem inversa dá 27 (o SQL Server dá `decimal(38,27)` nas duas); `VALUES (0.1234...890), (1)` dá `decimal(38,30)`, onde o SQL Server dá `(38,28)`. Os valores cabem. **Agregado dentro de agregado** (`SUM(SUM(x))`, `PRODUCT(PRODUCT(x))`) dá o erro 195 ("not a recognized built-in function name"), onde o SQL Server dá 130. Reproduzem igual na `v0.1.1`.
- **`JSON_ARRAY` e `JSON_OBJECT` escapam um JSON aninhado como texto:** `JSON_ARRAY('a', JSON_OBJECT('n':'v'))` devolve `["a","{\"n\":\"v\"}"]` onde o SQL Server devolve `["a",{"n":"v"}]`. Os agregados `JSON_ARRAYAGG` e `JSON_OBJECTAGG` já embutem o JSON certo. Reproduz igual na `v0.1.1`.
- **`DATEADD` sobre `datetime` e `smalldatetime` não confere a faixa do tipo:** `DATEADD(year, -500, CAST('2000-01-01' AS datetime))` devolve `1500-01-01` onde o SQL Server dá o erro 517 (gravar o valor numa coluna `datetime` dá o erro 242, sem dado corrompido); o texto do 517 cita `datetime` também para `datetime2` e `smalldatetime`. Literal de texto com fuso (`'2024-01-01T00:00:00+03:00'`) ou com mais de 3 casas nos segundos (`'... 10:00:00.1234'`) é aceito e devolve `datetimeoffset`/`datetime2`; a página do `DATEADD` diz que o SQL Server dá erro. Também `CAST('2024-01-01 10:00:00.1234567' AS DATETIME)` é aceito e corta em `.123` (o SQL Server dá o erro 241). Reproduz igual na `v0.1.1`.
- **Sintaxe:** `RETURN (SELECT ...) UNION ALL SELECT ...` numa função de tabela inline dá o erro 156 (sem parênteses no 1º ramo funciona) e `ALTER DATABASE CURRENT SET ...` procura um banco chamado `current` (erro 911). Reproduzem igual na `v0.1.1`.
- **`CURRENT_DATE` é tratado como identificador, não como palavra reservada:** uma coluna chamada `[current_date]` tem prioridade sobre a função em `SELECT CURRENT_DATE FROM t`; `SELECT [current_date]` sem essa coluna devolve a data (o SQL Server dá 207); `DEFAULT` e `CHECK` com `CURRENT_DATE` ficam guardados como `[CURRENT_DATE]`, e o script dessa definição levado a um SQL Server real referencia uma coluna; `CURRENT_DATE()` com parênteses é aceito (a documentação só define sem parênteses). O mesmo já valia para `CURRENT_TIMESTAMP` na `v0.1.1`. `||` aceita `xml` e `json` como operando (a página do `||` os exclui).
- **`SUM(bit)` e `AVG(bit)` são aceitos** (devolvem `2` e `0.666...`; o SQL Server dá o erro 8117, "operando do tipo bit é inválido"), e `SUM(real)` soma em `real` e dá 8115 quando a soma passa de 3,4e38 (o SQL Server soma em `float`). Sem valor gravado errado. `INFORMATION_SCHEMA.COLUMNS` não tem a coluna `DATETIME_PRECISION` (erro 207) e faltam outras do padrão ANSI; o SMO usa `sys.*`. Reproduz igual na `v0.1.1`.
- **`CHAR(n)` e `BINARY(n)` em `ISNULL` não cortam no tamanho do 1º argumento, e `REAL` não dá erro de faixa:** `ISNULL(char3_col, 'abcdef')` devolve `abcdef` onde o SQL Server devolve `abc`; `ISNULL(varbinary4_col, 0x0102030405060708)` devolve os 8 bytes; `ISNULL(real_col, 1e300)` devolve `Infinity` (o SQL Server dá 232). O valor chega inteiro pelo `SqlClient`, mas o `sqlcmd` (ODBC 17) aborta a leitura com "Error reading column data", e `SELECT ... INTO` grava na tabela nova um valor maior que a coluna que ela mesma criou. Reproduz igual na `v0.1.1`.
- **Literal de `datetimeoffset` sem segundos ou com offset de uma parte só é recusado (erro 241):** `'2026-01-01 10:00 +00:00'`, `'2026-01-01 10:00 -03:00'`, `'2026-01-01 10:00 +0300'`, `'2026-01-01 10:00:00 -03'` e `'... +03'` falham; `'2026-01-01 10:00:00 +00:00'`, `'...00.123 +03:00'`, `'...00+00:00'`, `'...T10:00:00Z'` e `'... +0000'` funcionam. Não grava nada errado (a linha é recusada). No outro sentido, um fuso fora de ±14:00 (`'2024-01-01T00:00:00+23:59'`) é aceito, onde o SQL Server dá 241, e o `sqlcmd` aborta a leitura com "Error reading column data". Reproduz igual na `v0.1.1`.
- **`CAST('' AS DATE)` e `CAST('' AS DATETIME)` diretos dão erro 241** onde o SQL Server devolve `1900-01-01`; dentro de `ISNULL`/`CASE`/`COALESCE` sobre uma coluna de data o `''` já é convertido como o SQL Server. Reproduz igual na `v0.1.1`.
- **`VALUES (1), (CAST('2026-01-01' AS DATE))` anuncia `int` e o valor sai `0`** (o SQL Server devolve `date`, de maior precedência, ou erro 206 com o inteiro); na ordem inversa dá `1970-01-01`. O tipo anunciado de `ISNULL(@i, 'x')` com `@i INT` vem do 2º argumento (`varchar(1)`) e o valor, `12345`, chega inteiro. `VALUES (2.5), (0.123e0)` corta o `float` na escala do decimal da 1ª linha e devolve `.1` (na ordem inversa sai certo), e linhas de `VALUES` com número de colunas diferente são aceitas, com `NULL` nas que faltam (`VALUES (1,2), (3)`; o SQL Server dá o erro 10709). Reproduz igual na `v0.1.1`.
- **Números de erro diferentes do SQL Server, sem efeito no dado:** texto que não converte numa `UNION` com `decimal`, `float` ou `money` dá 245 (o SQL Server dá 8114 nos dois primeiros e 235 no `money`; `VALUES` já dá 8114), e a mensagem diz `varchar` também para `N'abc'`; `CAST('NaN' AS FLOAT)` e `'inf'` dão 8115 onde o esperado é 8114. Reproduz igual na `v0.1.1`.
- **`vector` vindo do cliente em formato binário aceita `NaN`, infinito e 0 dimensões** (`INSERT t VALUES (0xA9010100000000000000C07F)` grava `[NaNe+000]`; `VECTOR_NORM(v, 'norminf')` devolve `0.0`), onde o texto (`'[NaN]'`) é recusado; o valor gravado não volta a ser lido como vetor. Reproduz igual na `v0.1.1`.
- **Mistura de texto e número em `CASE`, `COALESCE` e `IIF` decide o tipo pela primeira linha:** com número na primeira linha, texto que não converte dá 245 (como o SQL Server); com texto na primeira linha (`CASE WHEN k = 1 THEN 'abc' ELSE 2 END`) a coluna sai texto e o `2` chega como `'2'`, onde o SQL Server dá 245 (a precedência de tipos faz o resultado ser `int`). Não perde dado. `CAST(1.5 AS MONEY) + ''` dá 8114 onde o SQL Server dá `1.50`. Reproduz igual na `v0.1.1`.
- **`SELECT ... INTO`:** a coluna calculada nasce `decimal(38, s)` (o SQL Server cria a precisão que a regra de tipos calcula: `decimal(23,2)` para `d * 1000` com `d` `decimal(18,2)`), e um resultado sem linhas cria a coluna como `nvarchar(max)` (`SUM`/`MAX`/`MIN` sobre conjunto vazio também são anunciados `nvarchar`, e `ISNULL(agregado, literal)` sobre conjunto vazio sai com o tipo do literal, não do agregado: `ISNULL(SUM(d), 0)` anuncia `int` e `ISNULL(MAX(data), '1900-01-01')` anuncia `nvarchar`, onde o SQL Server anuncia `decimal(38,2)` e `date`; o valor está certo); `INSERT` posterior guarda texto e o `ORDER BY` ordena como texto (`1234567890120.00` antes de `2280.00`). Na `v0.1.1` a coluna calculada nascia com a precisão da primeira linha e o valor era gravado cortado.
- **DDL e `SELECT ... INTO` dentro de procedure usam a permissão do dono da procedure:** um usuário com só `GRANT EXECUTE` numa procedure de `dbo` cria tabelas por ela (`CREATE TABLE`, `SELECT ... INTO`, também com `UNION`). O SQL Server confere a DDL com a permissão de quem chama (o encadeamento de propriedade não vale para DDL) e dá o erro 262; fora da procedure o mesmo usuário recebe 262 também aqui. Não dê `EXECUTE` numa procedure que cria objetos a quem não pode criá-los. Reproduz igual na `v0.1.1`; a forma com `UNION` é desta versão (na `v0.1.1` ela não criava a tabela, por causa do defeito do `SELECT ... INTO ... UNION` corrigido nesta versão).
- **`ALTER DATABASE`, `RECONFIGURE` e `KILL` dentro de uma procedure usam a permissão do dono:** um login com só `EXECUTE` numa procedure de `dbo` que roda `ALTER DATABASE ... SET RECOVERY SIMPLE`, `RECONFIGURE` ou `KILL` executa o comando. Fora da procedure o mesmo login recebe 5011, 5812 e 6102, e o SQL Server também confere a permissão de quem chama dentro dela. Só dê `EXECUTE` em procedure que você aceita que rode com a permissão do dono. Reproduz igual na `v0.1.1`, que não conferia nenhum dos três, nem fora da procedure.
- **Limites das correções de 2026-12-12 (anteriores à `0.2.0`):** `ALTER TABLE #t` faz `ADD`/`DROP` de coluna e de constraint, mas `ALTER COLUMN`, `CHECK/NOCHECK CONSTRAINT` e `REBUILD` em `#temp` ainda dão 208. `DROP INDEX` em `#temp` dá 3701, e com `IF EXISTS` responde sucesso sem remover o índice; para trocá-lo, recrie a tabela. `CREATE` e `DROP PROCEDURE` de uma `#procedure` não são desfeitos pelo `ROLLBACK`. CTE como alvo de `UPDATE`/`DELETE` vale para CTE de uma tabela só; com join, `TOP`, `DISTINCT` ou `GROUP BY` dá 4405, e o `WHERE` do comando usa os nomes da tabela base. Em `UPDATE t SET @v = coluna = expressão` a expressão é calculada duas vezes, então `NEWID()` e `RAND()` dão valores diferentes na coluna e na variável. A visibilidade de metadados filtra `sys.*`, `INFORMATION_SCHEMA`, `OBJECT_DEFINITION`, `sp_helptext`, `sys.dm_exec_*`, `sysprocesses` e `sp_who`, mas `OBJECT_ID()`, `sp_help`, `sp_tables` e `sp_columns` ainda mostram o objeto, e o texto de um trigger em `sys.sql_modules` segue o nome do trigger, não o da tabela.
- **`DATEADD` com texto vazio ou só com a hora dá o erro 241** (`DATEADD(day, 1, '')` e `DATEADD(hour, 1, '10:00')`; o SQL Server devolve `1900-01-02` e `1900-01-01 11:00`), e o resultado de `DATEADD` sobre texto, `datetime` e `smalldatetime` é anunciado `datetime2` (o SQL Server anuncia `datetime` ou o tipo da entrada; o valor está certo). Reproduz igual na `v0.1.1`.
- **`CASE`, `IIF` e `COALESCE` com decimais cuja soma de dígitos passa de 38 dão o erro 8115** (`CASE ... THEN 12345678901234567890123456789.5 ELSE 0.123456789012 END`; o SQL Server reduz a escala e devolve `decimal(38,9)`). Reproduz igual na `v0.1.1`.
- **Conversão para texto com formato diferente do SQL Server em alguns tipos:** `CAST(CAST(1.5 AS MONEY) AS VARCHAR)` dá `1.5000` (SQL Server: `1.50`), `CAST(1e10 AS VARCHAR)` dá `1e+10` (`1e+010`), `time` sai sem completar a fração (`10:11:12.5`; SQL Server: `10:11:12.5000000`) e `datetimeoffset` sai sem a fração. `CONCAT` e `||` herdam essas diferenças. Reproduz igual na `v0.1.1`.
- **`JSON_QUERY` e `JSON_OBJECT` podem reordenar as chaves de um JSON aninhado e perdem precisão em inteiros grandes** (`12345678901234567890123` vira `1.2345678901234568e+22`). Reproduz igual no código anterior a esta versão (commit `28816a7`).
- **`SELECT ... INTO` de coluna `vector(n)` cria a coluna como `varbinary`** (`sys.columns` mostra `varbinary` com `max_length` 20 para `vector(3)`); o valor é copiado e lido certo. Reproduz igual na `v0.1.1`.
- **`ROLLBACK` não desfaz `SELECT ... INTO`:** `BEGIN TRAN; SELECT a INTO dbo.t FROM ...; ROLLBACK` deixa a tabela `t` criada e com as linhas (o `CREATE TABLE` é desfeito). Reproduz igual na `v0.1.1`; a forma com `UNION` é desta versão, porque antes a união não criava a tabela.
- **`INTO` entre parênteses no 1º ramo, dentro de uma CTE ou de uma tabela derivada é ignorado sem erro:** `(SELECT a INTO dbo.t FROM src) UNION ALL SELECT 9` devolve as linhas e não cria a tabela (a permissão segue a mesma regra, então não há contorno). Reproduz igual na `v0.1.1`.
- **`IDENT_CURRENT` devolve o valor para quem não tem permissão na tabela** (a documentação diz que, sem permissão, pode vir `NULL`). Reproduz igual na `v0.1.1`.
- **Banco gravado pela `v0.1.1` com nível de compatibilidade fora de 100 a 170** (ela aceitava 90 e 180) mantém esse nível ao abrir e no `RESTORE`; o SQL Server leva o nível abaixo do mínimo para 100. Corrija com `ALTER DATABASE ... SET COMPATIBILITY_LEVEL`.
- **Propriedades e procedimentos de sistema:** no Windows `SERVERPROPERTY('PathSeparator')` devolve `/` (o SQL Server devolve `\`); `LicenseType` devolve `NULL` (o SQL Server devolve `DISABLED`); `IsExternalGovernanceEnabled`, `IsServerSuspendedForSnapshotBackup` e `SuspendedDatabaseCount` devolvem `NULL` em vez de 0; `sp_server_info` devolve só `DBMS_NAME` e `DBMS_VER`, com texto do casSQL, e ignora `@attribute_id`. `PRINT` de `nvarchar` acima de 4000 caracteres e `RAISERROR` com severidade até 10 não são cortados como no SQL Server. Reproduzem igual na `v0.1.1`.
- **`CASE`, `COALESCE` e `IIF` com tipos diferentes entre os ramos anunciam o tipo de um ramo e não convertem os valores dos outros:** o cliente lê um valor errado e o `SELECT INTO` grava o valor bruto, de modo que a leitura e a tabela divergem (`CASE .. THEN CAST(255 AS TINYINT) ELSE CAST(123.45 AS DECIMAL(5,2)) * 1000 END` cria `tinyint` com `123450.00`; `int` 2147483647 com `smallmoney` é lido `-1.0000`; `bit` com `decimal` é lido `0` e gravado `1`; `datetime` com `datetimeoffset` perde o fuso na leitura). A `UNION` não tem o defeito (o tipo vem dos tipos declarados dos ramos). `decimal(38,38)` com `bit` num desses ramos também quebra a leitura. Use `CAST` explícito em todos os ramos. Reproduz igual na `v0.1.1`.
- **`JSON_ARRAY` e `FOR JSON` de `decimal` passam por `float`:** `JSON_ARRAY(CAST(1234567890123456.78 AS DECIMAL(18,2)))` dá `[1234567890123456.8]` e `FOR JSON PATH` faz igual; os agregados `JSON_ARRAYAGG`/`JSON_OBJECTAGG` mantêm todos os dígitos. Reproduz igual na `v0.1.1`.
- **`CASE`/`COALESCE`/`IIF` de `varchar(8000)` com `nvarchar` cria pelo `SELECT INTO` uma coluna `nvarchar` com `max_length` 16000**, tamanho que não existe (a `UNION` já cria `nvarchar(max)`), e `SELECT c INTO t FROM (VALUES (NULL), (NULL)) v(c)` cria a coluna `sql_variant`. Reproduzem igual na `v0.1.1`.
- **Numa `UNION`, coluna declarada `decimal(38, s)` não reserva os próprios dígitos inteiros:** `d DECIMAL(38,30)` unida a `CAST(0.1 AS DECIMAL(38,38))` cria pelo `SELECT INTO` `decimal(38,37)`, que recusa (8115) valores que a coluna de origem aceita; o SQL Server cria `decimal(38,30)`. Os valores da própria união cabem. Desta versão (antes o próprio `SELECT` dava 8115).
- **JSON (`FOR JSON`, `JSON_ARRAY`, `JSON_ARRAYAGG`) escreve binário em hexadecimal e data/hora com espaço:** `0xCAFE` sai `"cafe"` (o SQL Server usa base64, `"yv4="`) e `datetime` sai `"2024-01-02 03:04:05"` (o SQL Server usa `T`). Reproduz igual na `v0.1.1`.
- **`DATEADD` devolve escala 7** para `datetime2(3)`, `time(2)` e `datetimeoffset(3)` e não arredonda `datetime` para 1/300 s (o exemplo da documentação dá `.110`; aqui `.1110000`); aceita `microsecond` e `nanosecond` em `datetime` e `smalldatetime` (a documentação recusa) e não arredonda `smalldatetime` para o minuto. **`NCHAR` de meio par substituto** (`NCHAR(0xD83D)`) devolve `NULL`. Reproduzem igual na `v0.1.1`.
- **`ERROR_MESSAGE()` não corta a mensagem:** um 245 que cita um texto de 40 mil caracteres dá `LEN(ERROR_MESSAGE())` = 40072 (o SQL Server devolve `nvarchar(4000)`), e `RAISERROR` acima de 2047 caracteres chega inteiro ao `CATCH`. Reproduz igual na `v0.1.1`.

O que está `PARTIAL` ou `UNSUPPORTED` comando a comando fica na [Matriz de Compatibilidade](docs/MATRIZ_COMPATIBILIDADE.md).

### `RESTORE` recusado por página danificada

Vale só até a `0.2.1` (a `0.2.2` corrige); na `0.2.0` estes passos não funcionam. Uma página danificada de linha grande (mais de 7.000 bytes) impede o `RESTORE` de qualquer banco com "Páginas inválidas no staging do RESTORE" (erro 824), mesmo depois de apagar a tabela. Para liberar:

1. Copie a pasta de dados, com o servidor parado.
2. Inicie o servidor e apague com `DROP TABLE`, fora de transação, a tabela ilegível. O erro do `RESTORE` não diz qual é: o nome está no `cassql.log` ("Página ilegível depois da queda") e no erro 824 de quem a consulta. As linhas dela só voltam de um backup.
3. Desconecte os programas e grave uma linha em qualquer outra tabela.
4. Encerre à força o `cassql.exe`, pelo PID. As transações abertas nesse momento são desfeitas. A parada normal não serve: só a abertura depois de uma queda limpa essas páginas. No serviço instalado, num PowerShell de administrador:
   ```powershell
   $servico = (Get-CimInstance Win32_Service -Filter "Name='casSQL'").ProcessId
   Get-CimInstance Win32_Process -Filter "Name='cassql.exe' AND ParentProcessId=$servico" | Select-Object ProcessId, CommandLine
   taskkill /F /PID <ProcessId mostrado acima>
   ```
   Não use o PID que o `services.msc` ou o `sc queryex` mostram: é o do `cassql-service.exe` (WinSW), e não o do banco.
5. O serviço instalado volta sozinho em cerca de 5 s (10 s e 30 s, se já caiu antes no mesmo dia). Fora do serviço, inicie o servidor. Confira com `DBCC CHECKDB` e repita o `RESTORE`.

---

## Compilar a partir do código-fonte

**Pré-requisitos:**

- [Rust estável](https://rustup.rs/) (Edition 2021).
- `cmake` e compilador C/C++ (usados pelo `aws-lc-sys`, dependência do `rustls`). No Windows: Visual Studio Build Tools com "Desenvolvimento para desktop com C++".

```bash
git clone https://github.com/cas1260/casSQL.git
cd casSQL
cargo build --release --locked -p cassql-server -p cassql-cli -p cassql-installer -p casstudio
```

Os binários saem em `target/release/`.

### Gerar os instaladores localmente

Cada script compila os quatro binários, monta a árvore de instalação e grava os pacotes em `dist/` (pasta ignorada pelo Git). Use `--skip-build` / `-SkipBuild` para reaproveitar binários já compilados.

| Sistema | Comando | Requisitos | Saída |
| :--- | :--- | :--- | :--- |
| Windows | `.\install\packaging\build-windows.ps1 -Version 0.2.8` | [Inno Setup 6](https://jrsoftware.org/isdl.php) (`winget install -e JRSoftware.InnoSetup`). Sem ele, gera um self-extractor simples. | `.exe`, `.zip` |
| Linux | `install/packaging/build-linux.sh --version 0.2.8 --arch amd64` | `dpkg-deb`; `rpmbuild` opcional | `.deb`, `.rpm`, `.tar.gz` |
| macOS | `install/packaging/build-macos.sh --version 0.2.8 --arch universal` | Xcode Command Line Tools (`hdiutil`, `pkgbuild`, `lipo`) | `.dmg`, `.pkg` |
| `.dmg` fora do macOS | `install/packaging/build-dmg.sh --payload <pasta-com-binários-darwin>` | `xorriso` | `.dmg` (sem assinatura) |

Detalhes, assinatura e notarização no macOS: [`install/packaging/README.md`](install/packaging/README.md).

---

## Estrutura do repositório

Uma consulta atravessa o motor nesta ordem:

```text
cliente (SSMS, sqlcmd, driver)
   │  TCP / TLS
   ▼
cassql-net ──► cassql-tds ──► cassql-exec ──► cassql-sql-lexer / cassql-sql-parser
 conexões       pacotes e       sessões e        │
 e limites      tokens TDS      execução         ├─► cassql-plan, cassql-funcs
                                                 ├─► cassql-catalog ──► cassql-storage (páginas de 8 KB)
                                                 ├─► cassql-txn (locks, MVCC) e cassql-wal (durabilidade)
                                                 └─► cassql-auth, cassql-backup, cassql-agent, cassql-admin
```

```text
casSQL/
├── crates/                     Bibliotecas do motor (21) + servidor
│   ├── cassql-server/          Binário `cassql` (entrada, CLI, logs)
│   ├── cassql-net/             Servidor TCP/TLS, limites de conexão, timeouts
│   ├── cassql-tds/             Protocolo MS-TDS (PreLogin, Login7, Batch, RPC, tokens)
│   ├── cassql-sql-lexer/       Tokenizador T-SQL (inclui GO)
│   ├── cassql-sql-parser/      AST de DDL/DML/DQL/procedural/backup
│   ├── cassql-sql-bind/        Resolução semântica de nomes e tipos
│   ├── cassql-plan/            Plano lógico/físico e cache de planos
│   ├── cassql-exec/            Executor (Engine, sessões, relacional e procedural)
│   ├── cassql-funcs/           Funções nativas (string, math, data, JSON, XML, PARSE, expressões regulares, funções novas do 2025)
│   ├── cassql-types/           SqlValue, SqlType, Decimal38, datas, json, vector, collations
│   ├── cassql-catalog/         Catálogo multi-database, views sys.* e INFORMATION_SCHEMA
│   ├── cassql-storage/         Páginas 8 KB, Buffer Pool LRU, heap, B-Tree, LOB
│   ├── cassql-wal/             Write-Ahead Log e recuperação ARIES
│   ├── cassql-txn/             Transações, locks, deadlocks, MVCC
│   ├── cassql-auth/            Logins, PBKDF2, RBAC, lockout, auditoria
│   ├── cassql-crypto/          AES-256-GCM, SMK/DMK, chaves, certificados
│   ├── cassql-backup/          .bak do casSQL (MTF 1.0) e leitor de .bak e .mdf do SQL Server
│   ├── cassql-agent/           SQL Agent (jobs, agendas, alertas, operadores)
│   ├── cassql-admin/           sp_configure, DBCC CHECKDB, sp_help*, sp_who
│   ├── cassql-diag/            DMVs e diagnóstico
│   ├── cassql-platform/        Integração com SO (fsync, systemd, launchd, serviço Windows)
│   └── cassql-core/            Erros, configuração, IDs, níveis de isolamento
├── tools/cassql-cli/           Binário `cassql-cli`
├── tools/unicode-gen/          Gerador (Python) das tabelas Unicode 15.1 do motor de regex; fora do build
├── install/
│   ├── cassql-installer/       Binário `cassql-installer` (GUI + CLI)
│   └── packaging/              Scripts de empacotamento (.exe, .dmg, .pkg, .deb, .rpm)
├── casStudio/                  Binário `casstudio` (backend Rust + UI em ui/)
├── docs/                       Arquitetura, compatibilidade, operação, auditoria
├── .github/workflows/          ci.yml (testes) e release.yml (builds e Releases)
├── Dockerfile, docker-compose.yml, .env.example
├── config.example.json         Modelo de configuração do servidor
├── run.ps1                     Compila e inicia o servidor no Windows (desenvolvimento)
└── dist/                       Pacotes gerados localmente (ignorado pelo Git)
```

Arquitetura em camadas: [`docs/ARQUITETURA.md`](docs/ARQUITETURA.md).

---

## Como contribuir

### Ciclo de desenvolvimento

```bash
cargo build --workspace
cargo test --workspace --locked                               # o CI usa RUSTFLAGS="-D warnings"
cargo clippy --workspace --all-targets --locked -- -D warnings
node casStudio/ui/tests/run.mjs                               # testes da UI do casStudio (Node.js)
```

O CI ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)) roda Clippy e testes em Windows, macOS e Linux a cada push ou pull request para `main`.

- **Teste instável no macOS.** `granular_lock_manager_parallel_independent_rows` (`cassql-txn`) mede tempo de relógio e falhou no runner macOS do CI em 2026-12-02, com Linux e Windows passando. Se só ele falhar no seu PR, rode de novo antes de procurar a causa na sua mudança.
- **`rustfmt` ainda não é obrigatório.** A maior parte dos arquivos diverge do formato e o CI só informa. Não rode `cargo fmt --all` junto com uma mudança de código: o diff vira ruído.
- **Oito testes ficam ignorados:** um é o logon Windows real com TLS (`windows_sspi_roundtrip_with_tls`, exige `CASSQL_TEST_WINDOWS_CERT`/`KEY`/`CA`), dois são medições de desempenho do motor de regex (rode em release com `--ignored`) e cinco dependem de arquivos reais do SQL Server, que não estão no repositório. Estes leem as pastas indicadas em `CASSQL_BAK_FIXTURES` (backups) e `CASSQL_MDF_FIXTURES` (arquivos de dados):

  ```bash
  CASSQL_BAK_FIXTURES=/caminho/dos/bak cargo test -p cassql-backup --test ms_bak_fixtures -- --ignored
  ```

- **Para editar a UI do casStudio sem recompilar**, sirva os arquivos direto do disco: `CASSTUDIO_UI_DIR=casStudio/ui cargo run -p casstudio`.

### Onde mexer

| Quero... | Onde |
| :--- | :--- |
| Suportar uma nova sintaxe T-SQL | `cassql-sql-lexer` (tokens), `cassql-sql-parser` (AST), `cassql-exec` (execução) |
| Adicionar uma função nativa (`FORMAT`, `STRING_AGG`...) | `cassql-funcs` |
| Adicionar uma view `sys.*` ou DMV | `cassql-catalog` / `cassql-diag` |
| Adicionar uma stored procedure de sistema (`sp_*`) | `cassql-admin` (ou `cassql-agent` para `msdb`) |
| Corrigir compatibilidade com um driver ou ferramenta | `cassql-tds` (tokens) e `cassql-net` (sessão) |
| Melhorar armazenamento ou desempenho de I/O | `cassql-storage`, `cassql-wal` |
| Ler mais coisas de um `.bak` ou `.mdf` do SQL Server | `cassql-backup` (`msbak.rs`, `mdf_reader.rs`) e `cassql-exec` (`attach.rs`) |
| Melhorar o Studio | `casStudio/src` (backend) e `casStudio/ui` (interface); donos de cada arquivo em [`casStudio/README.md`](casStudio/README.md) |
| Mudar o instalador ou os pacotes | `install/cassql-installer`, `install/packaging` |

Compare sempre o comportamento com o SQL Server real: mesma saída, mesmos códigos de erro (`Msg`, `Severity`, `State`). Os melhores pontos de partida são os [Problemas conhecidos](#problemas-conhecidos) e o que está `PARTIAL` na [Matriz de Compatibilidade](docs/MATRIZ_COMPATIBILIDADE.md).

### Enviar a mudança

1. Faça um fork e crie um branch (`feat/minha-melhoria` ou `fix/descricao`).
2. Escreva o teste junto com a mudança.
3. Rode `cargo test` e `cargo clippy` como acima.
4. Registre a mudança no topo do [`CHANGELOG.md`](CHANGELOG.md), na seção `## [Não lançado]`.
5. Abra o pull request usando o template do repositório.

Convenções completas: [`CONTRIBUTING.md`](CONTRIBUTING.md). Vulnerabilidades: siga [`SECURITY.md`](SECURITY.md) e **não** abra issue pública.

---

## Publicar uma nova versão

A release sai de uma tag:

1. Atualize a versão em `Cargo.toml` (`[workspace.package] version = "X.Y.Z"`) e rode `cargo build` para atualizar o `Cargo.lock`.
2. No [`CHANGELOG.md`](CHANGELOG.md), renomeie `## [Não lançado]` para `## [X.Y.Z] - AAAA-MM-DD` e abra um `## [Não lançado]` vazio acima.
3. Neste README, atualize a [Situação atual](#situação-atual), os links de [Downloads](#downloads), com os dois instaladores de cada sistema (o completo e o só do casStudio), e tire as marcas de "não lançado".
4. Faça o commit e envie para `main`. Espere o CI ficar verde.
5. Crie e envie a tag:

   ```bash
   git tag vX.Y.Z
   git push origin vX.Y.Z
   ```

O workflow [`release.yml`](.github/workflows/release.yml) então:

- compila os binários para Windows x64, Linux x64, macOS Intel e macOS Apple Silicon;
- gera os instaladores `.exe`, `.dmg`/`.pkg` (universal), `.deb`, `.rpm` e `.tar.gz` em runners nativos, do casSQL completo e só do casStudio;
- consolida o `SHA256SUMS.txt` e confere todos os hashes;
- publica tudo nas Releases do repositório onde o workflow rodou, com notas geradas a partir dos commits.

O passo de publicação depende de **todos** os builds: se um alvo falhar, nada é publicado automaticamente. Foi o que aconteceu na `v0.1.0`, em que o alvo Apple Silicon não conseguiu um runner.

Tags com hífen (`vX.Y.Z-beta.1`, `vX.Y.Z-rc.1`) são publicadas como **pré-release**.

Se a release da tag já existir (publicada ou rascunho, criada antes com pacotes validados à mão), o workflow não substitui nenhum arquivo. Foi o caso da `0.2.0`, publicada com os pacotes gerados e validados fora do `release.yml`.

Se a consulta às releases falhar (rede, autenticação, API), a publicação para com erro, sem criar release.

Para assinar os pacotes macOS, cadastre o secret `CASSQL_CODESIGN_ID` (ex.: `Developer ID Application: SUA EMPRESA (TEAMID)`) em **Settings → Secrets and variables → Actions**. Sem ele, os pacotes macOS saem sem assinatura.

---

## Documentação

| Documento | Conteúdo |
| :--- | :--- |
| [`docs/ARQUITETURA.md`](docs/ARQUITETURA.md) | Camadas, fluxo MS-TDS, storage, WAL ARIES e catálogo dos crates |
| [`docs/MATRIZ_COMPATIBILIDADE.md`](docs/MATRIZ_COMPATIBILIDADE.md) | Compatibilidade T-SQL, drivers, plataformas e placar dos 462 comandos |
| [`docs/SERVICE_BROKER.md`](docs/SERVICE_BROKER.md) | Service Broker (desde a `0.2.4`) |
| [`docs/CLR.md`](docs/CLR.md) | Rotinas CLR em C# (desde a `0.2.4`) |
| [`docs/LEDGER.md`](docs/LEDGER.md) | Ledger, o Livro-Razão (desde a `0.2.4`) |
| [`docs/OPERACAO_E_RESTORE.md`](docs/OPERACAO_E_RESTORE.md) | Operação, Docker, CLI, serviços, backup/restore e troubleshooting |
| [`docs/RELATORIO_AUDITORIA.md`](docs/RELATORIO_AUDITORIA.md) | Relatório técnico da auditoria de 2026-11 |
| [`install/README.md`](install/README.md) | `cassql-installer` (GUI e CLI) e arquivos gerados por SO |
| [`install/packaging/README.md`](install/packaging/README.md) | Geração dos instaladores, assinatura e notarização |
| [`casStudio/README.md`](casStudio/README.md) | cas Management Studio: layout, API HTTP e contrato da UI |
| [`SECURITY.md`](SECURITY.md) | Política de segurança e hardening |
| [`CONTRIBUTING.md`](CONTRIBUTING.md) | Como compilar, testar e contribuir |
| [`CODE_OF_CONDUCT.md`](CODE_OF_CONDUCT.md) | Código de conduta (Contributor Covenant v2.1) |
| [`CHANGELOG.md`](CHANGELOG.md) | Histórico de versões |

---

## Licença

Distribuído sob a **Licença MIT**. Veja [`LICENSE`](LICENSE).

`Copyright (c) 2026 casSQL Team`

---

## Autor

**Cleber Almeida Soares** · [cas1260@gmail.com](mailto:cas1260@gmail.com)
