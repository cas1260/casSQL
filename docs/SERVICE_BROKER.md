# Service Broker no casSQL

## O que é

Fila de mensagens dentro do banco. A ordem é garantida dentro da conversa e a entrega acontece uma só vez, dentro da transação: um `ROLLBACK` devolve a mensagem à fila.

## Ligar

Banco novo nasce com o Service Broker ligado. Banco que já existia fica desligado até:

```sql
ALTER DATABASE MeuBanco SET ENABLE_BROKER;
```

- `DISABLE_BROKER`: desliga.
- `NEW_BROKER`: troca o GUID e **apaga as conversas**.
- `ERROR_BROKER_CONVERSATIONS`: encerra as conversas com erro.

Essas opções não valem dentro de transação (erro 226). Dois bancos ligados com o mesmo GUID geram o erro 9772. `HONOR_BROKER_PRIORITY` não é suportado (40517).

## Exemplo completo

Um serviço faz um pedido, o outro responde, e os dois lados encerram. Execute na ordem. O comando anterior a `SEND` e `RECEIVE` precisa terminar com `;`.

```sql
CREATE DATABASE LojaDemo;
GO
USE LojaDemo;
GO
CREATE USER usr_fila WITHOUT LOGIN; -- dono do serviço que recebe; usado na ativação
GO
CREATE MESSAGE TYPE [//loja/Pedido] VALIDATION = NONE;
CREATE MESSAGE TYPE [//loja/Resposta] VALIDATION = NONE;
CREATE CONTRACT [//loja/Contrato] (
    [//loja/Pedido] SENT BY INITIATOR,
    [//loja/Resposta] SENT BY TARGET);
CREATE QUEUE dbo.FilaPedidos;
CREATE QUEUE dbo.FilaRespostas;
CREATE SERVICE [//loja/Cliente] ON QUEUE dbo.FilaRespostas;
CREATE SERVICE [//loja/Estoque] AUTHORIZATION usr_fila ON QUEUE dbo.FilaPedidos ([//loja/Contrato]);
GO
-- 1. O cliente abre a conversa e envia o pedido
DECLARE @h uniqueidentifier;
BEGIN TRANSACTION;
BEGIN DIALOG @h FROM SERVICE [//loja/Cliente] TO SERVICE '//loja/Estoque'
    ON CONTRACT [//loja/Contrato] WITH ENCRYPTION = OFF;
SEND ON CONVERSATION @h MESSAGE TYPE [//loja/Pedido] (N'pedido 1');
COMMIT;
GO
-- 2. O estoque recebe, responde e encerra o lado dele
DECLARE @h uniqueidentifier, @tipo sysname, @corpo nvarchar(max);
BEGIN TRANSACTION;
WAITFOR (RECEIVE TOP (1) @h = conversation_handle, @tipo = message_type_name,
    @corpo = CAST(message_body AS nvarchar(max)) FROM dbo.FilaPedidos), TIMEOUT 5000;
IF @tipo = N'//loja/Pedido'
BEGIN
    SEND ON CONVERSATION @h MESSAGE TYPE [//loja/Resposta] (N'aceito: ' + @corpo);
    END CONVERSATION @h;
END;
COMMIT;
GO
-- 3. O cliente lê a resposta, depois o EndDialog, e encerra o lado dele
DECLARE @h uniqueidentifier, @tipo sysname, @corpo nvarchar(max);
BEGIN TRANSACTION;
WAITFOR (RECEIVE TOP (1) @h = conversation_handle, @tipo = message_type_name,
    @corpo = CAST(message_body AS nvarchar(max)) FROM dbo.FilaRespostas), TIMEOUT 5000;
SELECT @tipo AS tipo, @corpo AS corpo;
WAITFOR (RECEIVE TOP (1) @h = conversation_handle, @tipo = message_type_name
    FROM dbo.FilaRespostas), TIMEOUT 5000;
IF @tipo = N'http://schemas.microsoft.com/SQL/ServiceBroker/EndDialog'
BEGIN
    END CONVERSATION @h;
END;
COMMIT;
GO
```

Mensagens de sistema: `.../ServiceBroker/EndDialog`, `/Error` e `/DialogTimer`. Cada lado encerra o seu.

Outros itens: `VALIDATION = EMPTY | WELL_FORMED_XML`, `SENT BY ANY`, `GET CONVERSATION GROUP`, `MOVE CONVERSATION` e `BEGIN CONVERSATION TIMER (@h) TIMEOUT = 60;`. Nome de serviço diferencia maiúsculas. Na fila, `SELECT` funciona; `INSERT`, `UPDATE`, `DELETE` e DDL de tabela são recusados. `RECEIVE` não vale em função. Com `RETENTION = ON`, as mensagens ficam até o fim da conversa.

## Ativação

A fila chama uma procedure quando há mensagens. Continuação do exemplo:

```sql
CREATE PROCEDURE dbo.AtenderPedidos AS
BEGIN
    DECLARE @h uniqueidentifier, @tipo sysname;
    BEGIN TRANSACTION;
    WAITFOR (RECEIVE TOP (1) @h = conversation_handle, @tipo = message_type_name
        FROM dbo.FilaPedidos), TIMEOUT 1000;
    IF @tipo = N'//loja/Pedido'
    BEGIN
        SEND ON CONVERSATION @h MESSAGE TYPE [//loja/Resposta] (N'aceito');
    END;
    IF @tipo IS NOT NULL
    BEGIN
        END CONVERSATION @h;
    END;
    COMMIT;
END;
GO
GRANT EXECUTE ON dbo.AtenderPedidos TO usr_fila;
GRANT RECEIVE ON dbo.FilaPedidos TO usr_fila;
ALTER QUEUE dbo.FilaPedidos WITH ACTIVATION (STATUS = ON,
    PROCEDURE_NAME = dbo.AtenderPedidos, MAX_QUEUE_READERS = 2, EXECUTE AS 'usr_fila');
```

- Até `MAX_QUEUE_READERS` leitores por fila e 64 no servidor. Se a procedure falha ou não recebe nada, a próxima tentativa espera de 1 a 60 s.
- Ela roda com a identidade do `EXECUTE AS` (`SELF`, `'usuário'` ou `OWNER`). Usuário apagado ou recriado não roda.
- A procedure não pode trocar de identidade, nem chamar módulo com `EXECUTE AS`.
- Não há cadeia de propriedade: o usuário precisa de permissão direta nas tabelas.
- **Atenção:** quem pode alterar a procedure muda o que roda com essa identidade.

## Permissões

- Criar objetos: `CREATE QUEUE`, `CREATE SERVICE`, `CREATE CONTRACT` e `CREATE MESSAGE TYPE` no banco.
- `CREATE CONTRACT` exige `REFERENCES` em todos os tipos de mensagem; `CREATE SERVICE`, na fila e em todos os contratos especificados.
- `BEGIN DIALOG` exige `RECEIVE` na fila de origem e `REFERENCES` no contrato, inclusive `[DEFAULT]` quando omitido. Exemplo: `GRANT REFERENCES ON CONTRACT::[contrato] TO u`.
- `CONTRACT::` e `MESSAGE TYPE::` aceitam `CONTROL`, `ALTER`, `TAKE OWNERSHIP`, `REFERENCES` e `VIEW DEFINITION`.
- `GRANT SEND ON SERVICE::[b] TO u`: `[b]` é o destino e `u` é o **dono** do serviço de origem.
- `END CONVERSATION` exige ser o dono da conversa, `db_owner` ou `sysadmin`. No lado que inicia, o dono é quem executou o `BEGIN DIALOG`; no lado que recebe, é o dono do serviço (`CREATE SERVICE ... AUTHORIZATION`). Sem isso: erro 15247.

## Acompanhar

No casStudio, abra a pasta Service Broker do banco. Em SQL: `sys.service_queues`, `sys.services`, `sys.conversation_endpoints`, `sys.transmission_queue`, `sys.routes`, `sys.remote_service_bindings`, `sys.service_broker_endpoints`, `sys.dm_broker_connections`, `sys.dm_broker_activated_tasks` e `sys.dm_broker_queue_monitors`.

## Entre bancos da mesma instância

1. Habilite o Broker em ambos os bancos (`ALTER DATABASE ... SET ENABLE_BROKER`). Crie a fila e o serviço em cada banco. Se usar contrato próprio, crie o mesmo contrato e tipos de mensagem nos dois; o motor resolve os IDs locais pelos nomes.
2. No destino, conceda `GRANT CONNECT TO public` e `GRANT SEND ON SERVICE::[Pedidos] TO public`. Faça o mesmo no banco de origem para o serviço de resposta, se houver. Essas permissões valem para todos os membros de `public`; use um serviço dedicado. `DENY` prevalece.
3. Abra o diálogo na origem com `BEGIN DIALOG @h FROM SERVICE [Cliente] TO SERVICE 'Pedidos' ON CONTRACT [DEFAULT] WITH ENCRYPTION = OFF;`. `AutoCreatedLocal` procura primeiro no banco de origem e então na instância. Se houver mais de um destino, especifique o GUID em `TO SERVICE 'Pedidos', '<broker_instance>'` (veja `sys.databases.service_broker_guid`) ou crie uma rota `LOCAL` específica. O motor deixa ambiguidades na transmissão em vez de escolher arbitrariamente.
4. Execute `SEND ON CONVERSATION @h (0x01);`. No destino, execute `RECEIVE TOP (1) conversation_handle, message_body FROM dbo.FilaPedidos;`. A gravação nas duas pontas usa a mesma transação e o mesmo WAL. Se o destino estiver indisponível ou ocupado, veja `sys.transmission_queue`; a manutenção tenta novamente.

Dentro de um banco, `SEND` é verificado em nome do dono do serviço de origem. Entre bancos, a origem precisa de `RECEIVE` em sua fila; no destino vale somente `public`, sem reaproveitar login, `dbo` ou IDs de usuários. `TRUSTWORTHY ON` continua recusado. `ENCRYPTION = OFF` autoriza o diálogo sem credenciais próprias; não altera a proteção do transporte entre servidores.

## Entre servidores casSQL

O protocolo `cassql-broker/1` é exclusivo do casSQL. **Não se comunica com o Service Broker do Microsoft SQL Server.** As Open Specifications consultadas não publicam o formato de rede do protocolo adjacente.

1. Em cada servidor standalone, configure `broker_transport` no JSON de configuração: `identity` (nome local do certificado), `ca_file`, `cert_file`, `key_file` e `peers`. Em `peers`, a chave é o `service_broker_guid` do banco remoto; o valor tem `address` (`IP:porta`), `server_name` (nome TLS) e `cert_file` (certificado público do par). Configure as duas direções. Os certificados precisam permitir autenticação de cliente e servidor, e as chaves privadas ficam só nos respectivos servidores.
2. Em `master`, execute em ambos os servidores, ajustando IP, porta e nome do certificado:

   ```sql
   CREATE ENDPOINT BrokerTcp STATE = STARTED
       AS TCP (LISTENER_PORT = 4022, LISTENER_IP = ('127.0.0.1'))
       FOR SERVICE_BROKER (AUTHENTICATION = CERTIFICATE local_tls,
                           ENCRYPTION = REQUIRED ALGORITHM AES);
   ```

   `local_tls` deve corresponder a `broker_transport.identity`. O listener só abre com a configuração TLS carregada e o endpoint confirmado e `STARTED`; `STOPPED`, `DISABLED` ou `DROP ENDPOINT` desativam o listener. Use IP acessível ao par em hosts distintos. A configuração não é instalada por restore de banco.
3. Crie filas, serviços e permissões `CONNECT`/`SEND` para `public` como no exemplo entre bancos. Na origem, crie `CREATE ROUTE RPedidos WITH SERVICE_NAME = 'Pedidos', BROKER_INSTANCE = '<guid-destino>', ADDRESS = 'TCP://192.0.2.20:4022';`. Repita na outra ponta para o serviço de resposta. `msdb` controla a entrada pelas rotas `LOCAL`; a rota padrão permite a busca local.
4. Use `BEGIN DIALOG ... WITH ENCRYPTION = OFF`, `SEND` e `RECEIVE` como no exemplo anterior. A rede sempre exige TLS mútuo com CA, nome e certificado do par. O servidor confirma só após persistir mensagem e sequência na mesma transação. A confirmação libera a próxima mensagem da conversa sem esperar a sondagem de 1 s; sem confirmação, o reenvio espera até 60 s.

Mensagens dirigidas a uma conversa encerrada com identidade válida podem ser descartadas sem reabrir a conversa. Após mais de 7 dias sem alteração, a manutenção apaga em lotes os recibos elegíveis sem ponta local: sequência maior que zero, quadro terminal ou remetente que não iniciou o diálogo. Recibos antigos sem timestamp e recibos não terminais da sequência inicial do iniciador permanecem. Restaurar o emissor com o mesmo GUID a partir de um backup de mais de 7 dias pode repetir uma conversa já encerrada; nesse caso, use `NEW_BROKER` ou `ERROR_BROKER_CONVERSATIONS`.

Na rede, `8408` (contrato), `8426` (conversa ausente), `8430` (corpo não vazio) e `9615` (validação XML) são recusas definitivas. A origem ativa recebe `Error` e muda para `ER`; se já encerrou, apenas limpa a transmissão. Corpo inválido em conversa existente também gera `Error` com `-8499` e estado `ER` no destino. Outros motivos aparecem em `transmission_status`.

Na fila, `Error` tem `message_sequence_number = -1` e `DialogTimer`, `-2`. `RECEIVE` mantém a ordem de enfileiramento dentro da conversa. O `<Code>` dos erros do sistema é negativo; `END CONVERSATION ... WITH ERROR` conserva o código positivo informado. Receber `Error` muda o estado para `ER`; receber `EndDialog`, para `DI`.

Limites: corpo de 240 KiB, frame de 1 MiB, 32 conexões entrantes e 16 envios simultâneos. Destinos TCP devem usar IP/porta cadastrados. `MIRROR_ADDRESS` exige dois endereços TCP, `SERVICE_NAME` e `BROKER_INSTANCE`; esta versão só usa o endereço cadastrado para o GUID, sem failover automático. `TRANSPORT` não encaminha mensagens. Vínculos remotos são catalogados, mas a entrega que exige segurança de diálogo por certificado é recusada. Não restaure uma imagem antiga com o mesmo GUID se o outro servidor continuou recebendo: o backup volta ao estado das confirmações da data da cópia.

## Problemas comuns

- **Mensagem não chega:** ela fica em `sys.transmission_queue`, com o motivo em `transmission_status` (ou `GET_TRANSMISSION_STATUS(@h)`). Segue sozinha quando puder; a manutenção passa a cada segundo.
- **Fila desligada:** cinco `ROLLBACK` seguidos com `RECEIVE` desligam a fila (rollback até savepoint não conta). Corrija a causa e execute `ALTER QUEUE dbo.f WITH STATUS = ON`.
- **Ativação não roda:** confira o usuário do `EXECUTE AS`, o `EXECUTE` na procedure, o `RECEIVE` na fila e as permissões nas tabelas.

## Backup e restauração

- `BACKUP` leva só o que foi confirmado.
- Depois de `RESTORE`, serviços, contratos e tipos de mensagem que tinham outro dono passam para `dbo`, com aviso. Confira então quem precisa de `SEND`.
- `RESTORE` volta com o Service Broker desligado, salvo com `WITH ENABLE_BROKER`, `NEW_BROKER` ou `ERROR_BROKER_CONVERSATIONS`.
- A ativação sempre volta desligada: use novo `ALTER QUEUE ... ACTIVATION (STATUS = ON, EXECUTE AS ...)`.
- Pasta de dados com fila ou serviço não abre em versão anterior à 0.2.4. Para voltar, use um backup feito antes.

## Limites

- `BROKER PRIORITY` (40517): faltam regras de correspondência por serviço/contrato e aplicação de prioridade na entrega.
- `EVENT NOTIFICATION` (40517): faltam inscrições, filtragem e emissão transacional de eventos.
- `VALIDATION = VALID_XML` (40517): faltam catálogo de coleções XSD, vínculo ao tipo e validação contra o esquema.
- `ENCRYPTION` é aceita sem efeito dentro do mesmo banco. Entre bancos ou servidores, use `ENCRYPTION = OFF`.
- Raft 0.2.4, sem sharding: entrega só dentro do banco; `ROUTE`, `ENDPOINT` e `REMOTE SERVICE BINDING` são recusados (40510). DDL de mensagem, contrato, serviço e fila; diálogo, envio, recebimento, encerramento, grupo e temporizador são comandos replicados. `DECLARE` escalar e comandos do Broker podem compartilhar um lote. `WAITFOR (RECEIVE ...)` consulta a fila confirmada no líder e só propõe com mensagem candidata. Cancelamento, desconexão, parada e KILL interrompem a espera antes de uma proposta; a proposta já iniciada termina normalmente.
- A manutenção Raft acorda no commit que enfileira mensagens, além da verificação periódica. Processa até 32 trabalhos por rodada e cede execução entre rodadas cheias. As páginas vazias das filas são recolhidas por comando replicado e reaproveitadas.
- Desde a 0.2.7, com o T-SQL ampliado ativo, os comandos do Broker rodam no líder junto com outras instruções, em transações e procedures. `ROUTE`, `ENDPOINT` e `REMOTE SERVICE BINDING` continuam recusados (40510), e a procedure de ativação segue o formato abaixo.
- Ativação Raft: um leitor, procedure local sem parâmetros iniciada por `RECEIVE` na própria fila, seguida opcionalmente de `INSERT ... VALUES` determinístico. Consumo e efeitos confirmam na mesma transação. O líder alterna trabalhos e espera de 1 a 60 s após falhas. Com poison message handling ligado, cinco rollbacks de recebimento sem sucesso desativam a fila por consenso. Um rollback pode não ser contado se o líder mudar ou perder contato com a maioria naquele instante. `RECEIVE INTO`, `WAITFOR (GET CONVERSATION GROUP ...)`, `MOVE CONVERSATION`, prioridade e entrega entre bancos ou servidores ficam fora do subconjunto. Veja [formato e atualização do cluster](CLUSTER_RECURSOS_024.md).
- `RECEIVE` e ativação usam índices em memória. A primeira consulta após abrir ou restaurar o banco percorre o heap para montá-los; a manutenção de mensagens órfãs ainda percorre as filas.

## Referências da Microsoft

- DDL: [CREATE ROUTE](https://learn.microsoft.com/en-us/sql/t-sql/statements/create-route-transact-sql), [ALTER ROUTE](https://learn.microsoft.com/en-us/sql/t-sql/statements/alter-route-transact-sql), [DROP ROUTE](https://learn.microsoft.com/en-us/sql/t-sql/statements/drop-route-transact-sql), [CREATE ENDPOINT](https://learn.microsoft.com/en-us/sql/t-sql/statements/create-endpoint-transact-sql), [CREATE REMOTE SERVICE BINDING](https://learn.microsoft.com/en-us/sql/t-sql/statements/create-remote-service-binding-transact-sql).
- Comportamento: [Service Broker Routing](https://learn.microsoft.com/en-us/sql/database-engine/service-broker/service-broker-routing), [Dialog Security](https://learn.microsoft.com/en-us/sql/database-engine/service-broker/service-broker-dialog-security), [TRUSTWORTHY](https://learn.microsoft.com/en-us/sql/relational-databases/security/trustworthy-database-property), [dono do serviço e SEND](https://learn.microsoft.com/en-us/sql/database-engine/service-broker/identity-and-access-control), [CONNECT e SEND para public](https://learn.microsoft.com/en-us/sql/database-engine/service-broker/how-to-configure-target-services-for-anonymous-dialog-security-transact-sql).
- Visões: [sys.routes](https://learn.microsoft.com/en-us/sql/relational-databases/system-catalog-views/sys-routes-transact-sql), [sys.service_broker_endpoints](https://learn.microsoft.com/en-us/sql/relational-databases/system-catalog-views/sys-service-broker-endpoints-transact-sql), [sys.remote_service_bindings](https://learn.microsoft.com/en-us/sql/relational-databases/system-catalog-views/sys-remote-service-bindings-transact-sql), [sys.transmission_queue](https://learn.microsoft.com/en-us/sql/relational-databases/system-catalog-views/sys-transmission-queue-transact-sql), [sys.dm_broker_connections](https://learn.microsoft.com/en-us/sql/relational-databases/system-dynamic-management-views/sys-dm-broker-connections-transact-sql).
- Protocolo: [SQL Server Protocols — Technical Documents](https://learn.microsoft.com/en-us/openspecs/sql_server_protocols/ms-sqlprotlp/3432cb95-3f91-446d-86d7-b9ea0816464e), [Service Broker Communication Protocols](https://learn.microsoft.com/en-us/sql/database-engine/service-broker/service-broker-communication-protocols).
