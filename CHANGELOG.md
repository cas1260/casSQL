# Changelog

Todas as alterações relevantes do **casSQL** serão documentadas neste arquivo.

O formato segue [Keep a Changelog](https://keepachangelog.com/pt-BR/1.1.0/) e o projeto adota [Versionamento Semântico](https://semver.org/lang/pt-BR/).

---

## [0.2.8] - 2027-01-01

### Adicionado

- `RESTORE` de backup do SQL Server 2016, 2019, 2022 e 2025 com compressão (MS_XPRESS), além do sem compressão.
- `RESTORE` de backup do SQL Server feito com o banco em uso. O log contido no backup é aplicado: transação confirmada entra, e a não confirmada fica de fora.
- `RESTORE` de backup do SQL Server gravado em vários arquivos: `RESTORE DATABASE ... FROM DISK = 'a.bak', DISK = 'b.bak'`, em qualquer ordem.
- `RESTORE` de backup diferencial do SQL Server: o completo `WITH NORECOVERY` e depois o diferencial `WITH RECOVERY`. O banco fica em `RESTORING` entre os dois, inclusive depois de reiniciar o servidor.
- O `RESTORE` do SQL Server traz também tabelas com compressão `ROW` e `PAGE`, chaves primárias e estrangeiras, `UNIQUE`, índices, `DEFAULT`, `CHECK`, views, procedures, funções, gatilhos, sequences, sinônimos e tipos. O que não é importado aparece na mensagem do comando, com nome e motivo.
- Criar e alterar tabelas pelo designer do SSMS 19.2 e 20.2, inclusive quando a alteração recria a tabela com dados.
- `ROWVERSION` (`timestamp`) recebe um valor novo a cada `INSERT` e `UPDATE`. No cluster Raft a coluna continua sem valor.

### Alterado

- O servidor informa a versão `16.0.1000.6` ao SSMS 19 e 20, porque o designer deles recusa servidores 17.x. Os demais clientes continuam recebendo `17.0.1000.7`.
- `RESTORE` de backup do SQL Server: os índices são montados depois dos dados, com uma gravação só no fim. O comando deixa de ficar mais lento por causa dos outros bancos do servidor.
- `RESTORE` de backup do SQL Server: arquivo danificado, cortado, criptografado ou de outro conjunto é recusado, e o banco existente fica intacto. Arquivo faltando retorna 3132, e diferencial de outra base, 3136.
- Se o servidor cair no meio do `RESTORE` de um backup do SQL Server, o banco incompleto é removido na abertura seguinte, e o banco antigo continua como estava.
- `CREATE DATABASE ... FOR ATTACH` recusa arquivos do SQL Server que dependem do log, em vez de importar dados incompletos ou não confirmados (1813). Bancos desanexados, `OFFLINE` ou de um servidor parado normalmente continuam aceitos.
- `FOR ATTACH` recusa `.mdf` ou `.ndf` incompleto (5172), arquivos de bancos ou de momentos diferentes, quando a diferença é detectada (5173), e bancos com TDE (33111).
- Views restauradas de um backup do SQL Server mostram o `CREATE VIEW` original em `sys.sql_modules`, `OBJECT_DEFINITION` e `sp_helptext`.
- `sys.partitions` traz uma linha por heap ou índice, como no SQL Server.

### Corrigido

- `RESTORE` de backup do SQL Server feito com o banco em uso podia entrar com a contagem de linhas errada, sem aviso.
- `RESTORE` de backup do SQL Server com mais de um `DISK` lia só o primeiro arquivo, sem aviso.
- `RESTORE` de backup do SQL Server com TDE criava um banco sem tabelas, em vez de recusar.
- `FOR ATTACH` de um `.mdf` incompleto podia criar um banco sem tabelas, sem erro.
- Backups do SQL Server 2022 e 2025 sem tabelas Ledger eram recusados como se tivessem.
- `INSERT` em tabela com `ROWVERSION NOT NULL` retornava 515.
- Data e hora nos formatos `20200102 03:04:05.678` e `JAN 01 2008 00:00AM` retornava 241.
- `EXEC` e `OBJECT_ID` não encontravam objetos com `]` ou ponto no nome.
- Queda do servidor no fim de um `RESTORE ... WITH REPLACE` de backup do SQL Server podia deixar o banco restaurado com um nome provisório, ou um banco a mais.
- `INSERT` com `IDENTITY_INSERT ON` regravava o catálogo a cada linha. Recriar pelo SSMS uma tabela de 50 mil linhas caiu de 92 para 2,4 segundos no teste.
- Cancelar um `INSERT`, `UPDATE`, `DELETE` ou `TRUNCATE TABLE` grande só tinha efeito depois de gravar todas as linhas. Agora a gravação para na linha seguinte e é desfeita.
- `OBJECT_SCHEMA_NAME` retornava `dbo` para objetos de outros esquemas.
- Coluna calculada com `decimal` e literal inteiro, como `Saldo * 2`, recebia precisão maior que a do SQL Server. A correção vale para colunas novas, fora do cluster Raft.

### Atenção ao atualizar

- Pare o servidor e copie a pasta de dados antes de atualizar.
- **Refaça com a 0.2.8 os `RESTORE` de backups do SQL Server feitos com a 0.2.7 ou anterior,** se o banco de origem estava em uso durante o backup. Eles podiam entrar com a contagem de linhas errada, sem aviso.
- Confira os bancos anexados com `FOR ATTACH` na 0.2.7 ou anterior. Um `.mdf` incompleto podia entrar sem nenhuma tabela.
- Script que soma `sys.partitions.rows` precisa filtrar `index_id IN (0, 1)`. Sem o filtro, cada índice é contado, como no SQL Server.

### Limites

- Backup do SQL Server com compressão ZSTD, criptografado (`WITH ENCRYPTION`) ou de banco com TDE é recusado. Banco com tabelas Ledger também.
- Tabelas em memória e tabelas com índice columnstore clusterizado não são importadas. Índices columnstore, XML, espaciais e de views também não.
- `geography`, `geometry` e `hierarchyid` entram como binário. `sql_variant` perde o tipo declarado de alguns valores, e XML no formato binário entra como bytes.
- Usuários, papéis, permissões e propriedades estendidas não são importados. Coluna com máscara de dados entra sem a máscara, com aviso.
- Backup com log de tabela em memória é recusado com 3013. É o caso dos arquivos `WideWorldImporters-Full` e `AdventureWorks2016_EXT`, da Microsoft. Eles só entram com `CONTINUE_AFTER_ERROR`, que não aplica o log e pode trazer dados inconsistentes.
- `RESTORE LOG`, `STANDBY` e `STOPAT` sobre backup do SQL Server, FILESTREAM e `RESTORE` de backup do SQL Server no cluster Raft não são suportados.
- Módulos criados com `ANSI_NULLS` ou `QUOTED_IDENTIFIER` em `OFF` entram só com um aviso: o casSQL não tem essas opções por módulo.
- `NORECOVERY` com `REPLACE` deixa o banco existente sem acesso até o fim do `RESTORE`. Mantenha os arquivos do backup completo no lugar até lá.
- Copiar dados pelo SMO (`TransferData`) retorna 102. Só a estrutura é copiada.
- O SSMS 19 e o 20 mostram o nível de compatibilidade 170 como 160.
- `FOR ATTACH`: um `.ndf` mais velho que o `.mdf` pode ser aceito quando só linhas mudaram, com dados desatualizados. Nos casos testados, o SQL Server também aceita. Copie todos os arquivos juntos, com o banco desanexado.
- `FOR ATTACH`: em arquivos anteriores ao SQL Server 2016, a falta do desligamento normal gera um aviso, e não o erro 1813. Não houve teste com arquivos do 2012 nem do 2014.

## [0.2.7] - 2026-12-31

### Adicionado

- Cluster Raft: T-SQL ampliado na porta `rw`. Procedures, views, funções, gatilhos, `MERGE`, `OUTPUT`, gravação com `SELECT` e junção, cursores, tabelas temporárias, `TRY`/`CATCH` e lotes com várias gravações. O líder executa, e os outros nós recebem as linhas alteradas.
- Cluster Raft: chamadas RPC de procedures pelo nome, com parâmetros de saída, e `setAutoCommit(false)` do JDBC.
- Grupo de disponibilidade: `CREATE`, `ALTER` e `DROP AVAILABILITY GROUP`, com `JOIN`, failover manual, ouvinte e rota de leitura por `ApplicationIntent=ReadOnly`.
- casStudio: o painel Always On cria e exclui o grupo, adere nós e faz failover.
- Troca do certificado de um nó que entrou por reposição sem mudar o ID, com `cassql_rotate_raft_leaf`.
- Reposição de nó com líder que também entrou por reposição, com `replacement_voters`.
- A conversão de um servidor existente leva procedures, views, gatilhos, funções, sequências, sinônimos, tipos e esquemas.

### Alterado

- Cluster Raft: conflito de escrita espera a trava, conforme `SET LOCK_TIMEOUT`, em vez de retornar 1222 imediatamente.
- Cluster Raft: o nó remove sozinho as cópias antigas do motor. Não há mais o limite de três gerações.

### Corrigido

- Cluster Raft: ao pedir a parada de todos os nós juntos, o último costumava recusar por falta de maioria e continuava no ar. Sem transação nem gravação pendente, agora ele para e se recupera ao ser religado.
- Cluster Raft: uma leitura em um seguidor podia esperar até 8 segundos por um líder que caiu e retornar 976, mesmo com outro já eleito.
- Diagnósticos: `sys.dm_exec_query_stats` guardava a senha escrita em comandos como `CREATE LOGIN`. O texto desses comandos agora é omitido. Em SQL dinâmico, a senha ainda pode aparecer se o comando for montado em variáveis ou com a palavra `PASSWORD` dividida.
- `READPAST` podia falhar por causa do valor ainda não confirmado de uma linha que ele deveria pular.
- JDBC: `CallableStatement` com parâmetro de saída falhava com “O fluxo do protocolo TDS não é válido”.
- `sp_executesql` com parâmetros de saída sem nome podia devolver o valor de um na variável de outro.
- Uma procedure que chamava outra podia devolver o parâmetro de saída ou o código de retorno da chamada interna.
- `COMMIT; BEGIN TRANSACTION` no mesmo lote deixava o cliente com a identificação da transação antiga.
- Um índice criado em tabela temporária dentro de uma transação continuava existindo depois do `ROLLBACK`.
- Ledger: a verificação podia acusar adulteração (37392) quando transações legítimas se cruzavam. A ordem agora é a de confirmação.
- Cluster Raft: a conferência de formato entre os nós podia ser recusada por outra operação em andamento, e o comando retornava 40510.

### Atenção ao atualizar

- Faça backup das pastas de dados com os nós parados e atualize todos. Em um cluster vindo da 0.2.6, o T-SQL ampliado e o grupo de disponibilidade só ficam disponíveis depois de `EXEC cassql_enable_raft_v4`, com `CONTROL SERVER`; um cluster novo ou convertido já começa com eles. Depois disso, ou da primeira troca de certificado, voltar à 0.2.6 exige restaurar o backup.
- As pastas `retired-audit-*` podem conter hashes de senha. Restrinja o acesso a elas.
- Os pacotes universais do macOS (Intel e Apple Silicon) não são assinados nem notarizados. Atualize também os nós em macOS antes de ativar o T-SQL ampliado e o grupo de disponibilidade.

### Limites

- O cluster Raft continua experimental, e a maioria dos votantes precisa estar ativa.
- `CREATE`, `ALTER` e `DROP` permanentes não são aceitos dentro de transação, gatilho, procedure ou `EXECUTE AS`, nem com `IMPLICIT_TRANSACTIONS ON`. `SELECT INTO` só cria tabela temporária.
- Até 32 MiB de alterações por transação e 64 KiB no texto de uma definição.
- Um só grupo de disponibilidade por cluster, com todos os votantes, no mínimo três, e todos os bancos de usuário. Sem failover forçado com perda de dados. O casSQL não cria IP nem DNS para o ouvinte. O grupo não funciona com `cluster.sharding`, e a rota de leitura exige TLS na conexão.
- Continuam os limites de tabela da 0.2.6: esquema `dbo`, chave estrangeira só com `NO ACTION`, sem índice filtrado, `ALTER INDEX` nem coluna calculada.
- A porta `ro` aceita menos comandos que a `rw` e não abre transações.
- No SQL Agent do cluster, cada passo é um só `SELECT`, `INSERT`, `UPDATE` ou `DELETE` em `master`. Tabela com gatilho ou Ledger, tabela temporária e `sp_add_jobserver` retornam 40510.
- Cancelar o comando de failover no cliente não interrompe a troca. Confira o painel antes de repetir.
- `DROP INDEX` não funciona em tabela temporária, e criar ou apagar uma `#procedure` não é desfeito pelo `ROLLBACK`.

## [0.2.6] - 2026-12-29

### Adicionado

- Cluster Raft: consultas com junções, agrupamento, `TOP`, CTEs, funções de janela, views de sistema e opções `SET` de sessão nas portas `rw` e `ro`. A leitura roda no nó após confirmar quórum. `NOLOCK`, `READUNCOMMITTED` e `READCOMMITTED` não mostram alterações pendentes de outras sessões.
- Bancos de usuário no cluster: conexão direta, banco padrão do login, `DROP DATABASE` e `ALTER DATABASE` com `ONLINE`, `OFFLINE`, `READ_ONLY`, `READ_WRITE`, `RECOVERY` e `COMPATIBILITY_LEVEL`. A permissão por banco é reavaliada a cada comando.
- Tabelas `dbo` no cluster: inteiros, `bit`, texto, decimal, dinheiro, ponto flutuante, binário, data e hora e `uniqueidentifier`. Suporte a `PRIMARY KEY`, `UNIQUE`, `FOREIGN KEY`, `CHECK`, `DEFAULT`, `IDENTITY`, `SCOPE_IDENTITY()`, parte de `ALTER TABLE` e `CREATE INDEX` e `DROP INDEX`.
- Painel do Always On no casStudio e views `sys.availability_*` e `sys.dm_hadr_*`. Conecte pelo gateway com um login que tenha `VIEW SERVER STATE`.
- Cópia inicial Raft acima de 1 GiB, em blocos, com retomada da mesma imagem e conferência por SHA-256 antes de instalar.
- Entrada de um servidor casSQL existente no cluster, sem alterar a origem. Com a origem parada, confira com `cassql --check-convert-from ORIGEM`. Converta no nó de menor ID com `cassql --config NO1.json --convert-from ORIGEM`. Inicie esse nó sem `--bootstrap-raft` e os demais vazios, com `--bootstrap-raft`. A conversão e a cópia aos outros nós foram testadas com 5 GiB no Windows.

### Corrigido

- Cada nó sem sharding cria a primeira imagem local de recuperação logo após entrar no grupo, sem esperar acumular gravações. Uma queda antes de a imagem ser publicada ainda pode impedir a reabertura.
- O log do líder e o painel avisam quando um nó volta vazio com o mesmo ID. Reponha-o com identidade nova, TLS mútuo e `replacement_learner`.
- Quando o cluster ainda não pode aceitar um comando do formato novo, a mensagem informa o motivo conhecido e orienta a repetir quando a recusa for temporária.
- casStudio em inglês: a descrição de “Verificar existência do objeto” agora também é traduzida.
- Cluster Raft: comandos preparados do SqlClient, transações do ODBC, volta ao banco inicial quando o pool reutiliza a conexão e listagem de bancos, tabelas e colunas pelo SMO.
- Cluster Raft: cada gravação deixou de regravar o catálogo e os índices inteiros. A gravação ficou mais rápida, e o nó reabre em menos tempo.
- Cluster Raft no Linux e no macOS: fechar e reabrir um nó em seguida podia falhar com “diretório Raft já está em uso”.
- Cluster Raft: a reposição de um nó por outro com ID novo era recusada com 40510 depois que o cluster usava recursos da 0.2.4 ou posteriores.

### Atenção ao atualizar

- Faça backup das pastas de dados com os nós parados antes de atualizar. Atualize todos os nós antes de usar comandos novos. Com um nó na 0.2.5, os comandos que exigem o formato novo retornam 40510. Após o primeiro comando que ativa esse formato, a volta à 0.2.5 exige a cópia de segurança anterior. Um nó convertido já nasce com o formato novo.

### Limites

- O cluster Raft continua experimental. A maioria dos votantes precisa estar ativa. `CREATE AVAILABILITY GROUP` e failover manual não estão disponíveis.
- O cluster não cria procedures, views, gatilhos ou funções T-SQL de usuário. A conferência de conversão lista esses objetos quando já existem na origem.
- Sem gravação com `SELECT`, junção, `OUTPUT` ou `MERGE`, nem lotes com várias gravações. O limite de texto SQL é de 64 KiB por comando comum; conflito de escrita retorna 1222 imediatamente.
- No JDBC, `setAutoCommit(false)` não grava no cluster (40510); use `BEGIN TRANSACTION` e `COMMIT` em T-SQL. A porta `ro` não abre transações (3906).
- A reposição de nó exige que o líder seja um dos nós da lista original do cluster.
- Não troque o certificado de um nó que entrou por reposição mantendo o mesmo ID: os nós deixam de abrir. Reponha-o por outro ID.
- Chaves estrangeiras aceitam apenas `NO ACTION`, entre tabelas distintas, com tipos iguais de inteiro ou `uniqueidentifier`. Sem índices filtrados nem `ALTER INDEX`. Até 1 MiB por linha serializada e 1.700 bytes por chave de índice.
- A captura pede espaço livre de cerca de duas vezes o tamanho dos dados. A instalação mantém o limite de três gerações do motor por nó.

## [0.2.5] - 2026-12-29

### Adicionado

- Instalador só do casStudio, sem servidor nem serviço, para Windows (`.exe`), macOS (`.dmg`) e Linux (`.deb` e `.rpm`). O instalador completo continua com o casStudio opcional.
- Logs de erros reais do servidor e do Agent: `sp_readerrorlog` e `xp_readerrorlog` leem o arquivo, com dois filtros de texto, período e ordem; `sp_enumerrorlogs` lista os arquivos com data e tamanho; `sp_cycle_errorlog` e `sp_cycle_agent_errorlog` arquivam o log atual e começam outro. São guardados seis arquivos.
- O Agent grava o início, a falha e o fim de cada trabalho em `cassql-agent.log`. O texto do erro fica só no histórico do trabalho.
- casStudio: logs arquivados do servidor e do Agent, com data e tamanho, e a ação de reciclar.
- Repositório de Consultas (Query Store): `ALTER DATABASE ... SET QUERY_STORE`, `sys.database_query_store_options`, as cinco views `sys.query_store_*` de texto, consulta, plano, estatística e intervalo, e seis procedures `sp_query_store_*`. Guarda texto, plano, duração, linhas e execuções por intervalo, e o histórico continua depois de reiniciar.
- `sp_query_store_force_plan` força a varredura ou a busca por índice e registra a falha quando o plano não pode ser usado.
- casStudio: Repositório de Consultas nas propriedades do banco, e relatórios de maior consumo e de consultas em regressão, com opção de forçar plano.
- casStudio em inglês. No Windows, o idioma escolhido no instalador, completo ou só do casStudio, vale também no casStudio e no configurador do serviço. Em qualquer sistema, `language.txt` na pasta de configuração do usuário ou a variável `CASSTUDIO_LANG` muda o idioma.
- Instalador completo do Windows com todas as telas em inglês. Antes, só parte delas era traduzida.

### Alterado

- Divisão de `decimal` com inteiro usa a precisão do tipo declarado, como no SQL Server: `decimal(12,2)` por `int` dá 13 casas, e antes dava 6. As casas que sobram são cortadas: `2/3.0` dá `0.666666`, e antes dava `0.666667`.
- Coluna calculada em visão, CTE, subconsulta, união e `VALUES` recebe o tipo da expressão, e não mais `decimal(38, n)`.
- `SERVERPROPERTY('ErrorLogFileName')` devolve o caminho real do log.

### Corrigido

- Função T-SQL não acessa mais tabela temporária: `CREATE` e `ALTER FUNCTION` com `#temp` dão erro 2772, como no SQL Server. Antes, a função podia alterar ou apagar a `#temp` de quem a chamava.
- Subconsulta na cláusula `OUTPUT` dá erro 10705, e nada é gravado.
- `CREATE` e `ALTER FUNCTION` recusam corpo que grava em tabela, muda estrutura ou segurança, controla transação ou usa `EXEC('...')` (443), como no SQL Server. `NEXT VALUE FOR` em função dá 11719.
- Instalador do Windows: a instalação silenciosa aceita `/GENERATEPASSWORD` sozinho, como no README. Antes, só funcionava `/GENERATEPASSWORD=1`.

### Atenção ao atualizar

- Função já criada que usa `#temp` continua abrindo e lendo, mas gravar na `#temp` de quem chama dá 2772. Use variável de tabela.
- Procedure, gatilho ou função já criados com subconsulta em `OUTPUT` dão 10705 ao executar. Calcule o valor antes, numa variável.
- Script que recria função que grava em tabela passa a dar 443. A função já criada continua rodando como antes; leve a gravação para uma procedure.
- Divisão com `decimal` pode devolver mais casas do que antes, e a última pode mudar. Confira relatórios e comparações por igualdade.
- A pasta de dados continua abrindo na `0.2.4`, mesmo depois de usar o Repositório de Consultas. A `0.2.4` ignora o histórico.
- `sp_readerrorlog` e `sp_enumerrorlogs` sem permissão dão 27219, e não mais 229.

### Limites

- No cluster Raft, a divisão mantém a conta da `0.2.4`, o Repositório de Consultas e as procedures de log dão erro 40510, e os trabalhos do Agent não entram em `cassql-agent.log`.
- O Repositório de Consultas vem desligado; no SQL Server 2025 ele vem ligado. Não mede CPU, leituras nem esperas, troca textos e binários da consulta por `'?'` e não guarda lote com senha ou chave.
- O Repositório de Consultas usa até 32 MB para todos os bancos, mesmo com `MAX_STORAGE_SIZE_MB` maior. Não vai no backup.
- Com o Repositório de Consultas ligado, consultas muito curtas ficam mais lentas: 2 mil buscas por chave passaram de 120 para 165 ms na nossa medição, com `QUERY_CAPTURE_MODE = ALL`.
- Função ainda pode gravar ao chamar uma procedure ou `sp_executesql`, ou ao citar uma tabela criada depois dela. O SQL Server recusa isso ao executar (557 ou 443).
- O idioma muda só a interface. O servidor continua com `us_english`, parte das mensagens próprias dele segue em português, e a linha de comando também. Os pacotes do macOS e do Linux não perguntam o idioma e abrem em português.

## [0.2.4] - 2026-12-28

### Adicionado

- `ALTER INDEX {nome|ALL} ... DISABLE` em tabelas persistentes fora do Raft, com reabilitação por `REBUILD` ou `DROP_EXISTING = ON`.
- Service Broker: tipos de mensagem, contratos, filas, serviços, `BEGIN DIALOG`, `SEND`, `RECEIVE`, `WAITFOR (RECEIVE ...)`, `GET`/`MOVE CONVERSATION`, temporizadores, `LIFETIME`, `RETENTION`, fila desligada após cinco `ROLLBACK`, `sys.transmission_queue`, ativação interna, opções `*_BROKER` de `ALTER DATABASE` e `RESTORE`. Funciona no mesmo banco, entre bancos da mesma instância e entre servidores casSQL, com TLS mútuo. Guia: `docs/SERVICE_BROKER.md`.
- CLR: assemblies, funções escalares e de tabela, procedures, agregados, gatilhos e tipos de coluna em C#, em processo isolado com .NET 10. Guia: `docs/CLR.md`.
- Ledger (Livro-Razão, blockchain): tabelas só de inclusão e atualizáveis, histórico, visão, `CREATE DATABASE ... WITH LEDGER = ON`, digest e verificação. Guia: `docs/LEDGER.md`.
- Cluster Raft: parte dos comandos do Service Broker, do CLR e do Ledger, em banco de usuário. O C# roda uma vez, no líder. Guia: `docs/CLUSTER_RECURSOS_024.md`.
- Permissões novas em `GRANT`, `DENY` e `REVOKE` para os três recursos, e as classes `SERVICE::`, `CONTRACT::`, `MESSAGE TYPE::`, `ASSEMBLY::` e `TYPE::`. `sys.fn_builtin_permissions` lista as 301 permissões do SQL Server 2025.
- Schemas dos nove papéis fixos de banco, como `db_owner` e `db_datareader`.
- casStudio: pastas do Service Broker e de Tabelas de Livro-Razão, menu e propriedades de assemblies, digest e verificação, e opção `clr enabled`.
- Pacotes com o auxiliar do CLR e alvo `clr` no Dockerfile. A imagem padrão não muda.

### Corrigido

- **Coluna calculada:** passa a ter o tipo da expressão. Antes, toda coluna calculada de tabela comum aparecia como `sql_variant`.
- **`SET @x = valor` e `SELECT @x = valor`** convertem o valor para o tipo declarado da variável: `DECLARE @i int; SET @i = 2.7` guarda `2`.
- `UPDATE` e `MERGE` calculam as subconsultas antes de gravar: `UPDATE t SET n = (SELECT SUM(n) FROM t)` usa a mesma soma em todas as linhas.
- Função com subconsulta no corpo calcula o resultado de cada linha, e função com variável de tabela não altera a variável de mesmo nome de quem a chama.
- casStudio, Design de tabela: a mudança que recria a tabela copia os dados, e adicionar coluna no fim não gera mais `DROP COLUMN` das outras.
- Valor fora da faixa de `tinyint`, `smallint` ou `int` dá o número de erro do SQL Server, conforme a origem: 220, 232, 244, 248 ou 8115. Antes, era sempre 8115.
- `DROP CONSTRAINT` de chave usada por `FOREIGN KEY` (3725) e `DROP TABLE` de tabela referenciada (3726) são recusados.
- `ALTER SCHEMA ... TRANSFER` exige `ALTER` no schema de destino e `CONTROL` no objeto ou no schema de origem, com erro 15151. Tipo exige `TYPE::`.
- `GRANT`, `DENY` e `REVOKE` a si mesmo, a `dbo`, a `sys`, a `INFORMATION_SCHEMA` ou ao dono só avisam. A papel fixo, dão erro 4617.
- Tamanho de `nvarchar` e `nchar` é contado em UTF-16, como no SQL Server: um emoji ocupa dois caracteres.
- Binário somado a binário junta os bytes: `0x01 + 0x0203` dá `0x010203`.
- `GRANT`, `DENY` e `REVOKE` de banco gravam a permissão e o evento de auditoria juntos. Se a gravação falha, nada muda. Se só a exportação para `security_audit.log` falha, o evento fica pendente e é repetido.
- `ROLLBACK`, savepoint e recuperação após queda devolvem usuários, papéis, membros e permissões de banco, schema, usuário e papel. Também devolvem logins, papéis e permissões de servidor e o dono do banco; tentativas de senha e bloqueio não voltam. As alterações ainda são visíveis antes do `COMMIT`; os eventos de auditoria são preservados.
- Em procedure sem `BEGIN ... END` externo que começa com `BEGIN TRY`, o que vinha depois do `END CATCH` ficava fora do corpo e rodava solto no lote.
- `ALTER TABLE ... SET (LEDGER = ...)` retorna erro; antes, era aceito e ignorado. `ALTER DATABASE ... SET ENABLE_BROKER` respondia sucesso sem efeito.
- O código de `CREATE SCHEMA` em `sys.database_permissions.type` passa de `CRSC` para `CRSM`.
- `CAST` e `CONVERT` entre texto e binário usam UTF-16 em `nvarchar` e `nchar` e Windows-1252 em `varchar` e `char`, como o SQL Server: `CAST(N'abc' AS varbinary(20))` dá `0x610062006300`. `HASHBYTES` e `DATALENGTH` de `nvarchar` não mudaram.
- Texto `varchar` calculado (`UPPER(v)`, `MAX(v)`, `v + 'a'`) é anunciado ao cliente como `varchar`, e `SELECT ... INTO` cria a coluna `varchar`. Antes, saía como `nvarchar`.
- Tabela `#temp` e variável de tabela: `UPDATE` confere `PRIMARY KEY`, `UNIQUE` e `CHECK`, e `OUTPUT INTO` recusa chave repetida e é desfeito quando o comando falha. Antes, a linha inválida ficava gravada.
- Tabela `#temp`: `ROLLBACK` e savepoint desfazem as mudanças, `IDENTITY` não repete número depois de `DELETE` ou `ROLLBACK`, e coluna calculada adicionada por `ALTER TABLE` calcula as linhas existentes. Variável de tabela não é desfeita pelo `ROLLBACK`, como no SQL Server.
- `DATETRUNC` e `DATE_BUCKET` mantêm o deslocamento de `datetimeoffset`. Antes, o fuso se perdia.
- Soma, subtração e resto de `decimal` perto de 38 dígitos usam a precisão e a escala do SQL Server.
- Banco ou coluna com colação terminada em `_UTF8` mantém em `varchar` os caracteres fora do Windows-1252, e `CREATE DATABASE ... COLLATE` grava a colação que o casSQL reconhece. Antes, a cláusula era ignorada; colação não reconhecida continua criando o banco com a padrão.
- `CAST` de inteiro para `binary(n)` e `varbinary(n)` corta e preenche à esquerda: `CAST(258 AS binary(6))` dá `0x000000000102`.
- Texto com sobra depois de um GUID válido é aceito em `uniqueidentifier`, e `time` é convertido para `datetimeoffset`.
- Cluster Raft: nó recuperado de uma queda volta a desligar normalmente. Antes, podia sair com código 1 e a mensagem `diretório Raft sem prova de encerramento limpo ou de recuperação`, mesmo com os dados certos.

### Segurança

- `sys.dm_exec_query_stats` exige `VIEW SERVER STATE` (erro 300). Antes, qualquer login via trechos do SQL de outras sessões. Monitoramento feito com login comum precisa receber essa permissão.
- `DENY IMPERSONATE` prevalece sobre a concessão feita por outro papel. Um `EXECUTE AS` que passava por engano pode ser recusado.

### Alterado

- Em pasta com os recursos novos, o log também é cortado com transação aberta, e páginas vazias de filas são reaproveitadas. `DBCC CHECKDB` acusa página com dois donos.

### Atenção ao atualizar

- **Comandos que podem passar a dar erro:** valor que não cabe no tipo da variável em `SET @x` e `SELECT @x` (220, 245, 257 ou 8115); subconsulta em `PRINT` (1046); `NEXT VALUE FOR` em subconsulta (11719); remover chave ou tabela referenciada (3725 e 3726); `ALTER SCHEMA ... TRANSFER` de tipo sem `TYPE::` (15151); `GRANT` a papel fixo (4617). Script que testa `ERROR_NUMBER() = 8115` em conversão para inteiro precisa aceitar os números novos.
- Tabela já criada mantém a coluna calculada como `sql_variant`. Para corrigir, remova a coluna e adicione-a de novo.
- Tabela `#temp`: `UPDATE` e `OUTPUT INTO` podem passar a dar 2627, 547 ou 333. Script que contava com as linhas de uma `#temp` depois do `ROLLBACK` muda de resultado: elas são desfeitas. Para guardar linhas, use variável de tabela.
- Banco criado com `COLLATE` que diferencia maiúsculas (`Latin1_General_CS_AS`, `Latin1_General_BIN2`) passa a comparar assim as colunas novas. `nvarchar` em variável `binary` ou `varbinary` sem `CONVERT` dá 257.
- Cluster Raft: atualize todos os nós antes de usar um recurso novo. Enquanto houver nó da 0.2.3, ele é recusado (40510). Depois do primeiro uso, não há volta para a 0.2.3.
- Pasta de dados que use Service Broker, CLR, Ledger ou uma das permissões novas não abre em versão anterior à 0.2.4. A volta é por backup feito antes. Pasta sem eles continua no formato atual.
- Para voltar à 0.2.3, feche antes as transações que mudam segurança. `REVOKE SELECT (coluna)` sobre uma concessão da tabela inteira também impede a 0.2.3 de abrir a pasta.
- Texto convertido para `varbinary` em versão anterior foi gravado em UTF-8. Na 0.2.4, `CAST(coluna AS nvarchar)` lê esses bytes como UTF-16 e devolve texto errado. Sem acentos, `CAST(coluna AS varchar)` continua lendo certo. Com acentos, converta para texto na versão anterior, antes de atualizar.
- Banco que já existia fica com o Service Broker desligado. Banco novo nasce ligado.
- Assembly só roda depois de um `sysadmin` confiar no hash dele. A lista de confiança não vai no backup.
- Ledger mostra adulteração, não impede. Guarde o digest fora do servidor.
- `SEND` e `RECEIVE` exigem `;` no comando anterior. Procedure chamada `receive`, chamada sem `EXEC` e com argumento, passa a ser lida como o comando novo.
- No cluster Raft, o nó que não consegue gravar a auditoria de um `GRANT`, `DENY` ou `REVOKE` se desliga até o disco voltar.
- Depois de `RESTORE`, o Service Broker volta desligado (salvo opção) e a ativação das filas também. Refaça `ALTER QUEUE ... ACTIVATION` com `EXECUTE AS`. Assemblies e objetos do Service Broker que tinham outro dono passam para `dbo`, com aviso.
- `DROP USER` é recusado (15138) se o usuário for dono de assembly, serviço, contrato ou tipo de mensagem. Assemblies que dependem um do outro precisam ter o mesmo dono (6218).

### Limites

- Cluster Raft: a lista de comandos dos três recursos é restrita; o que fica fora dá 40510. Tipo de coluna em C#, gatilho e agregado em C# e entrega do Service Broker entre bancos ou servidores não funcionam nele. A conexão entra pelo banco `master`, com `USE` num lote próprio e um comando por lote. O `sqlcmd` é recusado (40510) e `DBCC CHECKDB` não é aceito; os testes usaram o `System.Data.SqlClient` e o `cassql-cli`.
- Service Broker: `BROKER PRIORITY`, `EVENT NOTIFICATION` e `VALIDATION = VALID_XML` dão 40517. Não conversa com o Service Broker do SQL Server da Microsoft.
- CLR exige o .NET 10 Runtime no servidor. Função de tabela guarda o resultado na memória. `ALTER ASSEMBLY` é recusado quando há tipo ligado.
- CLR em serviço do Windows: use a conta `LocalSystem`, a que o instalador usa. Em conta que não é de administrador, pode falhar com erro 6522.
- Ledger: a cadeia do SQL Server da Microsoft não é importada, e o digest não é igual ao dele. A verificação copia os arquivos do banco. `TRUNCATE`, `SWITCH` e trocar o tipo base de coluna são recusados.
- Resultados devolvidos por uma chamada CLR são limitados a `clr.memory_mib` (erro 6532).
- `STRING_AGG` e os agregados JSON chamam a função em C# uma vez por linha; os outros, em lotes de 1.000.
- Coluna calculada de texto sai como `varchar(max)` ou `nvarchar(max)` quando o tamanho exato não é deduzido; no SQL Server, sai com o tamanho exato.
- Mudança de segurança feita em transação aberta já aparece para outras sessões antes do `COMMIT`.
- `LEN`, `LEFT` e `SUBSTRING` contam um emoji como 1; o SQL Server conta 2.

## [0.2.3] - 2026-12-27

### Corrigido

- `MERGE` executa os gatilhos das ações correspondentes e aceita tabelas temporárias e variáveis de tabela. `WITH CHECK` valida as linhas existentes e o catálogo informa se a restrição é confiável.
- Reservas de leitura, `READPAST`, isolamento, deadlocks entre donos da mesma sessão e `DEADLOCK_PRIORITY`. Chaves de índices únicos, inclusive filtrados, seguem a colação; consultas parametrizadas podem procurar pelo índice. O desfazer de operações grandes remapeia linhas em uma passada.
- TDS descarta lote cancelado durante o envio. Reset de pool restaura banco e opções; Transaction Manager responde erros. As DMVs e `CONNECTIONPROPERTY` mostram IP e porta reais da conexão.
- O log protege DDL interrompido; `DROP DATABASE` publica a remoção antes de limpar o armazenamento. A gravação em fluxo de `catalog.json` e `indexes.json` preserva seus bytes. `INSERT` com sequência não gasta número ao esperar destino ou tabela pai.
- O pacote RPM pode ser atualizado e removido. Os scripts dos pacotes anteriores falhavam.
- `MERGE` com gatilho `INSTEAD OF` em só parte das ações retorna 5316 sem esperar a trava da tabela.
- `GRANT`, `DENY` e `REVOKE` que misturam permissões de servidor e de banco são recusados (4620), e um beneficiário inexistente não deixa parte gravada. Transação condenada não grava por `OUTPUT INTO` fora de variável de tabela. Se o `ROLLBACK` falha no log depois de abortar, a sessão sai da transação.

### Segurança

- LEDGER não implementado é recusado. O pool fecha a conexão sob `EXECUTE AS` sem `REVERT`. O rollback de permissões não as transfere a usuários ou papéis recriados. Alterações de permissão em bancos consultados são verificadas depois da espera. Um `GRANT` de banco grava suas permissões juntas. O `ROLLBACK` mantém a permissão cujo concedente foi apagado ou renomeado.

### Atenção

- `ADD CONSTRAINT` pode retornar 547. Restrições com nome repetido no schema retornam 2714. `MERGE` passa a executar gatilhos. Índices únicos podem retornar 2601 pela colação; filtros não suportados retornam 10735.
- Erros como 245 encerram o lote e, dentro de `TRY`, podem condenar a transação. Com `XACT_ABORT ON`, faça `ROLLBACK` no `CATCH` antes de tentar gravar. Rollback para savepoint condenado retorna 3931; `ALTER DATABASE` em transação retorna 226.
- Por padrão, a espera por trava não tem prazo. Configure `SET LOCK_TIMEOUT` quando necessário. Consulte `sys.dm_tran_locks` e `sp_who` para identificar a sessão dona.
- `IDENTITY` pode saltar números após queda: a reserva é feita antes da entrega. O reset descarta estado do dono anterior. `sp_executesql` e `EXEC(...)` deixam de enxergar variáveis do chamador.
- `sp_executesql`, `sp_execute` e `sp_prepexec` retornam 8114, sem rodar o texto, quando o valor não converte para o tipo do parâmetro; antes, o valor original era usado sem aviso.
- `READPAST` com `HOLDLOCK` ou `SERIALIZABLE`, ou em sessão `SERIALIZABLE` ou `READ UNCOMMITTED`, retorna 650 e encerra o lote. `READCOMMITTED`, `READCOMMITTEDLOCK` ou `REPEATABLEREAD` na própria tabela prevalece sobre o nível da sessão.
- **RPM: quem tem a 0.2.2 precisa de um comando próprio.** Os scripts daquele pacote têm um defeito, e `rpm -U`, `dnf upgrade`, `rpm -e` e `dnf remove` comuns falham. Os dados em `/var/lib/cassql` são mantidos nos três casos abaixo.

  Atualizar para a 0.2.3:

  ```bash
  sudo rpm -U --nopreun --nopostun cassql-0.2.3-1.x86_64.rpm
  sudo systemctl daemon-reload
  sudo systemctl try-restart cassql.service
  ```

  Se a atualização comum já foi tentada e `rpm -q cassql` mostra as duas versões:

  ```bash
  sudo rpm -e --nopreun --nopostun cassql-0.2.2-1.x86_64
  sudo systemctl daemon-reload
  sudo systemctl try-restart cassql.service
  ```

  Remover a 0.2.2:

  ```bash
  sudo systemctl disable --now cassql.service
  sudo rpm -e --nopreun --nopostun cassql
  sudo systemctl daemon-reload
  ```
- O DEB passa a exigir `libc6` 2.39 ou mais nova (Ubuntu 24.04, por exemplo). Antes, ele instalava em sistemas mais antigos, onde os executáveis não abrem.

### Limites

- Subconsultas que esperam após a emissão de um número de sequência ainda podem provocar saltos. Gatilhos ainda compartilham variáveis do chamador. `UPDATE` e `IDENTITY` de temporárias mantêm as limitações anteriores.
- As dicas de tabela no alvo de `UPDATE` e `DELETE` são aceitas e ignoradas; ali, `READPAST` não pula linhas nem retorna 650.
- Se a auditoria (`security_audit.log`) não puder ser gravada, `GRANT`, `DENY` e `REVOKE` de banco devolvem erro, mas todas as permissões do comando já ficaram valendo. Na `0.2.2`, valiam só as gravadas até a falha. Depois de um erro desses, confira `sys.database_permissions`.
- `ALTER TABLE ... SET (LEDGER = ON)` ainda é aceito e ignorado: a tabela continua sem proteção contra adulteração.
- O IP através de um gateway é o do gateway. Os pacotes do macOS não têm assinatura da Apple. Não foram testados: instaladores gráficos e serviço do macOS, macOS num Mac Intel, interface gráfica do SSMS, corte físico de energia, execução do instalador `.exe` de ponta a ponta, o serviço em um Linux com systemd e a imagem Docker em servidor Linux real ou acessada de outro computador.

Validação local medida em 2026-12-27: no Windows, 1.091 testes Rust aprovados, 0 falhas e 16 ignorados, compilados em release, como nos pacotes; no Ubuntu 24.04, 1.041 aprovados, 0 falhas e 14 ignorados; no macOS 27.3.1, num M1 Pro, em 2026-12-27, 1.041 aprovados, 0 falhas e 14 ignorados, com Clippy sem erros; 313 testes do casStudio; os três testes de cluster que exigem OpenSSL, à parte; Clippy sem erros nos dois sistemas; 400 cenários de queda sorteados no Ubuntu; e sondas de SqlClient 8.0.0, ODBC 17 e 18, JDBC 13.6.3 e SMO 181.48.0 no pacote do Windows. Pastas e backups das versões 0.2.0, 0.2.1 e 0.2.2 passaram pela abertura ou restauração com `DBCC CHECKDB` OK. A 0.2.2 reabriu uma pasta gravada pela 0.2.3 com restrição não confiável e índice filtrado. A imagem Docker passou em 24 verificações com Docker Desktop no Windows.

---

## [0.2.2] - 2026-12-25

Versão só de correções.

### Corrigido

- **Falha ao gravar o log de transações** (disco com problema ou arquivo preso): a mudança podia chegar ao arquivo de dados sem estar no log. Agora ela não vai para o disco e o servidor suspende as gravações: `COMMIT`, `ROLLBACK`, `CHECKPOINT` e a parada dão erro até o servidor ser reiniciado e se recuperar. Fora do cluster, a leitura continua, menos depois de um `ROLLBACK` interrompido ou de um `COMMIT` com resultado indeterminado. No cluster, o nó encerra e se recupera ao ser reiniciado, com as exceções do item Cluster, abaixo.
- **Arquivo da pasta de dados preso por outro programa** (antivírus, backup, nuvem): no Windows, a troca do arquivo é repetida por um instante, menos quando o cluster aplica o log Raft: nesse caso não há repetição, e o nó encerra. Fora do cluster, se continuar preso, o comando dá erro e o que ele mudou em tabela, índice, login, permissão, trabalho do Agent ou chave é desfeito na memória, ou fica para ser gravado no próximo `COMMIT`. Um `DROP INDEX` recusado não tem efeito: o índice continua valendo. Antes o `CREATE TABLE` nessa situação podia levar à perda da tabela e das linhas confirmadas numa queda.
- **`ROLLBACK` com um arquivo da pasta de dados preso, fora do cluster:** desfazer uma transação podia perder dados: um `DROP TABLE` desfeito voltava vazio, e uma alteração confirmada depois podia sumir numa queda. `DROP INDEX` podia responder sucesso sem ter valido. Agora o desfazer é completo, ou o servidor pede para reiniciar e termina de desfazer ao abrir. O que muda para quem usa:
  - se o desfazer parar no meio, o servidor inteiro fica suspenso, com todos os bancos, inclusive para leitura, até ser reiniciado;
  - um `ROLLBACK` desfeito na memória, mas ainda não gravado, responde sucesso. Ele é gravado antes do próximo `COMMIT` ou de comandos como `DENY`, `DROP TABLE`, `DROP DATABASE` e `NEXT VALUE FOR`. Quando o que se desfaz é `CREATE`, `ALTER` ou `DROP` e o arquivo está preso, o `ROLLBACK` até um savepoint dá erro e pode ser repetido depois que o arquivo for solto;
  - com um `ROLLBACK` ainda por gravar e o arquivo ainda preso, `DENY`, `DROP TABLE`, `DROP DATABASE`, `NEXT VALUE FOR` e parecidos são recusados, sem efeito. `INSERT`, `UPDATE`, `DELETE` e `COMMIT` também dão erro até o arquivo ser solto; no `COMMIT` explícito, a transação continua aberta.
- **Trava de `sp_getapplock` presa depois de a conexão acabar:** a trava da sessão, pedida fora de transação, agora é solta no fechamento da conexão e no reset do pool de conexões.
- **Reset do pool de conexões ignorado, fora do cluster:** um pedido de reset que preserva a transação, ou que chegava junto com o início de uma transação (`BeginTransaction`), não era atendido, e a conexão reaproveitada continuava com a trava, as variáveis e as tabelas temporárias de quem a usou antes. Se a transação anterior não puder ser desfeita, o cliente recebe erro e a conexão é fechada.
- **`RESTORE` recusado por página danificada (824):** uma página já ilegível, que o banco restaurado não usa, não impede mais o `RESTORE`; ele segue com um aviso. Página que o próprio `RESTORE` estrague, ou que o banco restaurado use, continua recusada.
- **`localhost` no Windows:** nova opção, desligada de fábrica, `--listen-local-ips` (no instalador, uma caixa desmarcada). Com ela, os drivers do Windows conectam por `localhost`. Outros computadores veem a porta aberta, e o servidor fecha a conexão deles antes do logon. Veja o [README](README.md#localhost-no-windows).
- **Cluster:** um nó que caía enquanto instalava um snapshot, ou enquanto gravava o log, podia não voltar a abrir. Agora volta, com três exceções: membro do grupo que ainda não tem snapshot próprio; pasta que já tem três gerações `engine-<uuid>`, quando a recuperação precisa criar outra; e aprendiz (nó novo que substitui outro) que cai instalando o primeiro snapshot, depois de trocar o motor e antes de gravar o novo estado. Veja o [README](README.md#cluster-raft-experimental). Um nó atrasado podia parar antes de alcançar o líder, porque o prazo para a réplica gravar o log era curto.

### Segurança

- **Permissão retirada durante a espera:** o comando que esperava uma tabela, inclusive `CREATE`, `ALTER` e `DROP`, confere a permissão de novo depois da espera, antes de mudar algo.

### Limites conhecidos

Os limites da `0.2.1` que não foram corrigidos acima continuam valendo. Os principais desta versão:

- **`sp_getapplock @LockOwner = 'Session'` dentro de transação** vira trava da transação.
- **Depois de uma falha ao gravar o log,** as gravações só voltam quando o servidor é reiniciado. Se o erro disser que o `COMMIT` teve resultado indeterminado, a transação pode ter sido confirmada: confira os dados depois de reiniciar, antes de repetir.
- **`CREATE PROCEDURE`, `CREATE DATABASE` e comandos parecidos** recusados por causa de um arquivo preso ainda podem valer, e são gravados no próximo `COMMIT`.
- **Arquivo da pasta de dados preso, ou falha ao gravar o log, seguido de queda do servidor.** Ao reabrir:
  - um `CREATE TABLE` recusado dentro de transação, por falha do log, pode existir. Um `CREATE INDEX` interrompido ou desfeito pode voltar;
  - uma procedure, view, função ou índice apagado e desfeito pode se perder. Um `DROP TABLE` feito por um gatilho que falha, dentro de transação, pode perder a tabela;
  - um `DROP DATABASE` interrompido pode deixar o banco listado, com tabelas que não abrem.

  Contorno: mantenha antivírus, backup e sincronização fora da pasta `data` com o servidor ligado.
- **Usuário apagado e recriado com o mesmo nome** antes de outra sessão desfazer um `REVOKE` dele pode herdar a permissão antiga.
- **Depois de uma queda,** um número `IDENTITY` usado só em transação desfeita pode ser reutilizado.
- **Página danificada sem dono** continua aparecendo no `DBCC CHECKDB` depois do `RESTORE`.
- **`localhost`:** sem a opção `--listen-local-ips`, `localhost,1433` pode esgotar o tempo de conexão; use `127.0.0.1,1433`. A recusa a outro computador ainda não foi vista a partir de um segundo aparelho real.
- **Reset do pool de conexões, fora do cluster:** não devolve o banco atual (depois de `USE`) nem opções `SET` como `DATEFORMAT`, `DATEFIRST`, `NOCOUNT`, `XACT_ABORT`, `ROWCOUNT` e o nível de isolamento. Também não desfaz `EXECUTE AS` sem `REVERT`, nem fecha chaves simétricas e cursores, nem apaga procedures `#temporárias`. Contorno: desfaça tudo antes de fechar a conexão, ou use `Pooling=false`.
- **Lote cancelado durante o envio:** se o cliente cancela enquanto o lote ainda está sendo enviado em vários pacotes, o servidor pode executá-lo incompleto.
- **`CREATE TABLE ... WITH (LEDGER = ON)`** é aceito, mas a opção é ignorada: a tabela é comum, sem proteção contra adulteração.
- **Permissão retirada enquanto uma consulta ou gravação de linhas espera uma tabela:** se foi retirada em um terceiro banco, que não é o atual nem o da tabela esperada, só vale no comando seguinte.
- **Cluster, réplica que sumiu da rede:** com um envio do log pendente para ela, a parada do nó pode demorar cerca de 2 s, ou até 34 s se o envio for muito grande. Um envio perto de 64 MiB em rede lenta pode ser repetido sem concluir.

### Testes

Medidos em 2026-12-25, no Windows: 996 testes Rust aprovados, 0 falhas e 14 ignorados; 313 da interface; os três testes de cluster que exigem OpenSSL passaram à parte; Clippy sem erros. Drivers externos (SqlClient, ODBC 17 e 18, JDBC e as bibliotecas SMO do SSMS) foram testados na 0.2.2, no Windows. A imagem Docker foi testada em 2026-12-25, com Docker Desktop no Windows: 24 verificações, 0 falhas (subir do zero, manter dados ao recriar, queda com transação aberta, backup e `RESTORE`, `CHECKDB`, TLS e pasta da 0.2.0). **Seguem sem teste:** Linux, macOS, imagem Docker em servidor Linux real ou acessada de outro computador, a interface gráfica do SSMS e o corte físico de energia.

---

## [0.2.1] - 2026-12-24

### Corrigido

- **IMPORTANTE, alteração perdida e valor desfeito gravado:** na 0.2.0, sem deadlock e sem erro, quando duas sessões gravavam na mesma linha, a que esperava usava o valor lido antes da espera. Se a outra desfazia a transação ou perdia a conexão, o valor desfeito voltava para a tabela, mesmo que a segunda só alterasse outra coluna. Se a outra confirmava, a alteração dela podia ser apagada. Excluir uma linha e desfazer, enquanto outra sessão inseria a mesma chave, deixava a chave repetida e o índice incompleto. Agora a linha é relida depois da espera. `TRUNCATE` e as ações em cascata também esperam as transações abertas. **A atualização não conserta valores já gravados errados, e o `CHECKDB` da 0.2.0 não os acusa:** confira saldos, estoques e contadores que várias sessões alteram ao mesmo tempo.
- **Leitura não confirmada:** consultas podiam mostrar dado que outra transação ainda podia desfazer.
- **`OUTPUT ... INTO` em tabela comum:** passa a respeitar a transação, o log e os índices. As linhas sobreviviam ao `ROLLBACK`. O destino agora também confere `NOT NULL`, `CHECK`, chaves e FK.
- **Chaves e FK:** transações simultâneas podiam gerar chave duplicada, linha filha sem pai ou erro 2627 por linha depois desfeita.
- **Renomear banco:** usuários e permissões acompanham o `ALTER DATABASE ... MODIFY NAME` e o `sp_renamedb`. Antes ficavam no nome antigo, e um banco novo com esse nome os herdava. Bancos renomeados em versões anteriores continuam sem os usuários e as chaves: renomeie-os de volta para recuperá-los e, se quiser, troque o nome de novo. Na volta valem os usuários e as chaves originais, e não os criados depois no nome trocado. Faça isso antes de criar, restaurar ou renomear outro banco para o nome antigo, porque os usuários guardados nele são descartados. Em banco restaurado em versão anterior, se houver usuários nos dois nomes, valem os do nome atual.
- **`CONSTRAINT nome DEFAULT` na coluna:** o nome dado é preservado em `CREATE TABLE` e `ALTER TABLE ... ADD`. Restrições já criadas mantêm o nome gerado.
- **Exclusão em cascata:** alcança todos os níveis. Antes as linhas netas ficavam órfãs.
- **Chaves e certificados do banco:** acompanham o banco renomeado, e um banco criado com um nome já usado começa sem chaves. Antes ele herdava as do banco anterior.
- **`DROP INDEX` com o nome em outra caixa:** o índice saía do catálogo, mas continuava recusando duplicatas. Para limpar um que já esteja assim, repita o `DROP INDEX`.
- **`ALTER TABLE` regrava as linhas existentes:** `DROP COLUMN` fazia a coluna seguinte mostrar o valor da excluída; `ADD` não preenchia `DEFAULT` de coluna `NOT NULL` nem `IDENTITY`; `ALTER COLUMN` não convertia os dados. Erro, `ROLLBACK` ou queda deixam a tabela inteira no estado anterior.
- **Permissão nas procedures de sistema:** `sp_rename` e `sp_renamedb` exigem poder alterar o objeto ou o banco; antes qualquer login renomeava tabelas, procedures e bancos. `sp_addmessage` e `sp_dropmessage` exigem `serveradmin`; `sp_addumpdevice` e `sp_dropdevice`, `diskadmin`; `sp_delete_backuphistory` e `sp_delete_database_backuphistory`, `sysadmin`.
- **`sp_rename`:** lê `@objname`, `@newname` e `@objtype` pelo nome, em qualquer ordem; faltar um deles dá 201, e argumento a mais, 8144. Desfazer a troca de nome de uma procedure, view, função ou gatilho para um nome com ponto não deixa mais o objeto duplicado.
- **`BACKUP ... WITH ENCRYPTION`:** com master key em `master`, o comando falhava com 33111, e o `RESTORE` nunca usava o certificado, então o backup cifrado não podia ser restaurado. Agora volta, inclusive o gerado na 0.2.0, desde que o certificado e a master key de `master` ainda existam no servidor. Sem o certificado, o erro é 33111 e o banco existente não muda. O casSQL ainda não exporta certificados: perdido o servidor, o backup cifrado não abre em outro. Mantenha também um backup sem cifra em local protegido.
- **Backup incompleto:** `RESTORE VERIFYONLY` aprovava, até com `CHECKSUM`, um arquivo sem os blocos finais, em que um backup posterior podia ter sumido. Agora recusa. O `RESTORE` continua aceitando o conjunto inteiro que houver nele e avisa.
- **Senhas no log de depuração:** com `RUST_LOG=debug` ou `trace`, o `cassql.log` recebia o texto dos comandos, inclusive senhas. Agora registra só o tamanho do lote e o número do erro. Apague os logs gravados nesses níveis e troque as senhas usadas neles.
- **Comando recusado com o nome de uma tabela existente** (`SELECT ... INTO t`, `CREATE VIEW t`) dentro de transação: o `ROLLBACK` podia esvaziar a tabela que outra sessão tinha alterado e confirmado.
- **`DROP TABLE` de tabela ilegível** é recusado dentro de transação, porque o `ROLLBACK` a devolvia vazia. Fora de transação continua permitido.
- **Comandos de estrutura em transação:** `DROP TABLE a, b` que falha no meio devolve as tabelas no `ROLLBACK`; o `ROLLBACK` de uma sessão não desfaz mais gatilhos e schemas confirmados por outra; e um banco com alteração de estrutura em aberto não pode ser renomeado, apagado nem substituído (erros 5030, 3702 e 3101).
- **Renomear tabela (`sp_rename`) ou trocá-la de schema** não perde mais dados se o servidor cair, inclusive na troca de tabela dentro de transação. Tabela apagada e recriada com o mesmo nome não recebe mais linhas da anterior na recuperação.
- **`DROP`, `CREATE` e índices com transação aberta em outra sessão:** o `ROLLBACK` de uma sessão podia apagar a tabela, as linhas ou o índice que outra tinha confirmado. Agora o nome e a tabela ficam reservados até o fim da transação.
- **`BACKUP` com transação aberta:** leva só o que está confirmado. Antes gravava alterações que podiam ser desfeitas. Com alteração de estrutura ainda não confirmada no banco, é recusado (3023).
- **`RESTORE` com um nome já usado por outro banco:** não herda mais os usuários e as chaves que versões anteriores deixavam nesse nome.
- **Carga e `ALTER TABLE` mais rápidos:** o arquivo de dados fica aberto, em vez de ser aberto e fechado a cada página.
- **Recuperação depois de uma queda do servidor:**
  - o servidor podia não abrir mais quando uma transação aberta tinha mudado uma linha de página;
  - alteração não confirmada podia ficar gravada depois de um `ROLLBACK` até um savepoint;
  - linhas confirmadas podiam sumir em tabela com linhas idênticas;
  - linha com mais de 7.000 bytes alterada em transação aberta podia ficar ilegível;
  - uma segunda queda, durante a recuperação, podia duplicar linhas.
- **`KILL` e `ROLLBACK IMMEDIATE`** interrompem o lote em execução; nada dele é gravado depois.
- **Outros casos da recuperação depois de uma queda:**
  - tabela alterada duas vezes na mesma transação podia perder as linhas confirmadas se o servidor caísse de novo durante a recuperação;
  - tabela criada por `SELECT INTO` em transação não confirmada continuava existindo;
  - página que não chegou inteira ao disco é refeita pelo log. Sem isso, só a tabela dela fica ilegível, com aviso no `cassql.log`;
  - falha de disco durante a recuperação interrompe a abertura sem cortar o log, e a próxima abertura recomeça;
  - índices que não correspondem ao catálogo são refeitos na abertura, e o `DBCC CHECKDB` passa a conferi-los.
- **Deadlock (1205) encerra a transação da vítima:** ela continuava aberta. O programa que repetia a transação ficava dentro da antiga, o `COMMIT` não gravava, e tudo se perdia, sem erro, quando a conexão fechava. Quem confirmava depois do 1205 podia gravar a transação pela metade. Agora ela é desfeita no fim do lote, e um `ROLLBACK` depois disso, sem conferir `@@TRANCOUNT`, dá 3903, como no SQL Server. Dentro de `CATCH` ela só pode ler: gravar ou confirmar dá 3930, e o lote que termina sem `ROLLBACK` dá 3998.
- **`XACT_ABORT ON` em procedure chamada pelo programa (`CommandType.StoredProcedure`):** um erro com a transação já aberta passa a desfazê-la, como no lote. Antes o `COMMIT` gravava o que veio antes do erro. `Rollback()` depois do erro continua funcionando; `Commit()` passa a falhar; o texto `ROLLBACK` dá 3903, salvo com `IF @@TRANCOUNT > 0`.
- **Cancelar a consulta (botão Cancelar, `SqlCommand.Cancel`, tempo limite do cliente)** encerra o lote inteiro, inclusive em `TRY`, procedure, gatilho e `WHILE`. Antes só o comando em curso parava: os seguintes, e o `CATCH`, rodavam e gravavam. O comando em curso é desfeito. A transação aberta continua aberta com `XACT_ABORT OFF` e é desfeita com `ON`.
- **`SET LOCK_TIMEOUT` vale nas esperas por trava:** a espera durava sempre 5 s, qualquer que fosse o valor. Agora segue o que a sessão pediu, e 0 não espera. O reset da conexão do pool volta ao padrão. O comando só aceita número inteiro: variável dá 102, como no SQL Server.
- **`sp_getapplock`:** em deadlock devolve -3, e não mais -1; a transação continua aberta. O `KILL` e o cancelamento interrompem a espera na hora. Com prazo 0, nunca dá deadlock.
- **Busca em coluna de texto com índice** perdia, sem erro, as linhas que só diferem em maiúsculas: `WHERE nome = 'ana'` não achava `'Ana'`. Agora acha as mesmas linhas que a leitura da tabela. A coluna passa a guardar a collation declarada, ou a do banco.
- **`JOIN` entre colunas de tipos diferentes** (`int` com `varchar`, `decimal` ou `float`, `date` com `datetime`) agora acha os pares. Antes não achava nenhum, sem avisar, e um `DELETE` com `LEFT JOIN ... WHERE b.id IS NULL` podia apagar a tabela inteira.
- **`UPDATE` e `DELETE` com `FROM`:** alvo ambíguo é recusado (1011, 1012, 1013 ou 8154), assim como CTE ou subconsulta como alvo pelo `FROM` (4405) e view com `INSTEAD OF` em `JOIN` (414 ou 415). `MERGE` com uma CTE como alvo também é recusado: antes gravava na tabela que tivesse o nome da CTE.
- **`İ` e `i`** agora são diferentes no `=` e no `JOIN`, como no SQL Server. Continuam iguais em collation sem acento (`CI_AI`).
- **`WHILE` e `GOTO`** não param mais em 100.000 voltas. O laço parava no meio com o erro 50000, e o resto do lote gravava.
- **Muitas mensagens (`PRINT`) num lote** não deixam mais a resposta cada vez mais lenta.
- **Parada do servidor:** um comando demorado não impede mais a parada limpa. Ele tem cerca de 1 s para terminar e depois é interrompido e desfeito.
- **`RESTORE` e índices:** o `RESTORE` não refazia os índices. Os criados com `CREATE UNIQUE INDEX` deixavam de recusar valores repetidos, mesmo após reiniciar. Agora são refeitos no servidor e na linha de comando. Se o backup já tiver repetidas, as linhas são mantidas, novas são recusadas, e um aviso cita a tabela e o índice.
- **Banco recriado ou restaurado com o mesmo nome:** depois de `DROP DATABASE`, o banco novo herdava `SINGLE_USER`, `RESTRICTED_USER` ou `READ_ONLY` do apagado. Para limpar um banco que já ficou assim, use `ALTER DATABASE [banco] SET MULTI_USER` ou `SET READ_WRITE`.
- **Banco em `READ_ONLY` ou `OFFLINE`:** a gravação vinda de outro banco agora é recusada (3906 e 942). Vale para nome de três partes, sinônimo, gatilho, `NEXT VALUE FOR` e `DEFAULT` com sequência desse banco. Pela view, decide o banco da tabela base.
- **`sp_rename` para um nome já usado** apagava o índice, a restrição, a view, a procedure, a função ou o gatilho, mesmo dando erro. Agora recusa com 15335 sem mudar nada. `ALTER SCHEMA ... TRANSFER` para um esquema que já tem o nome dá 15530.
- **Dono do banco:** `ALTER AUTHORIZATION ON DATABASE` e `sp_changedbowner` trocam o dono, com as permissões do SQL Server, e `sys.databases` e `sp_helpdb` mostram o dono real. Em schema, objeto ou papel, `ALTER AUTHORIZATION` continua sem efeito, e agora avisa.
- **`cassql-cli`:** `checkdb` mostra índice ainda não construído como aviso, e não como erro. `restore` recusa, sem alterar nada, um nome que ainda guarda chaves, certificados ou usuários de um banco que não existe mais; use o `RESTORE DATABASE` pelo servidor.

### Segurança

- **casSQL Agent:** criar, alterar, executar e consultar trabalhos passa a exigir `sysadmin` (erro 229). Antes qualquer login podia criar um trabalho, que rodava como `sa`. Trabalhos cujo dono não é `sysadmin` deixam de executar: revise-os e troque o dono com `sp_update_job`.
- **Instalador Windows:** fora de `Program Files`, a pasta do programa não fica mais gravável por usuários comuns, também na atualização. Só aceita pasta nova na raiz de um disco.
- **Arquivos secretos no Windows:** `security.json`, chaves, auditoria e `sa-password.txt` ficam restritos a SYSTEM, Administradores e ao dono.
- **Permissões são do objeto, não do nome:** acompanham `sp_rename` de objeto e coluna, e não passam para outro objeto criado com o nome antigo. `ROLLBACK`, savepoint e queda devolvem as que a transação mudou em objetos. `RESTORE` sobre banco existente não entrega mais a um objeto o `GRANT` dado a outro; na dúvida, o `GRANT` sai, com o comando para refazê-lo na mensagem e no log, e o `DENY` fica.
- **Gravar por uma view** exige `SELECT` nela para ler colunas (`WHERE`, `OUTPUT`, `SET col += 1`; erro 229).
- **View, gatilho e `DEFAULT` que usam outro banco** passam a conferir as permissões nele. Veja os Limites.
- **Papéis e usuários:** só quem pode alterar o papel inclui ou retira membros, e só `db_owner` ou `sysadmin` mexem nos papéis fixos. `DENY ALTER` e `DENY CONTROL` num papel ou usuário passam a valer, salvo para o dono do banco, `sysadmin` e `ALTER USER ... WITH LOGIN` sem outra opção, que exige `CONTROL` no banco. `sp_change_users_login` exige `db_owner` ou o dono do banco.
- **Chaves de criptografia:** se `smk.json` faltasse, o servidor criava outra chave e substituía a `smk.kek`, sem aviso, e as chaves existentes deixavam de abrir. Agora o comando falha com o erro 33094, diz qual arquivo falta e não altera nenhum. Devolva o arquivo e repita o comando.

### Atenção

- **Leituras não reservam linhas:** `UPDLOCK`, `HOLDLOCK`, `XLOCK`, `REPEATABLE READ` e `SERIALIZABLE` são aceitos, mas outra sessão pode alterar o que você leu, e gravar depois apaga a alteração dela sem erro. Prefira um só comando: `UPDATE t SET saldo = saldo - 1 WHERE id = 1`. Se precisar ler antes, comece a transação com `UPDATE t SET saldo = saldo WHERE id = 1` em todos os programas que gravam a linha. Isso só reserva linha que já existe.
- **Se você usou `RESTORE` na 0.2.0 ou copiou a pasta de dados sem o `indexes.json`, procure valores repetidos** nos índices criados com `CREATE UNIQUE INDEX`. Esta versão os refaz ao abrir, mantém as linhas e recusa novas repetidas. O `DBCC CHECKDB` acusa erro até você corrigir as antigas.
- **Confira as tabelas que passaram por `DROP COLUMN` em versão anterior:** os valores podem estar na coluna errada, e a atualização não os conserta. Antes de atualizar, pare o servidor, copie a pasta de dados e compare os valores dessas tabelas. Se a linha tem mais valores que colunas, o `ALTER TABLE` que mexe em colunas é recusado (4922).
- **O `DBCC CHECKDB` não encontra todos esses casos.** Ele avisa quando o nome da coluna difere do armazenamento, o que também acontece depois de um rename normal. Ele não avisa se:
  - a coluna excluída foi criada de novo com o mesmo nome, no fim da tabela;
  - outra coluna recebeu depois o nome da excluída;
  - um `ALTER TABLE` desta versão já regravou a tabela. Nesse caso, o aviso fica só no `cassql.log`.
- `ALTER TABLE` recusa coluna usada por chave, índice, `CHECK`, FK ou coluna calculada (4922), `NOT NULL` sem `DEFAULT` em tabela com linhas (4901) e `NOT NULL` com valores nulos (515). Também espera as transações abertas na tabela.
- **Para voltar à 0.2.0 com banco renomeado que tenha master key ou certificado:** ela não abre essas chaves. A cada banco renomeado pela primeira vez, o servidor guarda as chaves dele em `keystore.antes-de-renomear.json`, na pasta de dados. Volte o nome do banco ainda nesta versão, pare o servidor e restaure essa cópia como `keystore.json`; chaves criadas depois dela se perdem.
- `ALTER TABLE` que muda colunas copia a tabela para a memória e bloqueia o servidor durante a gravação. O espaço das linhas antigas no arquivo não é reaproveitado.
- **Pare o servidor normalmente antes de atualizar.** Se a 0.2.0 caiu, abra a pasta direto nesta versão, que recupera melhor. Ainda assim, o log que ela deixa numa queda não identifica linhas idênticas de tabela sem chave, e algumas podem se perder.
- Depois de uma queda, a recuperação guarda na memória as linhas citadas no log e pode deixar no arquivo de dados algumas páginas sem uso.
- **Para voltar à 0.2.0 depois de uma queda,** abra e encerre antes a pasta uma vez nesta versão. Sem isso, a 0.2.0 pode recuperar dados errados.
- **Quem disputa a mesma linha ou chave agora espera** até 5 s, ou o que a sessão pedir com `SET LOCK_TIMEOUT`, e pode receber 1222 ou 1205:
  - **1222 (prazo esgotado):** a transação continua aberta. Repita o comando ou faça `ROLLBACK`. Com `SET XACT_ABORT ON` ela é desfeita.
  - **1205 (deadlock):** a transação acabou. Fora de `CATCH`, repita-a desde o `BEGIN TRANSACTION`; dentro de `CATCH`, faça antes `IF @@TRANCOUNT > 0 ROLLBACK`.
  - **Na 0.2.0,** faça `IF @@TRANCOUNT > 0 ROLLBACK` depois de todo 1205, também fora de `CATCH`.
- **`JOIN` entre número e texto que não converte agora dá erro 245;** antes, não achava nenhuma linha e não avisava. O erro pode aparecer mesmo quando o `WHERE` descartaria esse texto. Use `TRY_CAST` na coluna de texto. Um único texto que não converte, ou uma coluna com tipos misturados, também deixa a consulta lenta.
- **Em `INSERT`, `UPDATE` e `DELETE` por uma view, use o nome da coluna na view.** Antes o `WHERE` e o `SET` só aceitavam o nome da tabela; quem escreveu assim passa a receber 207 ou 4104. Em `CREATE VIEW v AS SELECT x AS a FROM t`, troque `UPDATE v SET a = 1 WHERE x = 5` por `... WHERE a = 5`.
- **Tabela com `UNIQUE` ou `PRIMARY KEY` sobre chaves já repetidas:** `ADD`, `ALTER` e `DROP COLUMN` são recusados com o erro 1505, sem alterar os dados. Apague as repetidas ou remova a restrição com `ALTER TABLE ... DROP CONSTRAINT`.
- **Desempenho:** a primeira abertura refaz os índices (cerca de 7,5 s em 1 milhão de linhas com dois índices). O `RESTORE` demora mais em bancos com índices, e isso se repete a cada log aplicado. Gravar em tabela com índice em coluna de texto pode ficar mais lento; esse custo não foi medido com segurança.
- **A `cassql-cli` (`checkdb` e `backup`) precisa de permissão de gravação na pasta de dados.** Na primeira vez em que abre uma pasta da 0.2.0, ela refaz os índices e grava nela. Para conferir sem alterar, use uma cópia gravável.
- **Guarde juntos, na mesma cópia, `smk.json`, `smk.kek` e `keystore.json`**, em local protegido: quem tem os três pode abrir as chaves. O `.bak` não os inclui. Com as chaves já abertas em memória, a falta de um arquivo só aparece depois de reiniciar.
- **Papéis comuns dentro de `db_owner`:** quem pode alterar o papel comum pode se incluir nele e receber tudo o que o `db_owner` pode, como no SQL Server. Evite.
- **`GRANT`, `DENY` e `REVOKE` em objeto** esperam a transação que o mudou (1222), e o `ROLLBACK` os desfaz; em schema e banco, não. Restaurar backup de outro servidor retira os `GRANT` dos objetos substituídos. Confira os `GRANT` de schema depois de restaurar. Permissões herdadas por engano em versões anteriores não são corrigidas.
- **`CREATE INDEX` e `DROP INDEX` dentro de transação:** se o servidor cair antes do `COMMIT`, a mudança no índice permanece. Depois de uma queda, confira os índices.
- **Pasta de dados de versão mais nova:** se uma versão futura mudar o formato, o servidor, a linha de comando e o instalador recusam abri-la, sem alterar nada. O instalador só confere a pasta `data` dentro da pasta de instalação.
- **Volta para a 0.2.0 com tabela ilegível:** antes, apague-a com `DROP TABLE` nesta versão e pare o servidor normalmente. Sem isso, a 0.2.0 abre sem avisar e pode esvaziar os índices de outras tabelas: as linhas continuam lá, mas as buscas por chave deixam de achá-las.

### Limites conhecidos

- **`RESTORE` recusado com "Páginas inválidas no staging do RESTORE" (824):** uma página danificada de linha grande (mais de 7.000 bytes) impede o `RESTORE` de qualquer banco, mesmo depois de apagar a tabela. O passo a passo está no [README](README.md#restore-recusado-por-página-danificada).
- **Arquivo da pasta de dados preso por outro programa** (antivírus, backup, nuvem) durante `CREATE TABLE`: se o servidor cair depois, a tabela e as linhas confirmadas podem se perder. Tire a pasta de dados desses programas. Existe também na 0.2.0.
- **Permissão retirada durante a espera:** o comando que já esperava a tabela quando o `DENY` foi confirmado junto com o `ALTER TABLE` ainda termina com a permissão antiga.
- **`SET LOCK_TIMEOUT -1`, ou sem `SET`, espera 5 s,** e não sem limite. `sp_getapplock` sem `@LockTimeout` espera 1 s, e a trava obtida depois de esperar devolve 0, e não 1: teste `@r < 0`.
- **`IF`, `WHILE`, `SET`, `DECLARE`, cursor e argumento de `EXEC`** que esperam um `ALTER TABLE` podem receber 1222. Repita o comando.
- **Dentro do `CATCH` de quem recebeu 1205:** `ALTER DATABASE`, `DBCC CHECKIDENT ... RESEED` e `sp_addextendedproperty` ainda executam. Faça `ROLLBACK` antes deles.
- **Erro de conversão (245) com `XACT_ABORT OFF`**, fora de `TRY`: o restante do lote continua e grava, e a transação segue aberta. No SQL Server, o lote para e a transação é desfeita. Em `TRY`, um `COMMIT` no `CATCH` grava o que veio antes do erro. O mesmo vale para gravar em banco `READ_ONLY` dentro de transação (3906). Use `SET XACT_ABORT ON`, ou `TRY` com `ROLLBACK` no `CATCH`.
- **Cancelar uma gravação grande** só tem efeito quando ela termina; então ela é desfeita. Desfazer pode demorar bem mais que o comando: com 100 mil linhas, o `DELETE` levou 2,6 s e o `ROLLBACK`, 79 s.
- **Resultados e mensagens de um lote** ficam na memória até ele acabar. Passar de 5 milhões, somadas as procedures que chama, dá o erro 701. O teto conta itens, e não bytes: linhas largas podem esgotar a memória antes. Use `SET NOCOUNT ON` e tire `PRINT` e `SELECT` do laço.
- **`CHECK` e `FOREIGN KEY` em tabela com dados:** `ALTER TABLE ... ADD CONSTRAINT` e `WITH CHECK CHECK CONSTRAINT` não conferem as linhas existentes, e `is_not_trusted` mostra sempre 0. Procure as violações antes de criar a restrição.
- **`MERGE`** não dispara o gatilho de `UPDATE`, não aceita tabela temporária nem variável de tabela como alvo (208) e, com tipos diferentes, compara linha a linha, como o `UPDATE` e o `DELETE` com o alvo fora do `FROM`.
- **Colunas `_CS_AS` e binárias:** as comparações ainda ignoram maiúsculas, e `WHERE coluna = 'a'` também devolve `'A'`. Em coluna criada nesta versão com índice só nela, a consulta com o valor escrito no texto devolve só `'a'`, que é o certo; com parâmetro, devolve os dois. `PRIMARY KEY` e `UNIQUE` recusam `'A'` quando já existe `'a'`. Coluna criada na 0.2.0 precisa de `ALTER COLUMN ... COLLATE`. `COLLATE` com nome inexistente é aceito.
- **`CREATE UNIQUE INDEX` em coluna de texto** compara o texto exato e aceita `'A1'` e `'a1'` juntos, como na 0.2.0; o SQL Server recusa. `PRIMARY KEY` e a restrição `UNIQUE` recusam. Para não aceitar repetidas que só mudam maiúsculas, use a restrição.
- **Texto:** `'AB'` e `'AB' + CHAR(0)` são diferentes; no SQL Server são iguais em várias collations. Em `CI_AI`, `İ` e `i` são iguais no `=` e no `JOIN`, mas não em `IN`, `GROUP BY`, `DISTINCT` e `UNIQUE`.
- **`ON` do `JOIN`:** em `RIGHT` e `FULL JOIN`, um texto que não converte não dá 245 se outra condição descartar o par. Divisão por zero e estouro podem dar erro mesmo quando uma condição escrita depois descartaria o par: escreva-a antes.
- **`localhost,1433`** pode esgotar o tempo de conexão. Use `127.0.0.1,1433`.
- **Banco `READ_ONLY`:** `UPDATE`, `DELETE` e `INSERT ... SELECT` são recusados mesmo sem linhas a gravar. Criar `DEFAULT` com sequência de outro banco é aceito.
- **`RESTORE` de backup do SQL Server sobre um banco existente** em `SINGLE_USER` ou `RESTRICTED_USER`: ele continua assim, mesmo que `sys.databases` mostre `MULTI_USER`. Execute `ALTER DATABASE [banco] SET MULTI_USER`.
- **Nomes:** `ADD CONSTRAINT` aceita o nome da `PRIMARY KEY` de outra tabela, e `sp_rename` alcança só uma delas. `sp_rename` com nome só de espaços é recusado (15004).
- **Segurança, mais permissivo que o SQL Server:** `IDENT_CURRENT` devolve valor sem permissão na tabela; `INSERT` não exige `EXECUTE` na função do `DEFAULT` do próprio banco; `ROLLBACK` não desfaz a troca de dono do banco; `sp_adduser` sem papel funciona para `db_accessadmin` e `db_owner`; `GRANT ALTER ON ROLE::db_owner` é aceito sem efeito.
- **Segurança, mais restritivo:** `TRUSTWORTHY` e `DB_CHAINING ON` dão 5058; gatilhos `ON DATABASE` e `ON ALL SERVER` dão 40517; view sobre outro banco, fora a de uma tabela só, exige `SELECT` nas tabelas; `UPDATE` e `DELETE` por view de outro banco com subconsulta ou função no `WHERE` dão 40517; o dono dado em `CREATE ROLE ... AUTHORIZATION` é ignorado; `ALTER` ou `CONTROL` só naquele papel não muda os membros.
- **Cluster, três gerações por nó:** voltar de uma queda com gravação nova e instalar um snapshot criam, cada um, uma pasta `engine-<uuid>`. Nenhuma é apagada sozinha. Com três, o nó não instala snapshot e, na próxima queda com gravação nova, não abre (`Limite de gerações SQL Raft atingido`). Os dados confirmados continuam nos outros nós. O [README](README.md#cluster-raft-experimental) diz como liberar espaço.
- **Cluster, queda durante um snapshot:** se um nó cair enquanto instala um snapshot recebido, ou enquanto grava o log, ele pode não voltar a abrir. Preserve a pasta e substitua o nó por um de ID novo (exige TLS por nó). Não reuse o mesmo ID com a pasta vazia.
- **Cluster, disco lento:** se o disco do líder parar por cerca de 2 s ou mais numa gravação, o cluster pode trocar de líder, e a escrita em curso pode ficar com resultado incerto: confira antes de repetir.

### Alterado

- **Docker:** imagem pronta `webfinan/cassql` (Intel/AMD de 64 bits), só com o motor e a linha de comando, e com checagem de saúde. O `docker-compose.yml` passa a usá-la, em vez de compilar o código.
- **TDE:** `ALTER DATABASE ... SET ENCRYPTION ON` passa a falhar com o erro 33106, assim como `= ON`, `SUSPEND` e `RESUME`. Antes era aceito e `sys.dm_database_encryption_keys` informava `ENCRYPTED`, mas nenhum dado era cifrado em disco. `SET ENCRYPTION OFF` continua aceito e limpa a marca de versões anteriores; enquanto ela existir, o servidor avisa no log ao abrir.

### Removido

- Rastreio temporário de SQL em arquivo pela variável de ambiente `CASSQL_W2_TRACE`.

---

## [0.2.0] - 2026-12-21

Primeira publicação da `0.2.0`. Reúne as mudanças abaixo e as de "Concluído no código em 2026-12-11", que estavam prontas e não tinham sido publicadas. Pré-lançamento anterior: `v0.2.0-rc.1`.

### Adicionado

- **Microsoft Entra (FEDAUTH), experimental:** negociação FEDAUTH no servidor standalone com TLS (TDS 8.0 Strict e 7.4 sob TLS), validação do token por um auxiliar .NET 10 (`tools/cassql-entra`, que não vem nos pacotes: compile à parte) e os seis métodos no casStudio (TDS 8.0 Strict; Integrado só no Windows). Configuração em `entra` (`helper`, `tenant_id`, `audience`, `resource`) no servidor e em variáveis `CASSQL_ENTRA_*` no casStudio. O servidor não cai para a senha SQL. Faltando 120 s para o token vencer e sem transação aberta, o casStudio reconecta com token novo (no interativo, no pedido seguinte); o servidor confere a validade a cada pacote e encerra a sessão com token vencido. O auxiliar guarda o metadata OIDC em `<data_dir>/entra-oidc-cache` por 12 h; com chave desconhecida no token, força uma nova busca no máximo a cada 5 min. **Testado só com emissor OIDC de teste (16 cenários); nenhum dos seis métodos foi homologado num tenant Entra real.**
- **CI:** toolchain Rust fixada em `rust-toolchain.toml` (1.100.1), Clippy com `--all-targets`, Actions fixadas por SHA, restauração NuGet com lockfile e job manual ou noturno com os E2E de cluster (sharding, reposição de nó e mTLS).
- **Cluster Raft experimental:** configuração opt-in, gateway TCP `rw` para o líder e `ro` para réplicas com fallback na porta somente leitura do líder. O subconjunto suporta RPC escalar, preparados por conexão, reset de pooling, transações `READ COMMITTED`, segurança replicada e jobs T-SQL coordenados. Leituras `ro` exigem `ReadIndex` fresco. O mesmo membro pode reabrir após encerramento limpo ou recuperar após queda com snapshot local e log confirmado íntegro. Standalone continua padrão.
- **Redirecionamento TDS no Raft:** entradas opcionais emitem `ENVCHANGE` tipo 20 no login, com destino TLS verificado e seleção por liderança/quórum. Os gateways TCP continuam disponíveis para clientes sem Routing.
- **Sharding experimental:** mapa de partição versionado, roteamento por chave `INT` e transações distribuídas de inserção, com decisão por quórum e retomada da finalização.
- **Autenticação do Windows:** negociação SSPI via TLS, vínculo por SID para logins individuais `FROM WINDOWS` e opção no casStudio para Windows. O cliente exige certificado TLS validado e TDS 8.0 Strict. Logins Windows não aceitam senha SQL nem alteração de política de senha pelo casSQL.
- Pacote DMG para macOS.

### Corrigido

- **`KillDatabase` do SMO e "Fechar conexões existentes" do SSMS davam erro 3702:** `KILL` e `ALTER DATABASE ... SET SINGLE_USER WITH ROLLBACK IMMEDIATE` passam a encerrar a conexão das outras sessões, e `DROP DATABASE` espera até 5 s o rollback delas. `ROLLBACK AFTER n` é tratado como imediato. Biblioteca SMO 181.48.0: 43 de 43 cenários (antes 42), contra o ZIP Windows candidato; a interface gráfica do SSMS não foi testada.
- **Regras de segurança iguais no standalone e no Raft:** `DENY` no `GRANT` e em `ALTER ANY USER`, `ALTER ANY ROLE` e `ALTER ANY SERVER ROLE`, a posse de papéis no `DROP` e a falha de auditoria valiam só no Raft. No standalone, um `DENY` explícito não impedia a escalada.
- **Logon SQL do Raft:** passa a seguir o bloqueio por tentativas falhas e a auditar a falha; no máximo 32 logons simultâneos.
- **Nó Raft com falha de durabilidade** encerra o processo em vez de seguir atendendo; snapshot adiado gera aviso no log.
- `CREATE LOGIN` sem senha ou com fonte externa não suportada deixa de criar um login SQL com senha implícita. Solicitações SSPI/FEDAUTH que o servidor não pode autenticar são rejeitadas no logon.
- Sessão de um login removido deixava de passar pela autorização. Agora só `--no-auth` e sysadmin dispensam a conferência, e `DROP LOGIN` recusa login conectado (15434).
- `ALTER USER ... WITH LOGIN` passa a exigir `CONTROL` no banco e recusa usuário sem login (33016), troca entre SQL e Windows (33017) e login já mapeado (15063).
- `auth_scheme` (`sys.dm_exec_connections`, `CONNECTIONPROPERTY`) e o SID de `sys.dm_exec_sessions` refletem o logon real. Falhas de logon Windows entram na auditoria.
- casStudio: banco vazio aplica o banco padrão do logon; projetos só reutilizam conexão com o mesmo método e CA; logon Windows pode ser criado pela interface.
- `POWER` preserva o tipo numérico aplicável; `DATEDIFF` e `DATEDIFF_BIG` consideram o deslocamento de `datetimeoffset`.
- A CLI devolve código de saída diferente de zero em falha SQL; o casStudio evita reenviar lotes que podem ter sido executados.

### Não homologado nesta versão

- Os seis métodos Microsoft Entra em tenant real.
- Interface gráfica do SSMS 21/22 (só a biblioteca SMO 181.48.0 foi testada), login sem `sysadmin` em cópia de dados real e Kerberos em domínio Windows (só NTLM com conta local).
- Pacotes macOS sem assinatura nem notarização.

### Concluído no código em 2026-12-11

#### Adicionado

- **Bancos do SQL Server com vários arquivos e filegroups:** conferidos valor a valor (SQL Server 2019 e 2025) em tabelas espalhadas por vários `.ndf`, em filegroups diferentes, particionadas entre filegroups, com LOB em filegroup próprio, reconstruídas em outro filegroup e em filegroup somente leitura, por `.bak` completo e por `FOR ATTACH`.
- **Backup parcial (`READ_WRITE_FILEGROUPS`)** no `RESTORE DATABASE` de `.bak` Microsoft: importado como um completo; a tabela de um filegroup ausente do backup é ignorada com nota, não criada vazia.
- **`FOR ATTACH` só com o `.mdf`:** os `.ndf` registrados no arquivo primário e não informados são abertos no caminho gravado; se faltar algum, erro 5120 citando o arquivo, como no SQL Server.
- **Filegroup memory-optimized:** o backup é lido (o contêiner não quebra mais a leitura) e as tabelas em disco são importadas; as memory-optimized não, e a mensagem do `RESTORE` avisa.
- **Expressões regulares do SQL Server 2025:** `REGEXP_LIKE`, `REGEXP_REPLACE`, `REGEXP_SUBSTR`, `REGEXP_INSTR`, `REGEXP_COUNT` e as funções de tabela `REGEXP_MATCHES` e `REGEXP_SPLIT_TO_TABLE`, com flags `i`, `m`, `s` e `c` e os erros 19300 (padrão inválido), 19301, 19302, 19303 e 19311 (entrada acima de 2 MB); padrão acima de 8000 bytes dá erro 19300 (a página não documenta o número). Motor próprio em Rust, sem dependência nova, com a sintaxe do RE2 e tabelas Unicode 15.1 embutidas. É uma Pike VM (simulação de NFA, sem backtracking), não um DFA como o RE2: o custo é proporcional ao tamanho do texto vezes o tamanho do padrão compilado, e padrões hostis medidos em release levaram de 12 s a minutos por chamada. Por isso a busca é limitada a 128 MiB de memória por chamada (sessões simultâneas somam: N sessões, até N × 128 MiB; acima do teto, erro 701) e a cerca de 2 bilhões de passos por busca e 3 bilhões somados entre todos os casamentos da chamada (uns 10 s de CPU; acima, erro 8623, o texto oficial de "recursos internos esgotados"), pode ser cancelada pelo ATTENTION do cliente (erro 3617; `CommandTimeout` de 2 s e `SqlCommand.Cancel()` voltaram em cerca de 2 s e 1 s) e `REGEXP_LIKE` roda sem capturas; as demais funções só calculam os grupos que a chamada pede (`REGEXP_MATCHES` calcula todos e pode dar 8623 com centenas de grupos). Caso conhecido que segue lento: `(?s).*b|a` sobre 20 mil caracteres `a` leva cerca de 6,5 s em release (quadrático); o limite desse padrão fica perto de 24 mil caracteres (25 mil dá o erro 8623), e sobre 40 mil o teto da chamada (3 bilhões de passos) dá 8623 em cerca de 10 s. Saída de `REGEXP_REPLACE` acima de 16 MiB dá erro 8152, assim como a de `REGEXP_MATCHES`, contada em bytes e conferida a cada grupo (o pico de memória fica perto do teto). O último padrão compilado fica em cache por thread (programa de até 256 KiB): `WHERE REGEXP_LIKE(coluna, '\p{L}+\d+@', 'i')` sobre 100 mil linhas caiu de 9,7 s para 0,4 s. `REGEXP_LIKE`, `REGEXP_MATCHES` e `REGEXP_SPLIT_TO_TABLE` exigem nível de compatibilidade 170 (abaixo dele: erro 195 para `REGEXP_LIKE` e 208 para as de tabela); as demais funcionam em qualquer nível. Grupo nomeado só como `(?P<nome>re)`; `(?<nome>re)` é recusado, como no SQL Server. Diferenças conhecidas: `\C` casa 1 caractere; aninhamento de grupos limitado a 200; o ponto em que o padrão é recusado por tamanho difere do RE2; as tabelas Unicode podem divergir das do SQL Server; `REGEXP_LIKE` na lista do `SELECT` é aceito e devolve `bit` (o SQL Server recusa); padrões diferentes alternados na mesma consulta recompilam a cada linha.
- **Funções escalares do SQL Server 2025:** `BASE64_ENCODE`, `BASE64_DECODE` (entrada inválida: erro 9803), `UNISTR` (erros 9841, 9842 e 9843; o escape dobrado vira o próprio caractere, `UNISTR(N'C:\\Logs')` = `C:\Logs`, como descreve a MSSQLTips, sem conferência num SQL Server real), `EDIT_DISTANCE`, `EDIT_DISTANCE_SIMILARITY`, `JARO_WINKLER_DISTANCE`, `JARO_WINKLER_SIMILARITY`, `SUBSTRING(expressão, início)` com o terceiro argumento opcional, `DATEADD` com `number` `bigint` (estouro do tipo: erro 517), `VECTOR_NORM`, `VECTOR_NORMALIZE` e `VECTORPROPERTY`. Os testes reproduzem os exemplos das páginas oficiais. Nas funções fuzzy, entrada acima de 8000 caracteres dá erro 8116 (a página não aceita `(n)varchar(max)`), `maximum_distance` interrompe o cálculo sem mudar o resultado e `COLLATE` num argumento escolhe a collation da comparação (`EDIT_DISTANCE('ABC' COLLATE Latin1_General_BIN2, 'abc')` = 3; dois `COLLATE` diferentes dão o erro 468, conflito de collation). `BASE64_ENCODE`/`BASE64_DECODE` de tipo desconhecido (variável `max`) são anunciados `(max)`, sem corte em 8000. Custo medido com duas entradas de 8000 caracteres: `EDIT_DISTANCE` 5,8 s em build de depuração e 360 ms em release; com `maximum_distance` 0, 6 ms (depuração); `JARO_WINKLER_*` 19 ms (depuração). Limitações: `EDIT_DISTANCE` é Levenshtein e não conta transposição adjacente como 1 (a página descreve Damerau-Levenshtein, mas os exemplos dela só batem com Levenshtein); `JARO_WINKLER_SIMILARITY` arredonda, então `Colour`/`Yellow` dá 56 e `Microsoft`/`Msft` dá 51 onde o exemplo F da página mostra 55 e 50 (truncados; os outros exemplos da página arredondam); com collation `SQL_*` não binária as funções fuzzy calculam, onde o SQL Server recusa; no SQL Server 17.0.1000.7 essas funções eram preview (GA a partir do CU11), no casSQL estão sempre habilitadas; a regra de collation UTF-8 do `UNISTR` (erro 9844) não é aplicada; funções de vetor só com `float32`.
- **Sintaxe e agregados do SQL Server 2025:** operador `||` de concatenação ANSI (mesma precedência do `+`; `NULL` em qualquer lado dá `NULL`, independente de `CONCAT_NULL_YIELDS_NULL`; `|` e `|=` continuam bit a bit), atribuição composta `||=` (mesma regra de `NULL`; a página documenta só `variável ||= expressão`; `UPDATE ... SET coluna ||= ...` também é aceito e respeita o tamanho da coluna), `CURRENT_DATE`, agregado `PRODUCT()` (tipos de retorno da página; estouro: erro 8115; `PRODUCT(money)` é `money` quando o tipo do argumento é conhecido, e de `VALUES` ou de uma expressão calculada numa subconsulta sai `decimal(38,6)`) e `JSON_OBJECTAGG` e `JSON_ARRAYAGG` (`NULL ON NULL`, `ABSENT ON NULL` e `ORDER BY` no array; o resultado de `JSON_OBJECT`, `JSON_ARRAY`, `JSON_QUERY`, `JSON_MODIFY`, de outro agregado JSON ou de `CAST(... AS JSON)` entra como JSON, com o texto e a ordem das chaves preservados, e uma coluna `json` entra como texto; `decimal` sai com todos os dígitos e a escala do tipo (`100.00`); `PRODUCT(money)` também é `money` dentro de expressão e com `OVER`). No `||` o lado que não é texto passa pela conversão do `CAST` sem estilo (`datetime || 'a'` dá `Jul 29 2025  8:33PMa`). Limitações: o corte em 8000 bytes do `||` com tipos que não são `max` não é aplicado; `||=`, `||` e `+=` não cortam o resultado no tamanho declarado da variável (`DECLARE @s VARCHAR(3) = 'abc'; SET @s ||= 'def'` dá `abcdef`; o `+=` já se comportava assim); `RETURNING JSON` é aceito e ignorado (a saída é `nvarchar(max)`); `JSON_OBJECTAGG` e `JSON_ARRAYAGG` em grupo vazio devolvem `NULL`.
- **Catálogo do SQL Server 2025:** `sys.databases.is_optimized_locking_on` (sempre 0) e, em `sys.columns` e `sys.all_columns`, `vector_dimensions`, `vector_base_type` (0 = `float32`) e `vector_base_type_desc`, com `NULL` nas colunas que não são `vector`. O SMO do SQL Server 2025 consulta essas colunas sem `IF EXISTS` quando o servidor se anuncia 17.x.
- **Nível de compatibilidade 170** aceito e usado como padrão. `ALTER DATABASE ... SET COMPATIBILITY_LEVEL` só aceita 100, 110, 120, 130, 140, 150, 160 e 170; outro valor dá erro 15048 (`Valid values of the database compatibility level are 100, 110, 120, 130, 140, 150, 160 or 170.`, texto montado sobre o modelo de 5 valores da página de erros do SQL Server, e não copiado do SQL Server 2025). `vector(n)` com `n` fora de 1 a 1998 dá erro 42203.
- **Clientes SMO conferidos com a identidade 2025** (só a biblioteca SMO de cada versão; a interface gráfica de nenhum SSMS foi testada): a biblioteca do SSMS 21/22 (SMO 181.48.0, a que a Microsoft suporta para o SQL Server 2025) passou 42 de 43 cenários (43 de 43 depois da correção do erro 3702 em 2026-12-21), incluindo `Database.Create`, `Table.Create` (inclusive com `vector`), `Script()` completo (com `LEDGER`, `OPTIMIZED_LOCKING` e `ADR`) e a alteração do nível de compatibilidade. As do SSMS 19.2 e 20.2 (SMO 16.200 e 17.100) conectam e passaram 15 de 15 cenários, mas são anteriores ao SQL Server 2025 (a Microsoft as declara até o 2022): o SMO trata o servidor 17.x como `Version140`, então o `Script()` do banco sai sem `LEDGER`, `COMPATIBILITY_LEVEL` e `ACCELERATED_DATABASE_RECOVERY`, e `Database.Alter()` do nível de compatibilidade não envia nada (por T-SQL funciona). Conexão com `Encrypt=true` falha porque o casSQL não sobe com TLS por padrão, como na `v0.1.1`.

#### Alterado

- **O servidor se apresenta como SQL Server 2025 RTM (`17.0.1000.7`), e não mais como SQL Server 2022 (`16.0.1000.6`):** `@@VERSION` começa com `Microsoft SQL Server 2025 (RTM) - 17.0.1000.7 (X64)`; PreLogin e LOGINACK anunciam `17.0.1000.7` (o TDS continua 7.4 e 8.0); `SERVERPROPERTY('ProductVersion')` é `17.0.1000.7`, `ProductMajorVersion` é 17 e `@@MICROSOFTVERSION` é 285213672. `SERVERPROPERTY('Edition')` passa de `Developer Edition (64-bit)` para `Enterprise Developer Edition (64-bit)`, o nome do SQL Server 2025 para o `EditionID` -2117995310 (`EngineEdition` segue 3). A identidade fica em um só lugar no código (`crates/cassql-core/src/version.rs`). Ficaram como estavam, por falta de fonte documentada para o RTM 17: `SERVERPROPERTY('ResourceLastUpdateDateTime')` e `FULLTEXTSERVICEPROPERTY('UpgradeOption')`. `sp_server_info` mostra `DBMS_VER` = `casSQL 2025 (17.00.1000)`.
- **Banco novo nasce com nível de compatibilidade 170** (antes: 160). Banco existente mantém o nível, como no SQL Server. Ao abrir uma pasta de dados de versão anterior, só `tempdb`, `model` e `msdb` sobem para 170; `master` e bancos de usuário mantêm o nível, e banco gravado sem o campo assume 160. O `catalog_meta.json` ganha o campo `catalog_version` (0 = anterior ao 2025, 1 = atual). A migração roda uma vez, em memória, e não regrava o arquivo ao abrir (nem no `cassql-cli checkdb`); vai para o disco na primeira gravação normal do catálogo, junto com `catalog_version`. Só os campos `compatibility_level` e `catalog_version` mudam; o formato dos arquivos de dados não muda.
- **Voltar para a `v0.1.1` com a mesma pasta de dados funciona, com uma ressalva:** conferido com cópia de uma pasta real (896 tabelas, 1.948.242 linhas; contagens e SHA-256 iguais, `CHECKDB` sem erros). A `v0.1.1` ignora `catalog_version`, mas, se ela gravar o catálogo (qualquer `CREATE DATABASE`, por exemplo), o campo some; ao reabrir na versão nova, a migração roda de novo e sobrescreve com 170 o nível que você tinha escolhido em `tempdb`, `model` e `msdb` (medido: 140, 150 e 160 viraram 170). `master` e bancos de usuário não são afetados. Contorno: reaplicar os `ALTER DATABASE ... SET COMPATIBILITY_LEVEL`. A `v0.1.1` também restaura os `.bak` novos (`SoftwareVersionMajor` 17, `DatabaseVersion` 998). Objetos criados com sintaxe nova (`||`, `||=`, `JSON_*AGG`, `PRODUCT`, `CURRENT_DATE`) falham na `v0.1.1` (erros 102 e 156); uma tabela com `DEFAULT` que usa `||` recusa qualquer `INSERT` lá.
- **Versão interna do banco 998** (antes: 957): `sys.sysdatabases.version` e `DATABASEPROPERTYEX(..., 'Version')` dão 998, e backups novos do casSQL gravam `SoftwareVersionMajor` 17 e `DatabaseVersion` 998. Backups da `v0.1.1` (957, major 16) continuam restauráveis; `.bak` da Microsoft mostra a versão que o próprio arquivo traz. `sp_helpdb` mostra o nível real de cada banco. Históricos antigos de `msdb.dbo.backupset` aparecem com `database_version` 998 e `software_major_version` 17, porque o registro não guarda a versão.

#### Corrigido

- **`RESTORE FILELISTONLY` de `.bak` Microsoft:** `IsReadOnly`, `IsPresent` e `BackupSizeInBytes` (0 para arquivo ausente) passam a vir do backup; o contêiner memory-optimized sai como tipo `S` com `MaxSize` 0; arquivo removido do banco, que o backup ainda guarda, deixa de ser listado.
- **`DBCC CHECKPRIMARYFILE`** deixa de listar o arquivo removido do banco que o `.mdf` ainda guarda.
- **Coluna `decimal` calculada chegava corrompida ao cliente** (`SUM`, `AVG`, `PRODUCT`, `coluna * 1000`, subconsulta escalar, `UNION`, `SELECT INTO`): a precisão anunciada no TDS vinha da primeira linha e o codificador cortava os valores maiores das linhas seguintes. Agora a coluna calculada é anunciada como `decimal(38, s)`; coluna de tabela e `CAST(... AS decimal(p,s))` mantêm o tipo declarado. Conferido com `Microsoft.Data.SqlClient` 6.0 e `sqlcmd` (ODBC 17): cada valor lido igual ao calculado no cliente com `System.Decimal`. Anterior a esta versão (a `v0.1.1` tinha o defeito). A coluna calculada de `SELECT ... INTO` passa a nascer `decimal(38, s)` na tabela nova (o SQL Server cria a precisão que a regra de tipos calcula, `decimal(29,2)` para `d * 1000` com `d` `decimal(18,2)`); a `v0.1.1` criava a precisão da primeira linha e gravava o valor cortado. Isto corrige os casos testados; a classe "valor maior que o tipo declarado" segue aberta em variável, parâmetro e `RETURNS` (veja "Problemas conhecidos").
- **`ISNULL(coluna_decimal, outra)` devolvia valor cortado, inclusive gravado por `SELECT INTO`** (`ISNULL(s, d)` com `s` `decimal(5,3)` e `d = 1234567890.12` chegava cortado, `1912276` no `sqlcmd`): o 2º argumento passa a ser convertido ao tipo do 1º, como no SQL Server (arredonda à escala; erro 8115 se a parte inteira não couber, e nada é gravado). Vale também para `money` e para colunas `tinyint`, `smallint`, `int` e `bigint` (`ISNULL(tinyint_col, 300)` chegava como `44` e `ISNULL(int_col, 3000000000)` como `-1294967296`; agora dão erro e `SELECT INTO` não grava). Nos tipos pequenos o SQL Server numera o erro 220 (`Arithmetic overflow error for data type tinyint, value = 300`); o casSQL dá 8115, com o mesmo efeito.
- **`ISNULL(SUM(d), 0)`, `ISNULL(MAX(bigint), 0)` e `VALUES (1), (2.5)` chegavam truncados** (`17.75` como `17`, `3000000005` como `-1294967291`, `2.5` como `2`): o tipo anunciado vinha do `0` ou da primeira linha. Agora o tipo comporta todas as linhas (`decimal(38, s)`, `bigint` ou `float`). Anterior a esta versão (a `v0.1.1` truncava igual).
- **Texto válido em coluna de data, hora, `uniqueidentifier` ou `bit` virava o valor padrão sem erro** (`ISNULL(DataFim, '9999-12-31')` devolvia `1970-01-01`; `ISNULL(g, '0000...0001')` devolvia o GUID zero; `ISNULL(bit, 'true')` devolvia `0`; `SELECT INTO` gravava esse valor): o texto agora é convertido ao tipo anunciado (`date`, `time`, `datetime`, `smalldatetime`, `datetime2`, `datetimeoffset`, `uniqueidentifier`, `bit`) ou dá o erro do SQL Server (241 para data e hora, 8169 para GUID, 245 para `bit`). `''` e espaços em coluna de data ou hora viram `1900-01-01`/`00:00:00`, como o SQL Server. Anterior a esta versão (a `v0.1.1` fazia igual). `CAST('' AS DATE)` e `CAST('' AS DATETIME)` direto, sem coluna, continuam dando 241 (o SQL Server dá `1900-01-01`).
- **`CAST` e `CONVERT` para texto ou binário sem tamanho anunciavam `varchar(1)`** (`CONVERT(varchar, data, 120)`, `CAST(n AS varchar)`): o valor chegava inteiro numa coluna anunciada de 1 caractere, e `SELECT INTO` criava a tabela com `varchar(1)`, que depois recusava os próprios dados (erro 2628 em qualquer `UPDATE` ou cópia). Agora `varchar`, `nvarchar`, `char`, `nchar`, `binary` e `varbinary` sem tamanho em `CAST`/`CONVERT` valem 30, como no SQL Server (`DECLARE @s VARCHAR` segue valendo 1). Anterior a esta versão (a `v0.1.1` fazia igual).
- **`SELECT ... INTO t FROM a UNION [ALL] / EXCEPT / INTERSECT SELECT ...` devolvia as linhas ao cliente e NÃO criava a tabela, sem erro:** em `SELECT ... INTO backup ... UNION ALL ...; DELETE FROM origem` o backup não existia e a origem era apagada. O `INTO` fica no `SELECT` mais à esquerda e agora a tabela recebe o resultado da união inteira (tabela existente: erro, nada é gravado), com a mesma permissão do `SELECT ... INTO` simples (`CREATE TABLE` e `ALTER` no schema; sem ela, erro 262). `DECLARE CURSOR FOR SELECT ... INTO` dá o erro 156, como no SQL Server (antes o `OPEN` criava a tabela e o cursor ficava vazio). Anterior a esta versão (a `v0.1.1` fazia igual).
- **`UNION` com ramo vazio, só com `NULL`, `CAST(NULL AS tipo)` ou coluna tipada perdia o tipo e devolvia valor errado sem erro:** `SELECT i FROM vazia UNION ALL SELECT 'abc'` devolvia `0` (SQL Server: erro 245), `d DECIMAL(5,2)` vazio `UNION ALL SELECT '3.5'` devolvia `0.00`, `SELECT d INTO t FROM com_so_null UNION ALL SELECT 0` criava a coluna `int` e gravava `12` no lugar de `12.75`. O tipo da união agora vem do tipo DECLARADO de cada ramo e nunca dos dados; só o literal `NULL` sem tipo (`SELECT NULL`) toma o tipo do outro ramo. Conferido num varrimento de 900 pares de tipos (30 tipos × 30) por 7 formas (valor, ramo vazio, só `NULL`, `CAST(NULL AS tipo)`) e `SELECT INTO`, comparado com a `v0.1.1`. `char(n)`/`binary(n)` do ramo menor saem completados. Anterior a esta versão.
- **`binary`/`varbinary` numa `UNION` com número, data ou GUID devolvia `0`** (`SELECT 7 UNION ALL SELECT 0x0102` dava `7` e `0`; agora `7` e `258`, como `CAST(0x0102 AS INT)`); **`xml` com número, data ou GUID devolvia `0` e o `SELECT INTO` criava a tabela `int` com o texto xml** (SQL Server: erro 257, agora também aqui); **texto com binário** (`char(3)` e `binary(2)`) não convertia o binário e o `sqlcmd` abortava a leitura; `TYPE_NAME`/`TYPE_ID` reconhecem `json` e `sql_variant`. Anteriores a esta versão.
- **`SELECT NULL UNION ALL SELECT 'texto'` devolvia `0` na 2ª linha** (e `SELECT NULL UNION ALL SELECT 2.5` devolvia `2`; com data, `0`): o literal `NULL` é anunciado `int` e impunha o tipo ao outro ramo. Agora um ramo só com `NULL` toma o tipo do outro. Anterior a esta versão (a `v0.1.1` fazia igual).
- **`UNION`, `UNION ALL`, `EXCEPT` e `INTERSECT` de colunas de texto ou binário anunciavam o tamanho do 1º ramo:** `'A' UNION ALL 'Bbbbbbbbbb'` saía `varchar(1)` com 10 caracteres, `varchar(10) UNION ALL varchar(50)` saía `varchar(10)` com 45 caracteres, e o `sqlcmd` (ODBC) abortava a leitura com "Error reading column data". Agora o tipo da união é o de maior precedência (`nvarchar` vence `varchar`, `varchar` vence `char`) com o MAIOR tamanho entre os ramos (qualquer lado `(max)` dá `(max)`), como no SQL Server, e `SELECT ... INTO ... UNION` cria a coluna desse tamanho. Anterior a esta versão (a `v0.1.1` anunciava o tipo do 1º ramo).
- **`DEFAULT` e coluna computada com `CAST`/`CONVERT` sem tamanho avaliavam como `varchar(max)`:** a expressão era guardada reescrita (`CAST(... AS varchar)` virava `varchar(max)`) e `DEFAULT CAST(REPLICATE('d', 40) AS varchar)` gravava 40 caracteres onde o SQL Server corta em 30 (e `DEFAULT CAST(0x01 AS binary)` gravava 1 byte onde o SQL Server grava 30). Agora a definição guardada preserva o tamanho 30. Anterior a esta versão.
- **`CREATE FUNCTION ... RETURNS TABLE AS RETURN SELECT ...` sem parênteses criava uma função vazia:** o corpo era executado no próprio `CREATE` e a função devolvia 0 linhas, sem erro. A sintaxe oficial é `RETURN [ ( ] select_stmt [ ) ]`; agora os dois formatos guardam o corpo. Vale também para função com parâmetro (`RETURN SELECT ... WHERE k >= @min`, que dava erro 137 na criação) e para `RETURN WITH ... SELECT`. Anterior a esta versão (a `v0.1.1` fazia igual).
- **Função embutida ficava mais lenta quanto mais tabelas o banco tinha:** cada chamada, por linha (`ABS`, `UPPER`, `GETDATE`, `CURRENT_DATE`...), copiava todas as tabelas do banco só para preparar o `IDENT_CURRENT`; com 301 tabelas, 20 mil linhas com `ABS(n)` levavam cerca de 3 s de CPU na `v0.1.1` (5 s no commit `28816a7`); agora cerca de 0,1 s, e a cópia só acontece no próprio `IDENT_CURRENT`. Anterior a esta versão.
- **Mensagem de erro longa corrompia o fluxo TDS:** um erro que cita um texto de 40 mil caracteres (245 num `UNION` ou `VALUES`) passava do comprimento do token, e o cliente perdia o resto do lote sem aviso. A mensagem de erro acima de 2047 unidades UTF-16 sai com as primeiras 2044 e reticências, como o `RAISERROR` do SQL Server, e a do `PRINT` é cortada em 8000, sem partir um caractere fora do BMP. Diferença: o SQL Server corta `PRINT` de `nvarchar` em 4000 (o casSQL corta em 8000, porque o corte é feito no protocolo, que não sabe o tipo de origem; a `v0.1.1` mandava o texto inteiro). Anterior a esta versão.
- **`decimal` com escala 38 numa linha e parte inteira em outra:** `VALUES (12345.6), (CAST(0.1 AS DECIMAL(38,38)))` anunciava `decimal(38,38)` (o `sqlcmd` abortava a leitura e o `SELECT INTO` criava uma coluna que recusava os próprios dados) e `SELECT 12345.6 UNION ALL SELECT CAST(0.1 AS DECIMAL(38,38))` dava 8115 falso. A escala agora cai até os dígitos inteiros caberem (`decimal(38,33)`; na união e em `VALUES` com inteiro na 1ª linha vale a regra de tipos, `int` ∪ `decimal(38,38)` = `decimal(38,28)`; `ISNULL(SUM(d), 0)` mantém a escala de `d`). Também `VALUES (0.123...890), (12345678901)` (decimal na 1ª linha e inteiro grande depois) anunciava `decimal(38,30)` e o inteiro não cabia; agora `decimal(38,27)`. A união e o caso do inteiro grande eram anteriores a esta versão.
- **`TYPE_ID`/`TYPE_NAME`** reconhecem `image` (34), `text` (35), `ntext` (99), `vector` (255) e `sysname` (256), coerentes com `sys.types`, que ganha a linha `sysname` (`system_type_id` 231, `user_type_id` 256, `max_length` 256, `NOT NULL`), como no SQL Server. **`SUBSTRING(texto, início)`** com `início` perto do mínimo do `bigint` devolve o texto inteiro (dava `''`). **`DATEADD`** com literal fora da faixa do `datetime` dá 242 antes da soma (`DATEADD(day, 1, '1752-12-31')` passava), e `DATEADD(month, 9223372036854775807, ...)` dá 517 sem estourar a conta dos meses.
- **Segurança: o caminho procedural não conferia permissão.** Qualquer login conectado rodava `ALTER DATABASE` (inclusive `SET OFFLINE`, `READ_ONLY`, `RECOVERY` e `COMPATIBILITY_LEVEL`) em banco de que não era dono e rodava `RECONFIGURE`; qualquer login rodava `KILL` na sessão de outro, inclusive na do `sa`; um usuário sem `SELECT` numa tabela lia os dados dela por cursor ou por subconsulta em `DECLARE`, `SET`, `IF EXISTS`, `WHILE EXISTS`, `PRINT`, `RETURN`, na mensagem de `THROW` e `RAISERROR`, em `WAITFOR`, `VALUES`, `INSERT ... VALUES`, `TOP`, nos argumentos de `STRING_SPLIT`/`OPENJSON`, numa CTE ou no `SET` de `INSERT`/`UPDATE`/`DELETE` e na origem do `MERGE` (o `SELECT` direto já dava 229). Também lia ou gravava sem permissão: a subconsulta no argumento de `EXEC` e `sp_executesql`, no texto de `EXEC ('...' + (SELECT ...))` e em `INSERT ... EXEC`; o `OUTPUT` (`DELETE t OUTPUT deleted.c` devolvia a coluna sem `SELECT`, a subconsulta do `OUTPUT` lia a tabela e `OUTPUT ... INTO` gravava sem `INSERT`); a função de usuário, escalar ou de tabela, chamada sem `EXECUTE` ou `SELECT` (inclusive com `DENY`); a subconsulta correlata sem `FROM` (`SELECT nome, (SELECT t.seg) FROM seg t`), que lia coluna sem permissão de coluna; `WITHIN GROUP`, o limite do frame de janela, `OFFSET`/`FETCH`, o estilo do `CONVERT`, `FETCH ABSOLUTE`/`RELATIVE` e os argumentos do `DBCC`; `CREATE VIEW #v` e `CREATE FUNCTION #g` sobre tabela sem `SELECT`, e `CREATE PROCEDURE #p` por quem só tinha `EXECUTE` no banco ou no schema. Uma CTE com o nome de uma tabela também lia a tabela sem `SELECT` (`WITH seg AS (SELECT * FROM seg) SELECT * FROM seg`, e em `INSERT ... SELECT`, `UPDATE`, `DELETE`): a conferência registrava o nome da CTE antes de conferir o corpo. Ainda: `UPDATE`/`DELETE` que lia coluna no `SET` ou no `WHERE` só pedia SELECT em "alguma coluna" (`UPDATE t SET id = CASE WHEN seg LIKE 'S%' THEN 1/0 ELSE 1 END` revelava `seg` pelo erro 8134); função de usuário em `DEFAULT`, `CHECK` ou coluna computada de `#temp` e de `@tabela` rodava sem EXECUTE; `sp_addextendedproperty` gravava sem ALTER no objeto; `DBCC TRACEON`, `OPENTRAN`, `FREEPROCCACHE`, `UPDATEUSAGE`, `SHOWCONTIG`, `DBREINDEX`, `SHOW_STATISTICS` e outros rodavam para qualquer login; `xp_readerrorlog` lia o log de erros sem `securityadmin`; `CHECKSUM(*)` não pedia SELECT em todas as colunas. Agora seguem a seção "Permissions" de cada página Learn. Dois 229/230 falsos também saíram: o login sem EXECUTE no banco executa a própria `#p`, e `ORDER BY` por apelido da projeção (`SELECT id AS seg FROM t ORDER BY seg`) não pede SELECT na coluna `seg` (a forma dentro de subconsulta era desta versão). `DBCC CHECKDB`, `CHECKTABLE`, `SHRINKDATABASE` e `SHRINKFILE` rodavam para qualquer login (o `CHECKTABLE` devolvia a contagem de linhas de todas as tabelas) e `DBCC CHECKIDENT(..., RESEED, n)` mudava a identidade de tabela alheia. Agora dão 5011, 5812, 6102, 229, 230, 2557 e 2571, como no SQL Server; view e função temporárias dão 4103 e 1074 (o SQL Server não as tem) e a procedure `#p` roda com a permissão de quem chama. Anterior a esta versão (a `v0.1.1` fazia igual: o código de permissão não mudou entre a `v0.1.1` e o commit `28816a7`).
- **Defeitos de permissão e de sintaxe declarados na revisão da `0.2.0`, corrigidos em 2026-12-12** (todos anteriores a esta versão; a `v0.1.1` fazia igual):
  - **SELECT em só algumas colunas** passa a valer onde o comando pede "alguma coluna" (`SELECT COUNT(*)`, `WHERE 1 = 0`, `UPDATE`/`DELETE` com `FROM`, `MERGE`); antes dava 230 com coluna `''`. Com `DENY` na única coluna liberada continua 230.
  - **`ORDER BY` de `UNION` pelo apelido** (`SELECT id AS seg ... UNION SELECT id ... ORDER BY seg`) não pede SELECT na coluna `seg` da tabela; dava 230.
  - **`DBCC CLONEDATABASE`, `FREESESSIONCACHE`, `LOGINFO`, `DBINFO` e `MEMORYSTATUS`** exigem `sysadmin`; **`SQLPERF`**, `VIEW SERVER STATE` (ou `VIEW SERVER PERFORMANCE STATE`); **`FLUSHAUTHCACHE`**, `ALTER ANY CONNECTION`. Sem a permissão, erro 2571; antes rodavam para qualquer login.
  - **Trigger encadeia a propriedade** como a procedure: o login com `INSERT` na tabela grava pelo trigger na tabela de auditoria do mesmo dono sem `INSERT` nela; dava 229.
  - **`UPDATE t SET @v = coluna = expressão`** grava a expressão na coluna e na variável; era lido como `@v = (coluna = expressão)` e a coluna não mudava.
  - **`CREATE PROCEDURE ... WITH EXECUTE AS ...`** executa (todo `EXEC` dava 156) e **`CREATE TRIGGER ... WITH EXECUTE AS ...`/`WITH ENCRYPTION`** é aceito (dava 156). A opção é aceita e ignorada, como as demais opções de rotina.
  - **Subconsulta em `DEFAULT`, `CHECK` ou coluna computada** dá o erro 1046, como no SQL Server; era aceita e o valor ficava `NULL`.
  - **`ALTER TABLE #t`** faz `ADD`/`DROP` de coluna e `ADD`/`DROP CONSTRAINT` (o `DEFAULT` de coluna `NOT NULL` preenche as linhas existentes; nome repetido dá 2705); dava 208.
  - **`OUTPUT ... INTO tabela(coluna)`** grava nas colunas citadas e converte o valor ao tipo de cada uma (texto maior que a coluna dá 2628, texto que não converte dá 245); antes gravava por posição e sem conversão.
  - **CTE como alvo de `UPDATE`/`DELETE`** (`WITH c AS (SELECT ... FROM t WHERE id = 2) UPDATE c SET ...`) altera só as linhas da CTE, pelas colunas dela; dava 208. Com o nome da própria tabela (`WITH t AS (SELECT * FROM t ...) UPDATE t`), erro 252, como no SQL Server; antes a CTE era ignorada e a tabela inteira mudava. A permissão é conferida na tabela base.
  - **Procedure `#p` fica só na sessão que a criou** e some no fim da conexão; outra sessão recebe 2812 e pode criar a própria `#p` com o mesmo nome. Antes ia para o catálogo e as outras sessões a viam e executavam.
  - **Visibilidade de metadados** (Learn, "Metadata visibility configuration"): sem `sysadmin`, `db_owner` ou permissão no objeto, `sys.*`, `INFORMATION_SCHEMA` e `sys.sql_modules` não mostram a tabela, view, procedure ou função (nem as colunas, índices e constraints dela), `OBJECT_DEFINITION` devolve `NULL` e `sp_helptext` dá 15009; `VIEW DEFINITION` libera o texto. Sem `VIEW SERVER STATE`, `sys.dm_exec_sessions`, `dm_exec_requests`, `dm_exec_connections`, `sysprocesses` e `sp_who` mostram só a própria sessão. Antes qualquer login via o nome e o texto de tudo e a lista de sessões.
- **`SERVERPROPERTY('IsExternalAuthenticationOnly')`**, propriedade do SQL Server 2025, devolve 0 (autenticação SQL ligada); devolvia `NULL`. O `inspect-backup` rotula `DatabaseVersion` 959 a 997 (builds de pré-lançamento) como SQL Server 2025, não 2022.
- **`SUM(tinyint)` e `SUM(smallint)` davam erro 8115 falso** (`200 + 200` estourava `tinyint`): a soma agora é `int`, como no SQL Server; `SUM(int)` segue estourando em `int`. Anterior a esta versão.
- **Texto ou data no lugar de número virava `0` sem erro** (`ISNULL(MAX(nv), 0)` devolvia `0` onde o SQL Server devolve `abc`; `ISNULL(MAX(data), 0)` devolvia `0`; `VALUES (1), ('abc')`, `CASE WHEN .. THEN 1 ELSE 'abc' END`, `COALESCE(n, 'abc')`, `IIF`, `ISNULL(n, 'abc')` e `ISNULL(decimal, 'texto')` devolviam `0`; `SELECT INTO` gravava esse `0`). Agora o tipo do `ISNULL` de agregado é o do 1º argumento (`nvarchar`, `date`...) e texto que não converte ao tipo numérico dá erro 245 ou 8114, como o SQL Server; texto que converte (`'7'`) vira o número. `CAST('' AS MONEY)` e `CAST('' AS SMALLMONEY)` passam a dar `0.00`, como o SQL Server (davam 8114; `''` em decimal segue dando 8114). Anterior a esta versão (a `v0.1.1` fazia igual).
- **Uma consulta derrubava o servidor:** 60 mil `COLLATE` em cadeia (`SELECT 'a' COLLATE x COLLATE x ...`) ou 60 mil `|`, `&` ou `^` (`SELECT 1|1|1...`) estouravam a pilha e o processo inteiro caía, com todas as conexões; qualquer login conseguia. Agora dão o erro 8631, como o `+`. Anterior a esta versão (a `v0.1.1` caía igual).
- **O número da sessão (spid) dava a volta depois de 65535 conexões e a conexão nova podia receber o spid de uma sessão viva:** ela herdava o `EXECUTE AS` (um login sem acesso ao banco leu uma tabela dele), os cursores e o cancelamento da outra, e ao sair derrubava a outra com o erro 596; acima de 32767 o `@@SPID` saía negativo. Agora o spid fica entre 52 e 32767, nunca repete o de uma sessão viva, e o fim da sessão apaga os cursores e o cancelamento dela. Anterior a esta versão (a `v0.1.1` fazia igual).
- **`&`, `^` e `|` tinham precedência menor que `+`, `-` e `||`:** `SELECT 6 & 3 + 1, 1 | 2 - 1, 5 ^ 1 + 1` devolvia `4|1|7` e `4 | 1 || '0'` devolvia `14`; agora `3|2|5` e `50`, como no SQL Server (os seis operadores no mesmo nível, da esquerda para a direita). Anterior a esta versão.
- **`DISTINCT` com `OVER` era ignorado:** `SUM(DISTINCT x) OVER ()` e `COUNT(DISTINCT x) OVER ()` somavam todas as linhas; agora dão o erro 10759, como no SQL Server (`PRODUCT(DISTINCT x) OVER ()` também). Anterior a esta versão.
- **`float` gravado numa tabela voltava com o último bit diferente:** `SQRT(CAST(14 AS FLOAT))` gravado e relido não era igual ao calculado na hora (`0x...4A` contra `0x...49`), e `WHERE c = SQRT(14)` não achava a linha. O `serde_json` lia o número por um caminho rápido que erra em 1 ULP; o `Cargo.toml` agora liga a feature `float_roundtrip` dele (leitura exata, sem dependência nova, `Cargo.lock` igual). O formato dos arquivos não muda: o que já estava gravado passa a ser lido exato. Anterior a esta versão (a `v0.1.1` tinha o defeito).
- **`AVG` de coluna `decimal` com muitas linhas dava resultado errado** (`2.28` repetido 40 vezes devolvia `2.000000`; uma tabela real de 139 linhas devolvia `2.000000` onde `SUM/COUNT` dá `2.283453`): o acumulador ganhava 1 dígito de precisão por linha e, ao passar de 38, cortava a escala. A soma agora é exata na maior escala; estouro de `decimal(38)` dá erro 8115. Anterior a esta versão (a `v0.1.1` tinha o defeito). `AVG(...) OVER (...)` (função de janela) segue calculado em `float` (anterior, sem correção; veja "Problemas conhecidos").

#### Problemas conhecidos

Defeitos encontrados nos testes desta versão e ainda sem correção; quase todos anteriores a ela (os que não são dizem isso no próprio item). "Reproduz igual na `v0.1.1`" foi conferido contra a release `v0.1.1` (commit `7c2c42e`). Detalhes no [README](README.md#problemas-conhecidos).

- **Cancelar um lote (ATTENTION, `Cancel()`, `CommandTimeout`) interrompe só a instrução em `WAITFOR` ou em `REGEXP_*`; as seguintes ainda rodam e são gravadas, inclusive `COMMIT`** (o SQL Server encerra o lote e deixa a transação aberta). **Banco da `v0.1.1` com nível 90 ou 180** mantém o nível ao abrir e no `RESTORE`. **Propriedades de sistema:** `PathSeparator` é `/` no Windows, `LicenseType` é `NULL`, três propriedades devolvem `NULL` em vez de 0, `sp_server_info` devolve só 2 atributos. Reproduzem igual na `v0.1.1`.
- **`CASE`/`COALESCE`/`IIF` com tipos diferentes entre os ramos** anunciam o tipo de um ramo sem converter os outros (leitura e `SELECT INTO` divergem; use `CAST` em todos os ramos); **`JSON_ARRAY` e `FOR JSON` de `decimal`** passam por `float` (`1234567890123456.78` sai `...456.8`); **`CASE` de `varchar(8000)` com `nvarchar`** cria pelo `INTO` `nvarchar` de 16000 bytes; **`VALUES (NULL), (NULL)`** cria `sql_variant`. Reproduzem igual na `v0.1.1`. **Numa `UNION`, coluna `decimal(38, s)` declarada não reserva os próprios dígitos inteiros** e o `INTO` cria uma escala maior que a do SQL Server (desta versão; antes dava 8115).
- **JSON escreve binário em hexadecimal e `datetime` com espaço** (o SQL Server usa base64 e `T`); **`DATEADD`** devolve escala 7 para tipos de escala menor, não arredonda `datetime` para 1/300 s e aceita `microsecond`/`nanosecond` em `datetime`/`smalldatetime`; **`NCHAR(0xD83D)`** devolve `NULL`. Reproduzem igual na `v0.1.1`. **`UNISTR`** é sempre `nvarchar(max)`; **as funções fuzzy aceitam `(n)varchar(max)`** e **`||` aceita número e data**, onde a documentação recusa (desta versão).
- **`ROLLBACK` não desfaz `SELECT ... INTO`** (a tabela fica criada e com as linhas; a forma com `UNION` é desta versão, porque antes a união não criava a tabela); **`INTO` entre parênteses no 1º ramo, numa CTE ou numa tabela derivada é ignorado sem erro**; **`IDENT_CURRENT` devolve o valor para quem não tem permissão na tabela**. Reproduzem igual na `v0.1.1`.
- **Banco recriado com o nome de um banco excluído em `SINGLE_USER`** passa a aceitar uma só sessão (erro 924). Reproduz igual na `v0.1.1`.
- **DDL e `SELECT ... INTO` dentro de procedure usam a permissão do dono:** um usuário com só `EXECUTE` numa procedure de `dbo` cria tabelas por ela; o SQL Server dá o erro 262 (o encadeamento de propriedade não vale para DDL). O mesmo vale para `ALTER DATABASE`, `RECONFIGURE` e `KILL` dentro de procedure (fora dela dão 5011, 5812 e 6102). Reproduz igual na `v0.1.1`.
- **Limites das correções de 2026-12-12:** em `#temp`, `ALTER COLUMN`, `CHECK/NOCHECK CONSTRAINT` e `REBUILD` ainda dão 208; CTE como alvo com join, `TOP`, `DISTINCT` ou `GROUP BY` dá 4405; em `SET @v = coluna = expressão` a expressão é calculada duas vezes (`NEWID()` e `RAND()` diferem); `OBJECT_ID()`, `sp_help`, `sp_tables` e `sp_columns` ainda mostram objetos sem permissão. Detalhes no [README](README.md#problemas-conhecidos).
- **`DATEADD(day, 1, '')` e `DATEADD(hour, 1, '10:00')` dão 241** (o SQL Server devolve `1900-01-02` e `1900-01-01 11:00`), e `DATEADD` sobre texto, `datetime` e `smalldatetime` é anunciado `datetime2`. **`CASE`/`IIF`/`COALESCE` de decimais com mais de 38 dígitos somados** dão 8115 (o SQL Server reduz a escala). **Conversão para texto:** `money` sai com 4 casas (`1.5000`), `float` como `1e+10`, `time` sem completar a fração e `datetimeoffset` sem a fração. **`JSON_QUERY` e `JSON_OBJECT`** podem reordenar as chaves de um JSON aninhado e perdem precisão em inteiros grandes. Reproduzem igual na `v0.1.1` (o JSON, no commit `28816a7`).
- **`CREATE DATABASE` ignora o nível de compatibilidade do `model`:** o banco novo nasce com 170 mesmo que o `model` esteja em nível menor (o SQL Server usa o menor dos dois). Contorno: `ALTER DATABASE ... SET COMPATIBILITY_LEVEL = n` logo depois do `CREATE DATABASE` (o `CREATE DATABASE` não tem a opção `COMPATIBILITY_LEVEL`; o casSQL dá o erro 102). Reproduz igual na `v0.1.1` (que usava 160).
- **`RESTORE FILELISTONLY` de `.bak` gravado antes do commit `28816a7`** mostra `FileGroupId` 0 no arquivo `PRIMARY`.
- **`CHECKSUM(*)` colide** para linhas diferentes, e `CHECKSUM_AGG` dá erro 195.
- **`sqlcmd` falha com "Error reading column data"** em uma tabela de uma pasta de dados real; o `Microsoft.Data.SqlClient` lê a mesma tabela sem erro.
- **`catalog_meta.json` malformado abre um catálogo vazio**, e a primeira DDL grava o catálogo vazio por cima do arquivo: risco de perder os metadados. Mantenha cópia da pasta de dados.
- **`SET FMTONLY ON` é ignorado:** um `SELECT` devolve as linhas e um `INSERT` ou `UPDATE` sob `FMTONLY` grava de verdade (o `CommandBehavior.SchemaOnly` do `SqlClient` usa esse `SET`). Reproduz igual na `v0.1.1`.
- **`AVG(...) OVER (...)`** (função de janela) devolve `float` para qualquer tipo (`AVG(int) OVER` dá `2.3333333333333335` onde o SQL Server dá `2`). O agregado comum está certo. Reproduz igual na `v0.1.1`.
- **Tipo anunciado do `AVG` comum:** `AVG(money)` sai `decimal(38,6)` (o SQL Server anuncia `money`) e `AVG` sem linha válida sai `nvarchar` (o SQL Server anuncia `decimal(38,6)`); o valor está certo. Reproduz igual na `v0.1.1`.
- **Variável, parâmetro e `RETURNS` não aplicam o tipo declarado depois do `DECLARE`:** `DECLARE @x DECIMAL(5,3) = 2.5559` arredonda para `2.556`, mas `SET @x = 2.5559` e `SELECT @x = coluna` guardam o valor como veio (sem arredondar e sem erro 8115; `DECLARE @i INT; SET @i = 2.7` dá `2.7` onde o SQL Server dá `2`); o mesmo vale para parâmetro de procedure (`@a DECIMAL(5,3)` recebendo `1234567890.12`) e para `RETURNS DECIMAL(5,3)` de função. O tipo da variável também não entra no `ISNULL`: `DECLARE @v DECIMAL(5,3) = NULL; SELECT ISNULL(@v, 0)` devolve `0` (`int`) onde o SQL Server devolve `0.000`, e `ISNULL(@v, 123456)` não dá o erro 8115. Reproduz igual na `v0.1.1`. `INSERT` e `UPDATE` em coluna validam o tipo.
- **A conversão do `ISNULL` ao tipo do 1º argumento só vale para a coluna projetada na lista do `SELECT`:** em `WHERE ISNULL(s, d) > 100` e dentro de agregado (`MAX(ISNULL(s, d))`) o 2º argumento não é convertido nem dá 8115, e o resultado fica mais permissivo que o do SQL Server. Não grava nem devolve valor cortado. Exceção, com valor errado gravado: com uma coluna `date` de tipo conhecido, `ISNULL(coluna_data, 0)` devolve `1970-01-01` onde o SQL Server dá o erro 257, e `SELECT ... INTO` grava essa data na tabela nova.
- **`VARCHAR`, `NVARCHAR` e `VARBINARY` sem tamanho em `CREATE TABLE` e `ALTER TABLE ... ADD` viram `(max)`:** o SQL Server cria `(1)` (`varchar(1)`, `nvarchar(1)`, `varbinary(1)`) e recusa um `INSERT` maior com o erro 8152; o casSQL aceita e grava o valor inteiro (nunca corta nem perde dado). `CHAR`, `NCHAR` e `BINARY` sem tamanho saem certos (1, 2 e 1 bytes). Em `DECLARE` o tamanho 1 é aplicado (`DECLARE @s VARCHAR = 'abcdef'` devolve `a`). O tipo anunciado de uma variável `VARCHAR`, da concatenação `CAST(a AS varchar) + CAST(b AS varchar)` e de `sys.objects.type` é `nvarchar(4000)`, onde o SQL Server anuncia `varchar(1)`, `varchar(61)` e `char(2)`; o valor está certo. Reproduz igual na `v0.1.1`. O `||` desta versão herda o mesmo tipo (`'a' || 'b'` é anunciado `nvarchar(4000)`; o SQL Server anuncia `varchar`).
- **O `sp_reset_connection` do pool não desfaz as opções `SET` da sessão anterior** (`DATEFORMAT`, `DATEFIRST`, `LOCK_TIMEOUT`, `XACT_ABORT`, `NOCOUNT`, `TEXTSIZE`, isolamento): a conexão seguinte do pool lê data com o formato da anterior, sem erro. **`DECLARE @v tipo = <expressão com erro>`** não declara `@v` (a seguinte dá 137). **`xp_getnetname` não existe** (o SMO dá 2812 ao ler `Server.Information.Properties` inteiro). Reproduzem igual na `v0.1.1`.
- **`ISNULL` com `varchar(n)` não corta no tamanho do 1º argumento, e o `SELECT INTO` grava na tabela nova um valor maior que a coluna:** `ISNULL(varchar5_col, 'abcdefgh')` devolve `abcdefgh` numa coluna anunciada `varchar(5)` (o SQL Server corta em 5). O `sqlcmd` (ODBC 17) aborta a leitura com "Error reading column data", e `SELECT ... INTO` cria a coluna `varchar(5)` com o valor inteiro gravado: a tabela nova recusa os próprios dados (erro 2628 no `UPDATE`). Contorno: `CAST(ISNULL(...) AS varchar(n))` com o tamanho certo. Reproduz igual na `v0.1.1`.
- **Outras divergências de tipo, de catálogo e de sintaxe:** as colunas de uma `VIEW` não aparecem em `sys.columns`; `SELECT 1 UNION SELECT 2 INTO t` (o `INTO` fora do 1º `SELECT`) e `INSERT ... SELECT ... INTO` são aceitos e o `INTO` é ignorado (o SQL Server dá erro de sintaxe); `SELECT ... INTO ... FOR JSON` cria a tabela com uma coluna JSON (o SQL Server recusa); `CREATE FUNCTION f() RETURNS TABLE AS RETURN` sem consulta é aceita e devolve vazio; uma função escalar com `RETURN SELECT @x` é aceita e devolve `NULL` (o SQL Server rejeita no `CREATE`); `ALTER TABLE ... ADD col ... DEFAULT ... WITH VALUES` dá o erro 156; `OUTPUT inserted.a` de coluna `varchar(30)` sai `nvarchar(4000)`; `OBJECT_DEFINITION` de uma default constraint é `NULL`; um literal binário (`0x010203`) numa união com `binary(n)` ou `varbinary(n)` anuncia `varbinary(8000)` (o SQL Server anuncia o tamanho do literal, `varbinary(3)`), e o `SELECT INTO` cria a coluna `varbinary(8000)`; o `sqlcmd` mostra uma coluna `varbinary(max)` como `0x0` (a largura do cabeçalho; o `SqlClient` lê os bytes inteiros, e a `v0.1.1` faz igual); numa `UNION` uma coluna ou expressão `nvarchar(max)` (`CONCAT`, `CAST(... AS NVARCHAR(MAX))`) SEM linhas, unida a `binary`/`varbinary`, anuncia o tipo binário (o SQL Server anuncia `nvarchar(max)`; o valor chega íntegro), porque uma expressão calculada sem linhas e de tipo desconhecido também é anunciada `nvarchar(max)` e as duas não se distinguem; `CAST(0x01 AS BIT)`, `CAST(0x0102 AS DECIMAL)`, `FLOAT`, `DATE` e `DATETIME` de um binário dão erro 245 ou 8114 (o SQL Server converte); `WHERE 0x0102 = 258` dá o erro 206 com texto interno do casSQL; `sys.columns.scale` é anunciado `smallint` (o SQL Server usa `tinyint`; o valor está certo). Reproduz igual na `v0.1.1`.
- **Coluna computada (`AS (expressão)`) não tem metadado no catálogo, e o script que o SSMS gera a perde:** o valor é calculado e gravado certo (`SELECT *` devolve `1|2|1|3|1.5`), mas `sys.columns` mostra o tipo `sql_variant` (`system_type_id` 98) com `max_length 0` (só `is_computed = 1` está certo; a `v0.1.1` mostrava o nome do tipo como `NULL`, porque `TYPE_NAME(98)` não existia), `INFORMATION_SCHEMA.COLUMNS` mostra `sql_variant` e `sys.computed_columns` está sempre vazia. Por isso "Script Table as > CREATE" do SSMS 21/22 (SMO 181) escreve `[x] [sql_variant] NULL` no lugar de `[x] AS (...)`: rodar o script recria a tabela com uma coluna comum e a computada some. Vale para qualquer computada (também `PERSISTED`). Os `DEFAULT` saem certos no script. Reproduz igual na `v0.1.1`. Até a correção, guarde a definição da computada fora do script gerado.
- **Texto com ponto decimal ou notação científica vira inteiro truncado, sem erro:** `CAST('3.5' AS INT)` devolve `3`, `CAST('1e3' AS INT)` devolve `1000`, `TRY_CAST('3.5' AS INT)` devolve `3`, `INSERT` de `'3.9'` em coluna `INT` grava `3` e `SELECT 1 UNION ALL SELECT '3.5'` devolve `1` e `3`. O SQL Server dá o erro 245 (e `TRY_CAST` devolve `NULL`). Texto sem fração (`'7'`) converte certo. Reproduz igual na `v0.1.1`.
- **`COLLATE` na definição da coluna é ignorado:** em `cs VARCHAR(5) COLLATE Latin1_General_CS_AS` a comparação segue a collation do servidor (sem diferenciar maiúsculas): `WHERE cs = 'A'` devolve `a` e `A`, um `DELETE ... WHERE cs = 'A'` apaga as duas linhas e `sys.columns.collation_name` mostra a collation do servidor. `COLLATE` dentro da expressão (`WHERE cs COLLATE Latin1_General_CS_AS = 'A'`) funciona, e é o contorno (com ele o `DELETE` apaga só `A`). O mesmo vale para `UNIQUE`, `PRIMARY KEY` e índice na coluna: inserir `'A'` depois de `'a'` dá o erro 2627 (duplicata), onde o SQL Server aceita as duas. A coluna é aceita e a collation é ignorada em silêncio, sem aviso no `CREATE TABLE`. Reproduz igual na `v0.1.1`.
- **Coluna `SYSNAME` em `CREATE TABLE` fica catalogada como `varchar` com `max_length` 0** (o SQL Server cataloga `nvarchar(128)`, `user_type_id` 256), e o script gerado pelo SSMS sai `[varchar] NULL`. O valor é gravado e lido certo. Use `NVARCHAR(128) NOT NULL`. Reproduz igual na `v0.1.1`.
- **`SELECT ... INTO` de coluna `vector(n)` cria a coluna como `varbinary`** (o valor é copiado e lido certo) e **`ERROR_MESSAGE()` não corta a mensagem** (um 245 que cita 40 mil caracteres dá `LEN(ERROR_MESSAGE())` = 40072; o SQL Server devolve `nvarchar(4000)`). Reproduzem igual na `v0.1.1`.
- **`ROWVERSION` (`timestamp`) nunca é preenchida:** depois de um `INSERT` sem a coluna, `SELECT rv` devolve `NULL` (no SQL Server nunca é `NULL`), e numa `UNION` com número o inteiro vira os bytes do texto (`rv UNION ALL SELECT 5` dá `0x35`). Não use `ROWVERSION` para controle de concorrência. Reproduz igual na `v0.1.1`.
- **`UNION` com `json` e número é aceita** (`js UNION ALL SELECT 5` devolve `nvarchar` com o `5`; o SQL Server recusa). Um `NULL` literal DEPOIS de um `*` na mesma lista do `SELECT` (`SELECT *, NULL ...`) não é reconhecido como sem tipo e impõe `int` ao outro ramo (antes do `*` funciona). `binary`/`varbinary` numa `UNION` com número, `bit` ou GUID dá erro onde o SQL Server converte (`int` com `varbinary(5)` dá 8115 e o SQL Server pega os 4 bytes da direita; `tinyint` com `0x0102` dá 8115 e o SQL Server dá 2; `bit` com `0x00` dá 245; `decimal`, `money` e GUID com binário dão 8114 ou 245); o erro substitui o `0` que a versão anterior devolvia.
- **`DATALENGTH` de `nvarchar` e `nchar` devolve o número de caracteres, não de bytes:** `DATALENGTH(CAST('abc' AS NVARCHAR(10)))` dá `3` (SQL Server: `6`), `DATALENGTH(CAST('ab' AS NCHAR(5)))` dá `5` (SQL Server: `10`) e o mesmo vale para coluna `nvarchar`/`nchar`. O literal `N'abc'` dá `6` certo; `varchar`, `char` e `varbinary` estão certos. Reproduz igual na `v0.1.1`.
- **`HASHBYTES` e `CAST(... AS VARBINARY)` de `nvarchar`/`nchar` usam 1 byte por caractere, e o hash não bate com o do SQL Server:** `CAST(N'abc' AS VARBINARY(20))` dá `0x616263` (SQL Server: `0x610062006300`, UTF-16LE) e `HASHBYTES('SHA2_256', N'senha')` devolve o mesmo valor que `HASHBYTES('SHA2_256', 'senha')` em `varchar` (o SQL Server calcula sobre os bytes UTF-16LE e devolve outro). Um hash de `nvarchar` gravado ou conferido num SQL Server (senha, assinatura, chave) não confere com o calculado no casSQL; o hash de `varchar` confere. É o mesmo defeito de representação que faz `DATALENGTH` de `nvarchar`/`nchar` devolver caracteres. Calcule o hash de `nvarchar` na aplicação. Reproduz igual na `v0.1.1`.
- **`CONVERT(varchar, ..., 121 | 126 | 127)` de `datetime2(7)` e `datetimeoffset(7)` corta a fração em milissegundos:** `.1234567` sai `.123` (`CONVERT(VARCHAR(40), d7, 121)`, `CONVERT(VARCHAR(40), o7, 127)`); `CAST(d7 AS VARCHAR(40))` e o estilo 0 saem com as 7 casas certas. O valor não guarda a escala do tipo, então o formato com estilo usa 3 casas. Reproduz igual na `v0.1.1`.
- **`time` ou `datetime2` unido a `datetime` mantém a fração completa onde o SQL Server arredonda para 1/300 s** (`time(7)` `10:11:12.3456789` com `datetime` dá `.3456789`; o SQL Server dá `.347`; reproduz igual na `v0.1.1`). **`vector` unido a número dá o erro 529** (`sql_variant` para `int`) onde o SQL Server dá 206 (a `v0.1.0` dava 245; a `v0.1.1` já dava 529), e **`vector` unido a `vector` é anunciado `nvarchar(max)`** (o SQL Server anuncia `vector(n)`); os valores chegam certos.
- **`binário + binário` soma os bytes como número em vez de concatenar, e o valor errado é gravado:** `DECLARE @a varbinary(5) = 0xFF, @b varbinary(5) = 0xA5; SELECT @a + @b` devolve `420` (o SQL Server devolve `0xFFA5`), e `INSERT tb VALUES (0x01 + 0x02)` grava `0x00000003`. Contorno: use `||` (`@a || @b` dá `0xFFA5`) ou `CONCAT`. Reproduz igual na `v0.1.1`.
- **Cancelamento e cursores:** um `UPDATE` fora de transação cancelado pelo cliente fica gravado (o SQL Server desfaz a instrução), e uma consulta comum só para quando termina (o cancelamento é atendido em `WAITFOR`, `REGEXP_*` e `EDIT_DISTANCE*`); cursor `LOCAL` e variável de cursor só são desalocados com `DEALLOCATE` ou no fim da conexão (não no fim do lote nem no `sp_reset_connection`), e a memória cresce com cursores abertos sem `DEALLOCATE`. Reproduzem igual na `v0.1.1`.
- **Desempenho:** busca por chave com variável ou parâmetro (`WHERE id = @id`, o padrão de ORM) não usa o índice e varre a tabela (2,3 s contra 39 ms do literal em 100 mil linhas); logins simultâneos atrasam as funções por linha de todas as sessões (a verificação da senha segura um lock que elas também usam). Reproduzem igual na `v0.1.1`.
- **Sintaxe aceita onde o SQL Server recusa:** `VECTOR` sem dimensão em `CREATE TABLE` (vira `varbinary`); `CREATE`/`ALTER FUNCTION` e `PROCEDURE` depois de outra instrução no mesmo lote (o SQL Server dá 111, e a definição gravada inclui a instrução anterior); atribuir a variável não declarada (`SET @nd = 1`, o SQL Server dá 137). Expressão com mais de cerca de 256 operandos encadeados dá 8631 na execução. Literal inteiro acima de 2147483647 é `bigint` (o SQL Server usa `decimal`: `2147483649 / 2` dá `1073741824` em vez de `1073741824.500000`), e num `VALUES` com decimal a escala depende da ordem das linhas. Agregado dentro de agregado dá 195 (o SQL Server dá 130). Reproduzem igual na `v0.1.1`. **`JSON_ARRAYAGG` e `JSON_OBJECTAGG` com `OVER`** dão o erro 156 (desta versão; a gramática do SQL Server aceita `OVER (PARTITION BY ...)`).
- **`JSON_ARRAY` e `JSON_OBJECT` escapam um JSON aninhado como texto:** `JSON_ARRAY('a', JSON_OBJECT('n':'v'))` devolve `["a","{\"n\":\"v\"}"]` onde o SQL Server devolve `["a",{"n":"v"}]`. Os agregados `JSON_ARRAYAGG` e `JSON_OBJECTAGG` já embutem o JSON certo. Reproduz igual na `v0.1.1`.
- **`DATEADD` sobre `datetime` e `smalldatetime` não confere a faixa do tipo:** `DATEADD(year, -500, CAST('2000-01-01' AS datetime))` devolve `1500-01-01` onde o SQL Server dá o erro 517 (gravar o valor numa coluna `datetime` dá o erro 242, sem dado corrompido); o texto do 517 cita `datetime` também para `datetime2` e `smalldatetime`. Literal com fuso ou com mais de 3 casas nos segundos é aceito pelo `DATEADD` (a página diz que dá erro), e `CAST('... 10:00:00.1234567' AS DATETIME)` corta em `.123` (o SQL Server dá 241). Reproduz igual na `v0.1.1`.
- **`VALUES (2.5), (0.123e0)`** corta o `float` na escala do decimal da 1ª linha (`.1`); **linhas de `VALUES` com número de colunas diferente** são aceitas, com `NULL` nas que faltam (o SQL Server dá 10709); **fuso fora de ±14:00** num literal é aceito (o SQL Server dá 241); **`vector` binário com `NaN`, infinito ou 0 dimensões** é gravado; **números de erro**: texto que não converte numa `UNION` com `decimal`/`float`/`money` dá 245 (o SQL Server dá 8114 ou 235) e `CAST('NaN' AS FLOAT)` dá 8115 (esperado 8114). Reproduzem igual na `v0.1.1`.
- **Sintaxe:** `RETURN (SELECT ...) UNION ALL SELECT ...` numa função de tabela inline dá o erro 156 (sem parênteses no 1º ramo funciona) e `ALTER DATABASE CURRENT SET ...` procura um banco chamado `current` (erro 911). Reproduzem igual na `v0.1.1`.
- **`CURRENT_DATE` é tratado como identificador, não como palavra reservada:** uma coluna chamada `[current_date]` tem prioridade sobre a função em `SELECT CURRENT_DATE FROM t`; `SELECT [current_date]` sem essa coluna devolve a data (o SQL Server dá 207); `DEFAULT` e `CHECK` com `CURRENT_DATE` ficam guardados como `[CURRENT_DATE]`, e o script dessa definição levado a um SQL Server real referencia uma coluna; `CURRENT_DATE()` com parênteses é aceito (a documentação só define sem parênteses). O mesmo já valia para `CURRENT_TIMESTAMP` na `v0.1.1`. `||` aceita `xml` e `json` como operando (a página do `||` os exclui).
- **`SUM(bit)` e `AVG(bit)` são aceitos** (devolvem `2` e `0.666...`; o SQL Server dá o erro 8117, "operando do tipo bit é inválido"), e `SUM(real)` soma em `real` e dá 8115 quando a soma passa de 3,4e38 (o SQL Server soma em `float`). Sem valor gravado errado. `INFORMATION_SCHEMA.COLUMNS` não tem a coluna `DATETIME_PRECISION` (erro 207) e faltam outras do padrão ANSI; o SMO usa `sys.*`. Reproduz igual na `v0.1.1`.
- **`CHAR(n)` e `BINARY(n)` em `ISNULL` não cortam no tamanho do 1º argumento, e `REAL` não dá erro de faixa:** `ISNULL(char3_col, 'abcdef')` devolve `abcdef` onde o SQL Server devolve `abc`; `ISNULL(varbinary4_col, 0x0102030405060708)` devolve os 8 bytes; `ISNULL(real_col, 1e300)` devolve `Infinity` (o SQL Server dá 232). O valor chega inteiro pelo `SqlClient`, mas o `sqlcmd` (ODBC 17) aborta a leitura com "Error reading column data", e `SELECT ... INTO` grava na tabela nova um valor maior que a coluna que ela mesma criou. Reproduz igual na `v0.1.1`.
- **Literal de `datetimeoffset` sem segundos ou com offset de uma parte só é recusado (erro 241):** `'2026-01-01 10:00 +00:00'`, `'2026-01-01 10:00 -03:00'`, `'2026-01-01 10:00 +0300'`, `'2026-01-01 10:00:00 -03'` e `'... +03'` falham; `'2026-01-01 10:00:00 +00:00'`, `'...00.123 +03:00'`, `'...00+00:00'`, `'...T10:00:00Z'` e `'... +0000'` funcionam. Não grava nada errado (a linha é recusada). Reproduz igual na `v0.1.1`.
- **`VALUES (1), (CAST('2026-01-01' AS DATE))` anuncia `int` e o valor sai `0`** (o SQL Server devolve `date`, de maior precedência, ou erro 206 com o inteiro); na ordem inversa dá `1970-01-01`. O tipo anunciado de `ISNULL(@i, 'x')` com `@i INT` vem do 2º argumento (`varchar(1)`) e o valor, `12345`, chega inteiro. Reproduz igual na `v0.1.1`.
- **Mistura de texto e número em `CASE`, `COALESCE` e `IIF` decide o tipo pela primeira linha:** com número na primeira linha, texto que não converte dá 245 (como o SQL Server); com texto na primeira linha (`CASE WHEN k = 1 THEN 'abc' ELSE 2 END`) a coluna sai texto e o `2` chega como `'2'`, onde o SQL Server dá 245. Não perde dado. `CAST(1.5 AS MONEY) + ''` dá 8114 onde o SQL Server dá `1.50`. Reproduz igual na `v0.1.1`.
- **`SELECT ... INTO` de resultado sem linhas** cria a coluna como `nvarchar(max)` (e `SUM`/`MAX`/`MIN` sobre conjunto vazio são anunciados `nvarchar`, onde o SQL Server anuncia o tipo do argumento, e `ISNULL(agregado, literal)` sobre conjunto vazio sai com o tipo do literal, não do agregado: `ISNULL(SUM(d), 0)` anuncia `int` e `ISNULL(MAX(data), '1900-01-01')` anuncia `nvarchar`, onde o SQL Server anuncia `decimal(38,2)` e `date`; o valor está certo); `INSERT` posterior guarda texto e o `ORDER BY` ordena como texto (`1234567890120.00` antes de `2280.00`). Reproduz igual na `v0.1.1`.

---

## [0.1.1] - 2026-12-04

### Adicionado

- **Serviço nativo do Windows:** `cassql.exe` implementa o protocolo do Service Control Manager (`StartServiceCtrlDispatcherW`). `sc.exe create` + `sc.exe start` funcionam sem wrapper e `sc.exe stop` encerra com checkpoint e flush do WAL. Console e WinSW/NSSM seguem funcionando com o mesmo binário. Remove a limitação do erro 1053 da `v0.1.0`.
- **Precisão de 100 ns em `datetime2(7)`, `time(7)` e `datetimeoffset(7)`:** os valores temporais passam a ser guardados em ticks de 100 ns (antes: microssegundos). A 7ª casa decimal é preservada em armazenamento, índices, backup, TDS, `DATEPART(nanosecond)`, `DATEADD` e `DATEDIFF`.
- **Tipos `json` e `vector(n)` nativos no TDS (SQL Server 2025):** o servidor confirma `JSONSUPPORT` (0x0D) e `VECTORSUPPORT` (0x0E, versão 1) no `FEATUREEXTACK` e passa a enviar e receber `JSONTYPE 0xF4` e `VECTORTYPE 0xF5` em colunas, parâmetros RPC e `RETURNVALUE`. Os bytes foram conferidos contra um SQL Server 2025 (17.0.4025.3) real com o `Microsoft.Data.SqlClient` 8.0.0. Clientes que não negociam o recurso (`sqlcmd`/ODBC 17, SSMS, drivers antigos) continuam recebendo texto. `sys.columns` e `sys.types` reportam `json` (244) e `vector` (165, `user_type_id` 255).
- **`RESTORE DATABASE` de `.bak` do Microsoft SQL Server (parcial):** backups completos em um único arquivo, sem compressão e sem criptografia, são lidos direto das páginas do backup (`msbak.rs`) e importados como tabelas, colunas, linhas e `IDENTITY` (semente, incremento e último valor). Aceita `FILE = n` e `REPLACE` (o banco existente só é trocado depois que o novo está completo). `RESTORE HEADERONLY`, `FILELISTONLY`, `LABELONLY` e `VERIFYONLY` leem os metadados reais do backup, assim como `cassql-cli inspect-backup`, `header-only`, `file-list` e `verify-backup` (o `cassql-cli restore` continua restrito a `.bak` do casSQL). Conferido valor a valor contra exportações de SQL Server 2019 (15.0.4382) e 2025 (17.0.4025), e por contagem de linhas contra as amostras `AdventureWorksLT` 2012 a 2022. São recusados com mensagem própria: backups comprimidos (`MSSQLBAK`), diferenciais, de log, de arquivo/filegroup, em stripe e os tirados com transações em andamento (o log não é reaplicado; `WITH CONTINUE_AFTER_ERROR` importa as páginas como estão). Não são importados: índices, constraints, views, procedures, functions, triggers, tabelas com compressão `ROW`/`PAGE` e colunas `sql_variant`, `hierarchyid`, sparse ou computadas não persistidas; cada item ignorado é listado na mensagem do `RESTORE`.

### Alterado

- **`CREATE DATABASE ... FOR ATTACH` usa o mesmo leitor do `RESTORE` de `.bak` Microsoft:** passa a ler o schema real das tabelas (antes: sempre `dbo`), a semente, o incremento e o último valor de `IDENTITY` (antes: sempre `(1,1)`), os valores guardados fora da linha (`text`/`ntext`/`image`, tipos `(max)`, `xml` e row-overflow; antes: `NULL`), os arquivos de dados secundários (`.ndf`), tabelas particionadas e valores vazios no fim da linha (antes: `NULL`). Colunas `char`/`varchar`/`text` com collation fora da code page 1252 são importadas como `nchar`/`nvarchar`/`ntext`. Tabelas com compressão `ROW`/`PAGE` deixam de ser importadas (antes: linhas erradas, sem aviso). Uma página lida com checksum inválido passa a abortar a operação com erro 824. O que não foi importado e as tabelas cuja contagem difere da registrada no catálogo de origem saem na mensagem do comando.

- **Formato em disco dos valores temporais (migração de mão única):** linhas novas gravam as tags `Time7`/`DateTime7`/`DateTimeOffset7`. Dados gravados pela `v0.1.0` continuam legíveis sem conversão em lote: cada linha antiga é lida como o mesmo instante e passa ao formato novo quando é regravada. As chaves de índice de `indexes.json` são refeitas do heap uma única vez na primeira abertura (`"format": 2`). Backups novos saem com `format_version` 2; backups da `v0.1.0` continuam restauráveis.
- **`vector(n)` armazenado em binário:** valores novos gravam a tag `Vector` com os bits de cada `float32`; linhas antigas (texto `[...]`) continuam legíveis e são convertidas na leitura. Para clientes sem `VECTORSUPPORT`, a coluna passa a ser anunciada como `nvarchar(max)` (antes: `varchar(max)`).
- **`@@VERSION` e `sys.dm_os_host_info`** passam a mostrar a versão real do pacote (antes: `0.1.0` fixo no código).
- **Sem volta para a `v0.1.0`:** um diretório de dados ou `.bak` gravado por esta versão não deve ser aberto pelo binário anterior, que não conhece as tags novas. A `v0.1.0` não recusa esses arquivos: abre a pasta sem erro e devolve `NULL` no lugar das linhas, e restaura o `.bak` sem avisar. Faça backup antes de atualizar.

### Corrigido

- **`FOR ATTACH` lia colunas trocadas** em tabelas cuja chave clustered não é a primeira coluna, com índice clustered não único ou com coluna computada: o layout físico (`sysrscols`) era casado com a coluna pela posição no registro, e não pelo identificador da coluna.

### Problemas conhecidos

- **Perda de linhas confirmadas após queda do processo** com uma transação aberta grande (maior que o buffer pool) que fez `UPDATE` aumentando as linhas. Existe também na `v0.1.0`; a `v0.1.1` é um pouco mais sensível. Detalhes e contorno no [README](README.md#problemas-conhecidos).

---

## [0.1.0] - 2026-11-30

Primeira versão pública (**Alpha / Beta**) do **casSQL**, motor de banco de dados relacional nativo em Rust compatível com protocolo MS-TDS e T-SQL do Microsoft SQL Server.

**Métricas Verificadas da Release (2026-11-30):** 23 crates (67 arquivos `.rs`, **107.209 LOC**), **336 testes passando** (0 falhas, 1 ignorado), **0 warnings de compilação (`RUSTFLAGS="-D warnings"`)**, **0 warnings de Clippy (`--all-targets -- -D warnings`)**, apenas **2 blocos `unsafe`** no workspace (ambos `write_volatile` para zeroização; 0 em `cassql-exec`), **21 dependências externas** travadas em `Cargo.lock` e **247 PASS / 76 PARTIAL / 0 FAIL** na auditoria real de 462 comandos T-SQL.

### Adicionado

- **Workspace Modular (23 Crates, 21 Dependências Externas):**
  - 21 bibliotecas internas (`cassql-core`, `cassql-types`, `cassql-funcs`, `cassql-storage`, `cassql-wal`, `cassql-txn`, `cassql-catalog`, `cassql-sql-lexer`, `cassql-sql-parser`, `cassql-sql-bind`, `cassql-plan`, `cassql-exec`, `cassql-tds`, `cassql-net`, `cassql-auth`, `cassql-crypto`, `cassql-backup`, `cassql-agent`, `cassql-admin`, `cassql-platform`, `cassql-diag`) e 2 binários executáveis (`cassql` e `cassql-cli`).
- **Protocolo MS-TDS 7.4 / 8.0 e Rede (`cassql-tds`, `cassql-net`):**
  - Framing multi-pacote, `PreLogin`, `Login7` (ofuscação de senha XOR `0xA5` + troca de nibbles), `SQL Batch`, `RPC` (`sp_executesql`, `sp_prepare`/`sp_execute`/`sp_prepexec`/`sp_unprepare`), `TransactionManager` e `Attention`.
  - Suporte nativo a **TLS via `rustls` / `tokio-rustls`**: MS-TDS 7.4 PreLogin-encapsulated TLS e **TDS 8.0 Strict TLS** (ALPN `tds/8.0`, detecção automática pelo byte `0x16` na mesma porta TCP).
  - Compatibilidade validada ao vivo com **5 pilhas clientes externas**: **SSMS 19 / 20 + Microsoft SMO (`172.64.0`) + `Microsoft.Data.SqlClient` (`6.0.1`)**, **DBeaver (`mssql-jdbc` 13.2.1 — 42/42 PASS)**, **`sqlcmd` / ODBC Driver 17** (462 comandos T-SQL), **unixODBC (`isql`)** e **FreeTDS (`tsql`)**.
- **Motor T-SQL, Tipos e Catálogos (`cassql-sql-*`, `cassql-types`, `cassql-funcs`, `cassql-exec`, `cassql-catalog`):**
  - DQL (**51/51 PASS** na auditoria): `SELECT`, joins, `APPLY`, subqueries, `UNION`/`INTERSECT`/`EXCEPT`, `GROUP BY`/`HAVING`, `TOP`, `OFFSET ... FETCH`, Window Functions, CTEs simples e recursivas, **`IS [NOT] DISTINCT FROM`** (semântica estrita 2VL), **`PIVOT`/`UNPIVOT`** sobre tabelas físicas e subqueries, `FOR JSON PATH` e `FOR XML`.
  - DML e DDL multi-database: `INSERT`/`UPDATE`/`DELETE` com `OUTPUT`, `SELECT INTO`, `INSERT EXEC`, `MERGE`, `TRUNCATE`, `DATABASE`, `SCHEMA`, **`ALTER SCHEMA ... TRANSFER`**, `TABLE`, `INDEX`, `VIEW`, `PROCEDURE`, `FUNCTION`, `TRIGGER`, `SEQUENCE`, `SYNONYM`, **`CREATE`/`ALTER WITH NAME`/`DROP SERVER ROLE`** e `sp_rename` atômico sem corrida concorrente.
  - Integridade referencial completa em `FOREIGN KEY`: ações **`ON DELETE`** e **`ON UPDATE` (`CASCADE`, `SET NULL`, `SET DEFAULT`, `NO ACTION`)** com rollback atômico em `UPDATE` e `MERGE`.
  - Runtime procedural e cursores (**37/37 PASS**): `DECLARE`, `SET`, **`SET TEXTSIZE`/`@@TEXTSIZE`**, `IF`/`ELSE`, `WHILE`, `WAITFOR`, `BEGIN TRY`/`CATCH`, `THROW`, `RAISERROR`, cursores scroll, tabelas temporárias `#tmp`, parâmetros `OUTPUT`.
  - Sistema de tipos SQL Server (`Decimal` até precisão 38, `MONEY`, datas/horários, collations, 3VL, **`CAST(datetime AS float/real)`** bidirecional, **`PARSE`/`TRY_PARSE` com suporte a culturas** `pt-BR`/`de-DE`/`en-US`/etc.) e validação inicial de `json`, `vector(n)` e `VECTOR_DISTANCE`.
  - Mais de 80 views de catálogo `sys.*` / `INFORMATION_SCHEMA.*`, DMVs vivas (`sys.dm_exec_*`, `sys.dm_tran_locks`), **`@@CONNECTIONS`** ao vivo e **`LOGINPROPERTY(..., 'IsLocked')`**.
- **Armazenamento, WAL ARIES e Concorrência ACID (`cassql-storage`, `cassql-wal`, `cassql-txn`):**
  - Páginas fixas de 8 KB com checksum CRC32 obrigatório, Buffer Pool LRU configurável (`ServerConfig.buffer_pool_pages` conectado via `Engine::open_with_buffer_pool`), overflow LOB (> 7.000 B) e índices B-Tree.
  - WAL sequencial com CRC32, reparo de cauda (`repair_tail`), comando **`CHECKPOINT [duration]`** e recuperação ARIES cobrindo DML e **DDL transacional** (`CREATE TABLE`/`DROP TABLE`).
  - 6 níveis de isolamento do SQL Server, 12 modos de lock, escalonamento, detector de deadlocks (`1205`) e MVCC (`3960`).
- **Backup e Restore MTF 1.0 (`cassql-backup`):**
  - Leitor/escritor binário MTF 1.0 (`.bak`) para `BACKUP DATABASE`/`BACKUP LOG` e `RESTORE DATABASE`/`LOG`/`HEADERONLY`/`FILELISTONLY`/`LABELONLY`/`VERIFYONLY` com `COMPRESSION` (gzip), `CHECKSUM`/`NO_CHECKSUM` padrão SQL Server (refletido fielmente em `HasBackupChecksums`), `INIT`/`NOINIT`, `MOVE`, `REPLACE`, `NORECOVERY`/`RECOVERY` e criptografia AES-256-GCM (`BackupCrypto`).
  - Decodificador binário de páginas SQL Server de 8 KB (`sql_page.rs`) validado contra páginas reais de `.mdf` de sistema.
- **Administração, SQL Agent, CLI e Plataforma (`cassql-admin`, `cassql-agent`, `cassql-platform`, `cassql-cli`):**
  - SQL Agent (`msdb`) com jobs multi-step, agendas, histórico, alertas, operadores e despacho T-SQL `msdb.dbo.sp_*`.
  - `DBCC CHECKDB`, `sp_configure`, `sp_who`/`sp_who2`, `sp_help*`, `sp_spaceused`, `sp_rename`, `sp_getapplock`/`sp_releaseapplock`.
  - `ServerConfig::load` com validação estrita de JSON, suporte real a `RUST_LOG` e gravação simultânea de logs em stderr e `<log_dir>/cassql.log`.
  - Suporte nativo a serviço **Linux `systemd`** (`SystemdServiceSpec` + `cassql-cli service-config --os linux`) e nota transparente sobre wrapper WinSW/NSSM no Windows (`--os windows`).
  - `cassql-cli query` aprimorado com `CASSQL_PASSWORD` (sem exigir `--password` na linha de comando), `--file <PATH>` (UTF-8 com/sem BOM) e **TDS 8.0 Strict TLS** (`--tls`, `--ca-cert`, `--trust-server-cert`).
- **Distribuição, Containers e Governança Open-Source:**
  - `LICENSE` (MIT), `README.md`, `SECURITY.md`, `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, `CHANGELOG.md`, `config.example.json` e `.env.example`.
  - `Dockerfile` multi-stage (usuário não-root `cassql`) e `docker-compose.yml` com bind `127.0.0.1:1433:1433` e exigência explícita de `CASSQL_SA_PASSWORD`.
  - Workflows GitHub Actions (`.github/workflows/ci.yml` em Linux/macOS/Windows e `.github/workflows/release.yml` com artefatos e checksums SHA-256) e templates de Issue/PR em Português do Brasil.
  - Metadados completos (`license`, `authors`, `description`, `readme`, `keywords`, `categories`) nos manifestos Cargo dos 23 pacotes.

### Segurança

- Alterado o endereço de escuta padrão (`ServerConfig::default().listen_addr`) de `0.0.0.0` para `127.0.0.1`.
- Endurecido o bootstrap de `sa`: o servidor recusa iniciar em interfaces não-loopback utilizando a senha padrão de bootstrap, exigindo `CASSQL_SA_PASSWORD` (ou alteração explícita) e emitindo aviso alto em loopback.
- Removida credencial fixa `123456` e bind `0.0.0.0` do script `run.ps1`, passando a exigir `$env:CASSQL_SA_PASSWORD` e escutar em `127.0.0.1` por padrão.
- Adicionados timeouts de handshake (30 s para `peek`/TLS/PreLogin/Login7) e inatividade (600 s) em `cassql-net` contra ataques Slowloris.
- Adicionada guarda de profundidade de recursão (`MAX_EVAL_EXPR_DEPTH = 256`, erro SQL `8631`) em `cassql-exec/src/eval.rs` e reduzida a reserva de pilha das threads Tokio de 256 MiB para 16 MiB.
- Removidos os 2 blocos `unsafe` evitáveis de `cassql-exec/src/sec.rs` (0 `unsafe` no motor SQL).
- Corrigido acesso a bancos `RESTRICTED_USER` para retornar erro autêntico **`18456` (State 38)** a logins não autorizados.
- Implementados **`DROP MASTER KEY`** (com checagem de dependências DMK em `KeyHierarchy::drop_database_master_key`) e **`CLOSE ALL SYMMETRIC KEYS`**.
- Ativadas regras completas em `.gitignore` para impedir versionamento acidental de dados em runtime (`casdata/`, `*.db`, `*.bak`), chaves/segredos (`security.json`, `smk.kek`, `.env`, `*.pem`, `*.key`) e logs locais.
- Autenticação PBKDF2-HMAC-SHA256 (100k iterações, salt 16 B `OsRng`, comparação em tempo constante), lockout (5 tentativas / 300 s), hierarquia SMK/DMK em AES-256-GCM e auditoria JSONL sem vazamento de credenciais.

### Limitações Conhecidas

- Estágio **Alpha / Beta**: não recomendado ainda para cargas críticas de produção.
- Restauração ponta a ponta de arquivos `.bak` oficiais gerados externamente pelo Microsoft SQL Server (streams `MQDA` comprimidos/criptografados e reconstrução de `sys.sysschobjs`) permanece fora do escopo validado na `v0.1.0`.
- `datetime2(7)` armazena internamente em microssegundos (6 casas decimais; a 7ª casa de 100 ns é truncada na leitura e emitida como `0`).
- Escalabilidade de índices em memória (`indexes.json`) e coordenação global do catálogo por `Mutex`.
- Recursos Enterprise não implementados na `v0.1.0`: Always On Availability Groups, Replication, Mirroring, Log Shipping automático, SQL CLR, Service Broker, Linked Servers, MSDTC, In-Memory OLTP, Columnstore físico, Full-Text Search, tipos espaciais (`GEOGRAPHY`/`GEOMETRY`), `HIERARCHYID`, MARS, BulkLoadBCP, Kerberos/SSPI/Entra ID, TDE transparente de páginas, Always Encrypted, RLS/DDM e tokens wire nativos `JSONTYPE 0xF4`/`VECTORTYPE 0xF5`.
- No Windows, `cassql.exe` é binário de console e requer wrapper (WinSW/NSSM) para execução como Serviço Windows.
