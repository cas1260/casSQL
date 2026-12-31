# Recursos do cluster Raft

## Desde a 0.2.7

- **Execução no líder:** depois de `EXEC cassql_enable_raft_v4`, a porta `rw` executa o T-SQL no líder, dentro de uma transação local, e envia ao log as linhas alteradas e os contadores usados. Os outros nós aplicam essas linhas sem repetir o comando. Definições, permissões e configuração continuam indo como comando.
- **Service Broker e C#:** mensagens, ativação e chamadas em C# rodam só no líder, também dentro de transação e de módulos, e seus efeitos seguem na mesma entrada do log.
- **Agent:** o passo roda só no líder e continua sendo um `SELECT`, `INSERT`, `UPDATE` ou `DELETE` em `master`. A gravação e o avanço do trabalho seguem na mesma entrada do log.
- **Ledger:** o líder prepara as linhas do livro, e a ordem é a de confirmação no log.
- **Conversão:** procedures, views, gatilhos, funções, sequências, sinônimos, tipos e esquemas são levados. Módulo com comando recusado no cluster ou com SQL dinâmico montado em variável aparece na lista de impedimentos, assim como C#, Ledger, Service Broker com objetos e propriedades estendidas.
- **Volta de versão:** depois da ativação, a 0.2.6 não abre a pasta do nó. Restaure o backup de todos os nós.

## Desde a 0.2.6

- **Consultas e bancos de usuário:** `rw` e `ro` executam consultas no nó após confirmar quórum. São aceitos junções, agrupamento, `TOP`, CTEs, funções de janela, views de sistema e opções `SET` de sessão. As dicas `NOLOCK`, `READUNCOMMITTED` e `READCOMMITTED` não mostram alterações pendentes de outras sessões. Conecte diretamente no banco desejado ou use o padrão do login. A permissão é reavaliada a cada comando. `DROP DATABASE` e parte de `ALTER DATABASE` são aceitos.
- **Tabelas e índices:** em `dbo`, use chaves, restrições, `IDENTITY`, `SCOPE_IDENTITY()`, parte de `ALTER TABLE`, `CREATE INDEX` e `DROP INDEX`. FK exige `NO ACTION`, tabelas distintas e tipos iguais de inteiro ou `uniqueidentifier`. Sem índice filtrado ou `ALTER INDEX`. Limites: 1 MiB por linha serializada, 1.700 bytes por chave e 64 KiB de texto por comando comum. Conflito de escrita retorna 1222 imediatamente; na 0.2.7, depois de `EXEC cassql_enable_raft_v4`, espera conforme `SET LOCK_TIMEOUT`.
- **Atualização:** faça backup com os nós parados. Atualize todos antes de usar comandos novos; com um nó na 0.2.5, comandos que dependem do formato novo retornam 40510. Se a recusa for temporária, a mensagem informa o motivo e quando repetir. Depois do primeiro uso do formato novo, só volte à 0.2.5 com a cópia de segurança anterior.
- **Recuperação:** cada nó sem sharding publica a primeira imagem logo após entrar no grupo. Uma queda antes da publicação ainda pode impedir a reabertura. Imagens acima de 1 GiB são transferidas em blocos, com retomada da mesma imagem e conferência por SHA-256. A captura exige espaço livre de cerca de duas vezes os dados.
- **Administração:** o casStudio mostra o painel Always On pelo gateway, com `VIEW SERVER STATE`. Se um nó voltar vazio com o mesmo ID, o log do líder e o painel orientam a reposição com identidade nova, TLS mútuo e `replacement_learner`.

Veja [Cluster Raft experimental](../README.md#cluster-raft-experimental) para os comandos de conversão, os tipos aceitos e os demais limites.

## Service Broker, CLR e Ledger desde a 0.2.4

- **Formato:** o Raft mantém as entradas `Sql` antigas. Uma variante distinta `SqlV2` transporta a versão nova; a 0.2.3 rejeita a variante no transporte. O primeiro comando V2 marca o catálogo em todos os nós. Checkpoints marcados têm cabeçalho próprio e incluem o catálogo marcado. Abertura e reconstrução continuam aceitando checkpoints antigos. Não fazer downgrade depois de habilitar o formato.
- **Cluster misto:** antes de habilitar o formato, o líder exige resposta autenticada de todos os membros admitidos, inclusive aprendizes. A verificação e a proposta são serializadas com mudanças de filiação e vinculadas ao mandato. Indisponibilidade ou versão anterior mantém os novos recursos em 40510. Uma vez confirmada a marca, novos membros precisam anunciar suporte antes da admissão.
- **Ledger:** DDL e DML são comandos. Transações seguem o mandato Raft; relógio, GUIDs e ordenação são determinados pela entrada. Hashes e blocos são materializados localmente pelos mesmos comandos. A verificação lê o estado do nó consultado.
- **Service Broker:** comandos confinados ao próprio banco. `WAITFOR (RECEIVE ...)` aguarda apenas no líder; o log contém tentativas sem espera. Temporizador e ativação usam propostas do líder, revalidadas contra o estado confirmado. Uma ativação precisa consumir mensagem e confirmar efeitos na mesma transação replicada.
- **CLR:** DDL de assembly e confiança são comandos. O binário e os resultados são limitados ao tamanho seguro da proposta. O líder executa sem bloquear o aplicador. Na confirmação, cada nó reconfere o módulo, os hashes das imagens, a confiança, `clr enabled` e a permissão efetiva, antes de usar o resultado tipado. Seguidores e replay nunca chamam o CLR. Sem efeitos externos ou execução CLR implícita em gatilhos, agregados, tipos ou conexões de contexto graváveis.
- **Falhas:** proposta de resultado incerto retorna 40511, sem repetição automática. Mudança de mandato aborta transações ainda abertas. O primeiro comando que ativa um formato novo aguarda a imagem local no líder. Se a imagem não ficar pronta no prazo, a mensagem informa que nada foi gravado e pede para repetir. A reconstrução usa a imagem publicada e o log confirmado; sem imagem local após uma queda, um nó que já aplicou entradas precisa ser ressincronizado a partir de um nó íntegro.
