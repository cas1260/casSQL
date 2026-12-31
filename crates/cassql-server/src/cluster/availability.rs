//! Grupo de disponibilidade: nomes e política gravados por cima do cluster. Eleição, quórum e cópia dos dados são só do Raft.

use super::*;
use super::sql_v4::Effects;
use cassql_catalog::{AvailabilityGroupMeta, AvailabilityListenerMeta, AvailabilityReplicaMeta, SecondaryAccess};
use cassql_sql_parser::availability::{Action, Address, Listener, OptionValue, Replica, Value};
use cassql_net::server::ReadRoute;
use std::net::Ipv4Addr;

const MIN_REPLICAS: usize = 3;
const DEFAULT_PORT: u16 = 1433;
/// Soma dos prazos do líder: admissão, transações abertas e troca.
const PEER_WAIT: Duration = Duration::from_secs(30);

/// JOIN ou FAILOVER pedido na secundária. O nó de origem vem do canal autenticado, nunca do pedido.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PeerRequest { login: String, principal_id: i32, group: String, failover: bool }

type PeerReply = Result<String, (i32, String)>;

/// Votante confirmado do cluster.
struct Member { id: u64, raft: SocketAddr, tds: Option<SocketAddr> }

/// Vale só se o grupo ainda for o `expected`, igual em todos os nós.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GroupChange {
    login: String,
    principal_id: i32,
    expected: Option<AvailabilityGroupMeta>,
    next: Option<AvailabilityGroupMeta>,
}

#[derive(Debug)]
enum Plan {
    Change(Option<AvailabilityGroupMeta>),
    /// Já está como o comando pede.
    Nothing(String),
}

fn error(number: i32, message: impl Into<String>) -> CasError { CasError::Sql { number, message: message.into() } }
fn refused(message: impl Into<String>) -> CasError { error(40510, message) }
fn same(left: &str, right: &str) -> bool { left.to_lowercase() == right.to_lowercase() }
fn valid_name(name: &str, limit: usize) -> bool { !name.trim().is_empty() && name.chars().count() <= limit && !name.chars().any(char::is_control) }
fn missing(name: &str) -> CasError { error(15151, format!("O grupo de disponibilidade '{name}' não existe ou você não tem permissão.")) }
fn no_replica(name: &str) -> CasError { error(15151, format!("A réplica '{name}' não existe no grupo de disponibilidade.")) }
fn forced() -> CasError {
    refused("Failover forçado com perda de dados não existe no casSQL: a troca de primária exige a maioria dos nós. Use FAILOVER.")
}
fn unconfirmed() -> CasError {
    error(41131, "O failover pode ter sido iniciado, mas esta réplica não se confirmou como primária no prazo; confira o painel antes de repetir.")
}
fn forbidden() -> CasError { CasError::Permission("Comandos de grupo de disponibilidade exigem CONTROL SERVER efetivo".into()) }

/// O comando, quando é o único do lote.
pub(super) fn command(sql: &str) -> Option<(String, Action)> {
    if sql.len() > MAX_BATCH_BYTES || !sql.as_bytes().windows(12).any(|word| word.eq_ignore_ascii_case(b"AVAILABILITY")) { return None; }
    let [Statement::AvailabilityGroup { name, action }]: [Statement; 1] = cassql_sql_parser::parse_sql(sql).ok()?.try_into().ok()? else { return None; };
    Some((name, *action))
}

/// Calcula o próximo estado. Nada é gravado aqui: quem confirma é o log. `node` é o nó que recebeu o comando.
fn plan(current: Option<&AvailabilityGroupMeta>, name: &str, action: &Action, members: &[Member], databases: &[String], node: u64) -> CasResult<Plan> {
    if let Action::Create { options, databases: listed, replicas, listener } = action {
        if let Some(group) = current {
            if same(&group.name, name) { return Err(error(41042, format!("O grupo de disponibilidade '{name}' já existe."))); }
            return Err(refused(format!("O cluster aceita um só grupo de disponibilidade, e '{}' já existe.", group.name)));
        }
        if !valid_name(name, 128) { return Err(refused("Nome de grupo de disponibilidade inválido.")); }
        if members.len() < MIN_REPLICAS {
            return Err(refused(format!("Um grupo de disponibilidade exige pelo menos {MIN_REPLICAS} nós votantes; este cluster tem {}.", members.len())));
        }
        check_group_options(options, members.len())?;
        check_databases(listed, databases)?;
        let absent: Vec<_> = databases.iter().filter(|known| !listed.is_empty() && !listed.iter().any(|item| same(item, known))).cloned().collect();
        if !absent.is_empty() { return Err(refused(format!("O grupo inclui todos os bancos de usuário do cluster. Faltam na lista: {}.", absent.join(", ")))); }
        let mut group = AvailabilityGroupMeta { id: Uuid::new_v4(), name: name.into(), replicas: Vec::new(), listener: None };
        for replica in replicas { add_replica(&mut group, replica, members)?; }
        let absent: Vec<_> = members.iter().filter(|member| group.replica(member.id).is_none()).map(|member| format!("TCP://{}", member.raft)).collect();
        if !absent.is_empty() { return Err(refused(format!("O grupo inclui todos os nós do cluster. Faltam réplicas com ENDPOINT_URL: {}.", absent.join(", ")))); }
        for replica in &mut group.replicas { replica.joined = replica.node == node; }
        group.listener = listener.as_ref().map(|listener| new_listener(listener, members)).transpose()?;
        check_routing(&group)?;
        return Ok(Plan::Change(Some(group)));
    }

    let mut group = current.filter(|group| same(&group.name, name)).cloned().ok_or_else(|| missing(name))?;
    match action {
        Action::Create { .. } => unreachable!("tratado acima"),
        Action::Drop => return Ok(Plan::Change(None)),
        Action::Failover => return Err(error(41122, format!("Esta réplica já é a primária do grupo '{name}'. Execute FAILOVER na secundária que deve assumir."))),
        Action::ForcedFailover => return Err(forced()),
        Action::Offline => return Err(refused("OFFLINE não é aceito: o grupo de disponibilidade segue o cluster Raft.")),
        Action::GrantCreateDatabase { grant: true } => return Ok(Plan::Nothing("O cluster já cria os bancos em todas as réplicas.".into())),
        Action::GrantCreateDatabase { grant: false } => return Err(refused("DENY CREATE ANY DATABASE não é aceito: o cluster cria os bancos em todas as réplicas.")),
        Action::Set(options) => check_group_options(options, members.len())?,
        Action::Join(options) => {
            check_group_options(options, members.len())?;
            group.replicas.iter_mut().find(|replica| replica.node == node)
                .ok_or_else(|| refused("Este nó não é uma réplica do grupo. Inclua-o com ADD REPLICA."))?.joined = true;
        }
        Action::Databases { add, names } => {
            check_databases(names, databases)?;
            if !add { return Err(refused("O grupo inclui todos os bancos de usuário do cluster: um banco não pode sair dele.")); }
        }
        Action::Replicas { add: true, replicas } => for replica in replicas { add_replica(&mut group, replica, members)?; },
        Action::Replicas { add: false, replicas } => for replica in replicas {
            let target = group.replicas.iter_mut().find(|known| same(&known.name, &replica.name)).ok_or_else(|| no_replica(&replica.name))?;
            let raft = members.iter().find(|member| member.id == target.node).map(|member| member.raft);
            let endpoint = replica_options(target, &flatten(&replica.options)?)?;
            if endpoint.is_some() && endpoint != raft { return Err(refused("ENDPOINT_URL deve ser o raft_addr do próprio nó: o endereço não muda por este comando.")); }
        },
        Action::RemoveReplicas(names) => for name in names {
            let index = group.replicas.iter().position(|known| same(&known.name, name)).ok_or_else(|| no_replica(name))?;
            if members.iter().any(|member| member.id == group.replicas[index].node) {
                return Err(refused(format!("A réplica '{name}' é um nó ativo do cluster e não pode sair do grupo. Substitua o nó antes.")));
            }
            group.replicas.remove(index);
            for replica in &mut group.replicas {
                replica.routing_list.iter_mut().for_each(|level| level.retain(|known| !same(known, name)));
                replica.routing_list.retain(|level| !level.is_empty());
            }
        },
        Action::AddListener(listener) => {
            if let Some(known) = &group.listener { return Err(refused(format!("O grupo já tem o ouvinte '{}'.", known.name))); }
            group.listener = Some(new_listener(listener, members)?);
        }
        Action::ListenerPort(name, port) => {
            let listener = find_listener(&mut group, name)?;
            listener.port = *port;
            check_listener(listener, members)?;
        }
        Action::ListenerAddIp(name, address) => {
            let listener = find_listener(&mut group, name)?;
            listener.ips.push(parse_address(address)?);
            check_listener(listener, members)?;
        }
        Action::RestartListener(name) => find_listener(&mut group, name)?.restarts += 1,
        Action::RemoveListener(name) => {
            find_listener(&mut group, name)?;
            group.listener = None;
        }
    }
    check_routing(&group)?;
    if current == Some(&group) { return Ok(Plan::Nothing(format!("O grupo '{name}' já está como o comando pede."))); }
    Ok(Plan::Change(Some(group)))
}

fn check_databases(listed: &[String], known: &[String]) -> CasResult<()> {
    match listed.iter().find(|name| !known.iter().any(|known| same(known, name))) {
        Some(name) => Err(error(911, format!("O banco '{name}' não é um banco de usuário deste cluster."))),
        None => Ok(()),
    }
}

/// Opções com o papel no nome, sem repetição.
fn flatten(options: &[OptionValue]) -> CasResult<Vec<(String, &Value)>> {
    let mut flat: Vec<(String, &Value)> = Vec::new();
    for (name, value) in options {
        match value {
            Value::Options(inner) => flat.extend(inner.iter().map(|(option, value)| (format!("{name}.{option}"), value))),
            value => flat.push((name.clone(), value)),
        }
    }
    if let Some((_, (name, _))) = flat.iter().enumerate().find(|(at, (name, _))| flat[..*at].iter().any(|(other, _)| other == name)) {
        return Err(refused(format!("A opção {name} foi informada mais de uma vez.")));
    }
    Ok(flat)
}

fn plain(name: &str, value: &Value) -> CasResult<String> {
    match value {
        Value::Word(text) | Value::Text(text) => Ok(text.clone()),
        Value::Number(number) => Ok(number.to_string()),
        Value::Options(_) | Value::Routes(_) => Err(refused(format!("Valor inválido para {name}."))),
    }
}

/// Só passa o que o cluster já faz; o resto é recusado, em vez de aceito e ignorado.
fn check_group_options(options: &[OptionValue], members: usize) -> CasResult<()> {
    for (name, value) in flatten(options)? {
        let text = plain(&name, value)?.to_ascii_uppercase();
        let holds = match name.as_str() {
            "CLUSTER_TYPE" => text == "EXTERNAL",
            "DB_FAILOVER" => text == "OFF",
            "DTC_SUPPORT" => text == "NONE",
            // A maioria inclui a primária: restam estas confirmações nas secundárias.
            "REQUIRED_SYNCHRONIZED_SECONDARIES_TO_COMMIT" => text == (members / 2).to_string(),
            _ => false,
        };
        if !holds {
            return Err(refused(format!("{name} = {text} não é aceito. Aceitos: CLUSTER_TYPE = EXTERNAL, DB_FAILOVER = OFF, DTC_SUPPORT = NONE e \
                REQUIRED_SYNCHRONIZED_SECONDARIES_TO_COMMIT = {}.", members / 2)));
        }
    }
    Ok(())
}

fn add_replica(group: &mut AvailabilityGroupMeta, replica: &Replica, members: &[Member]) -> CasResult<()> {
    let name = replica.name.as_str();
    if !valid_name(name, 128) { return Err(refused("Nome de réplica inválido.")); }
    if group.replicas.iter().any(|known| same(&known.name, name)) { return Err(error(41106, format!("A réplica '{name}' já existe no grupo."))); }
    let options = flatten(&replica.options)?;
    let mut meta = AvailabilityReplicaMeta { name: name.into(), ..Default::default() };
    let endpoint = replica_options(&mut meta, &options)?.ok_or_else(|| refused(format!("A réplica '{name}' exige ENDPOINT_URL.")))?;
    for required in ["AVAILABILITY_MODE", "FAILOVER_MODE"] {
        if !options.iter().any(|(option, _)| option == required) { return Err(refused(format!("A réplica '{name}' exige {required}."))); }
    }
    meta.node = members.iter().find(|member| member.raft == endpoint).map(|member| member.id)
        .ok_or_else(|| refused(format!("ENDPOINT_URL da réplica '{name}' não é o raft_addr de um nó votante deste cluster.")))?;
    if let Some(known) = group.replica(meta.node) { return Err(error(41106, format!("O nó da réplica '{name}' já está no grupo como '{}'.", known.name))); }
    group.replicas.push(meta);
    Ok(())
}

/// Aplica as opções à réplica e devolve o ENDPOINT_URL, se informado.
fn replica_options(replica: &mut AvailabilityReplicaMeta, options: &[(String, &Value)]) -> CasResult<Option<SocketAddr>> {
    let mut endpoint = None;
    for (name, value) in options {
        if name == "PRIMARY_ROLE.READ_ONLY_ROUTING_LIST" {
            replica.routing_list = match value {
                Value::Routes(levels) => levels.clone(),
                Value::Word(word) if word.eq_ignore_ascii_case("NONE") => Vec::new(),
                _ => return Err(refused("READ_ONLY_ROUTING_LIST exige uma lista de réplicas ou NONE.")),
            };
            continue;
        }
        let text = plain(name, value)?;
        match (name.as_str(), text.to_ascii_uppercase().as_str()) {
            ("ENDPOINT_URL", _) => endpoint = Some(url(&text).and_then(|address| address.parse().ok())
                .ok_or_else(|| refused("ENDPOINT_URL deve ter a forma TCP://IP:porta, com o raft_addr do nó."))?),
            ("AVAILABILITY_MODE", "SYNCHRONOUS_COMMIT") | ("FAILOVER_MODE", "AUTOMATIC" | "EXTERNAL") | ("SEEDING_MODE", "AUTOMATIC") => {}
            ("AVAILABILITY_MODE", "ASYNCHRONOUS_COMMIT") =>
                return Err(refused("ASYNCHRONOUS_COMMIT não é aceito: todo nó do cluster é votante e confirma por maioria. Use SYNCHRONOUS_COMMIT.")),
            ("FAILOVER_MODE", "MANUAL") => return Err(refused(
                "FAILOVER_MODE = MANUAL não é aceito: com a primária fora, a maioria elege outro nó sozinha. Use AUTOMATIC; o comando FAILOVER continua disponível.")),
            ("SECONDARY_ROLE.ALLOW_CONNECTIONS", "NO") => replica.secondary = SecondaryAccess::No,
            ("SECONDARY_ROLE.ALLOW_CONNECTIONS", "READ_ONLY") => replica.secondary = SecondaryAccess::ReadOnly,
            ("SECONDARY_ROLE.ALLOW_CONNECTIONS", "ALL") => replica.secondary = SecondaryAccess::All,
            ("PRIMARY_ROLE.ALLOW_CONNECTIONS", "READ_WRITE") => replica.primary_read_write = true,
            ("PRIMARY_ROLE.ALLOW_CONNECTIONS", "ALL") => replica.primary_read_write = false,
            ("SECONDARY_ROLE.READ_ONLY_ROUTING_URL", "NONE") => replica.routing_url = None,
            ("SECONDARY_ROLE.READ_ONLY_ROUTING_URL", _) => {
                route(&text).ok_or_else(|| refused("READ_ONLY_ROUTING_URL deve ter a forma TCP://nome:porta."))?;
                replica.routing_url = Some(text);
            }
            _ => return Err(refused(format!("{name} = {text} não é aceito em uma réplica do casSQL."))),
        }
    }
    Ok(endpoint)
}

fn url(text: &str) -> Option<&str> { text.get(..6).filter(|scheme| scheme.eq_ignore_ascii_case("TCP://")).map(|_| &text[6..]) }

/// Nome e porta de um READ_ONLY_ROUTING_URL. O protocolo só leva nome DNS ou IPv4.
fn route(text: &str) -> Option<(String, u16)> {
    let (host, port) = url(text)?.rsplit_once(':')?;
    let valid = host.len() <= 253 && host.split('.').all(|label| !label.is_empty() && label.len() <= 63 && !label.starts_with('-') && !label.ends_with('-')
        && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'));
    Some((host.to_owned(), port.parse().ok().filter(|port| valid && *port != 0)?))
}

fn check_routing(group: &AvailabilityGroupMeta) -> CasResult<()> {
    for name in group.replicas.iter().flat_map(|replica| replica.routing_list.iter().flatten()) {
        let target = group.named(name).ok_or_else(|| no_replica(name))?;
        if target.routing_url.is_none() { return Err(refused(format!("A réplica '{name}' está numa lista de roteamento, mas não tem READ_ONLY_ROUTING_URL."))); }
    }
    Ok(())
}

fn parse_address((ip, mask): &Address) -> CasResult<(IpAddr, Option<Ipv4Addr>)> {
    let address: IpAddr = ip.parse().map_err(|_| refused(format!("Endereço IP inválido no ouvinte: {ip}.")))?;
    let mask = mask.as_deref().map(|mask| mask.parse::<Ipv4Addr>().ok()
        .filter(|mask| address.is_ipv4() && u32::from(*mask).leading_ones() + u32::from(*mask).trailing_zeros() == 32)
        .ok_or_else(|| refused(format!("Máscara de rede inválida no ouvinte: {mask}.")))).transpose()?;
    Ok((address, mask))
}

fn new_listener(listener: &Listener, members: &[Member]) -> CasResult<AvailabilityListenerMeta> {
    if !valid_name(&listener.name, 63) { return Err(refused("Nome de ouvinte inválido.")); }
    if listener.dhcp { return Err(refused("O ouvinte não aceita DHCP: informe WITH IP.")); }
    let ips = listener.addresses.iter().map(parse_address).collect::<CasResult<_>>()?;
    let meta = AvailabilityListenerMeta { id: Uuid::new_v4(), name: listener.name.clone(), ips, port: listener.port.unwrap_or(DEFAULT_PORT), restarts: 0 };
    check_listener(&meta, members)?;
    Ok(meta)
}

fn check_listener(listener: &AvailabilityListenerMeta, members: &[Member]) -> CasResult<()> {
    for (at, (ip, _)) in listener.ips.iter().enumerate() {
        if ip.is_unspecified() || ip.is_multicast() || *ip == IpAddr::V4(Ipv4Addr::BROADCAST) {
            return Err(refused(format!("O ouvinte exige um endereço concreto, e não {ip}.")));
        }
        if listener.ips[..at].iter().any(|(other, _)| other == ip) { return Err(refused(format!("Endereço repetido no ouvinte: {ip}."))); }
        // A porta seguinte à TDS é a de leitura do nó.
        let taken = |member: &Member| member.raft == SocketAddr::new(*ip, listener.port)
            || member.tds.is_some_and(|tds| tds.ip() == *ip && (tds.port() == listener.port || tds.port().checked_add(1) == Some(listener.port)));
        if members.iter().any(taken) { return Err(error(19476, format!("{ip}:{} já é um endereço de nó do cluster; use outra porta para o ouvinte.", listener.port))); }
        // O ouvinte só repassa bytes: quem exige TLS fora do loopback é o endereço TDS do nó.
        if !ip.to_canonical().is_loopback() && members.iter().any(|member| member.tds.is_some_and(|tds| tds.ip().to_canonical().is_loopback())) {
            return Err(refused("Um ouvinte fora do loopback exige tds_addr dos nós também fora do loopback, com TLS."));
        }
    }
    Ok(())
}

fn find_listener<'a>(group: &'a mut AvailabilityGroupMeta, name: &str) -> CasResult<&'a mut AvailabilityListenerMeta> {
    group.listener.as_mut().filter(|listener| same(&listener.name, name))
        .ok_or_else(|| error(15151, format!("O ouvinte '{name}' não existe no grupo de disponibilidade.")))
}

/// Quem pode usar os bancos de usuário neste nó, conforme o papel atual dele. Nó que entrou no cluster e ainda não está no grupo
/// fica com o padrão de secundária, que recusa; eleito, ele atende, porque recusar ali pararia os bancos.
fn refused_access(group: &AvailabilityGroupMeta, node: u64, primary: bool, read_intent: bool) -> Option<(i32, String)> {
    let replica = group.replica(node);
    let name = &group.name;
    if primary {
        // A primária só atende leitura declarada se estiver na própria lista de rotas.
        let listed = replica.is_some_and(|replica| !replica.primary_read_write
            && replica.routing_list.iter().flatten().any(|listed| same(listed, &replica.name)));
        return (read_intent && !listed).then(|| (979,
            format!("Não há réplica de leitura disponível no grupo '{name}', e a primária não aceita ApplicationIntent=ReadOnly.")));
    }
    match replica.map_or(SecondaryAccess::No, |replica| replica.secondary) {
        SecondaryAccess::All => None,
        SecondaryAccess::ReadOnly if read_intent => None,
        SecondaryAccess::ReadOnly => Some((978, format!("Esta secundária do grupo '{name}' só aceita ApplicationIntent=ReadOnly nos bancos de usuário."))),
        SecondaryAccess::No => Some((976, format!("Esta secundária do grupo '{name}' não aceita leitura nos bancos de usuário."))),
    }
}

/// Fora do runtime assíncrono: usa a trava do catálogo.
pub(super) fn refusal(engine: &Engine, node: &ClusterNode, read_intent: bool) -> CasResult<Option<(i32, String)>> {
    let catalog = engine.catalog.lock().map_err(|_| unclean())?;
    Ok(catalog.availability_group().and_then(|group| refused_access(group, node.node_id(), node.is_leader(), read_intent)))
}

/// Primeiro nível da lista da primária com réplica pronta, em rodízio dentro dele. `None`: a conexão fica na primária.
fn read_target(group: &AvailabilityGroupMeta, primary: u64, connected: impl Fn(u64) -> bool, turn: usize) -> Option<(String, u16)> {
    let ready = group.replica(primary)?.routing_list.iter().find_map(|level| {
        let ready: Vec<_> = level.iter().filter_map(|name| group.named(name)).filter(|replica| replica.node == primary && !replica.primary_read_write
            || replica.node != primary && replica.joined && replica.secondary != SecondaryAccess::No && replica.routing_url.is_some() && connected(replica.node)).collect();
        (!ready.is_empty()).then_some(ready)
    })?;
    let chosen = ready[turn % ready.len()];
    if chosen.node == primary { return None; }
    route(chosen.routing_url.as_deref()?)
}

/// Endereços do ouvinte gravado, com a contagem de reinícios: mudar qualquer um dos dois reabre só aquele endereço.
fn listener_addresses(machine: &Machine) -> CasResult<HashSet<(SocketAddr, u64)>> {
    let engine = machine.engine()?;
    let catalog = engine.catalog.lock().map_err(|_| unclean())?;
    Ok(catalog.availability_group().and_then(|group| group.listener.as_ref()).into_iter()
        .flat_map(|listener| listener.ips.iter().map(|(ip, _)| (SocketAddr::new(*ip, listener.port), listener.restarts))).collect())
}

/// Mantém aberto neste nó o ouvinte do grupo, que segue a primária. Só abre IP já atribuído à máquina; quem cria IP e DNS é a rede.
pub(super) async fn serve_listener(machine: Arc<Machine>, targets: Arc<dyn GatewayTargets>, max_connections: usize, mut stop: watch::Receiver<bool>) -> CasResult<()> {
    let mut open: HashMap<(SocketAddr, u64), watch::Sender<bool>> = HashMap::new();
    let mut reported = HashSet::new();
    let mut gateways = JoinSet::new();
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = async { let _ = stop.wait_for(|stop| *stop).await; } => break,
            _ = interval.tick() => {},
        }
        while gateways.try_join_next().is_some() {}
        let source = machine.clone();
        let Ok(Ok(wanted)) = tokio::task::spawn_blocking(move || listener_addresses(&source)).await else { continue; };
        open.retain(|key, stop| wanted.contains(key) || { stop.send_replace(true); false });
        reported.retain(|key| wanted.contains(key));
        for key in wanted {
            if open.contains_key(&key) { continue; }
            match Gateway::bind(&key.0.to_string(), GatewayKind::ReadWrite, targets.clone(), max_connections).await {
                Ok((gateway, address)) => {
                    let (sender, receiver) = watch::channel(false);
                    gateways.spawn(gateway.run_until_shutdown(receiver));
                    open.insert(key, sender);
                    reported.remove(&key);
                    tracing::info!(%address, "Ouvinte do grupo de disponibilidade aberto");
                }
                // Tenta de novo a cada volta: o IP pode chegar depois, e a porta pode estar fechando.
                Err(error) if reported.insert(key) => tracing::warn!(address = %key.0, %error, "Ouvinte do grupo de disponibilidade não abriu neste nó"),
                Err(_) => {}
            }
        }
    }
    for stop in open.values() { stop.send_replace(true); }
    while gateways.join_next().await.is_some() {}
    Ok(())
}

impl Machine {
    /// Na posição do log: permissão e estado são conferidos de novo, com o mesmo resultado em todos os nós.
    pub(super) fn apply_group_change(&self, engine: &Engine, change: &GroupChange) -> CasResult<()> {
        if !self.authorize_replacement(&ReplacementOperator { login: change.login.clone(), principal_id: change.principal_id }) { return Err(forbidden()); }
        let mut catalog = engine.catalog.lock().map_err(|_| unclean())?;
        if catalog.availability_group() != change.expected.as_ref() {
            return Err(error(41190, "O grupo de disponibilidade foi alterado por outro comando ao mesmo tempo; confira e repita."));
        }
        catalog.set_availability_group(change.next.clone())
    }
}

impl Backend {
    /// Só a primária redireciona. O destino confere de novo o login e o acesso ao banco.
    pub(super) async fn group_read_target(&self, database: &str) -> CasResult<ReadRoute> {
        static TURN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        if !self.node.is_leader() { return Ok(ReadRoute::Unmanaged); }
        let database = database.to_owned();
        let group = self.read_on_machine(move |machine| {
            let engine = machine.engine()?;
            let catalog = engine.catalog.lock().map_err(|_| unclean())?;
            Ok(catalog.availability_group().filter(|_| catalog.get_database(&database).is_some_and(|database| database.database_id > 4)).cloned())
        }).await?;
        let Some(group) = group else { return Ok(ReadRoute::Unmanaged); };
        let turn = TURN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(read_target(&group, self.node.node_id(), |id| self.node.can_lead(id), turn)
            .map_or(ReadRoute::Here, |(server, port)| ReadRoute::To(ClusterRoutingTarget { server, port })))
    }

    fn group_members(&self) -> Vec<Member> {
        let tds: HashMap<u64, SocketAddr> = self.machine.ha_status_source.get().and_then(|source| source()).into_iter().flat_map(|status| status.replicas)
            .filter_map(|replica| Some((replica.id, replica.server_name?.parse().ok()?))).collect();
        self.node.status().members.into_iter().filter(|member| member.voter)
            .filter_map(|member| Some(Member { id: member.id, raft: member.raft_addr.parse().ok()?, tds: tds.get(&member.id).copied() })).collect()
    }

    pub(super) async fn availability_group(&self, session: &SessionState, name: String, action: Action) -> CasResult<ExecResult> {
        // Vale também na porta de leitura: numa secundária, só ela aceita as consultas de que o casStudio precisa para conectar.
        if self.sharding.is_some() { return Err(unsupported()); }
        if !self.node.sql_v4_enabled() {
            return Err(refused(format!("Grupos de disponibilidade exigem {} após atualizar os nós e fazer backup.", cassql_cluster::ENABLE_SQL_V4_COMMAND)));
        }
        if session.current_txn.is_some() { return Err(refused("Comandos de grupo de disponibilidade não podem rodar dentro de uma transação.")); }
        if action == Action::ForcedFailover { return Err(forced()); }
        let epoch = self.node.leader_epoch();
        if epoch.is_none() && !matches!(action, Action::Join(_) | Action::Failover) { return Err(not_leader()); }
        self.node.require_sql_v4_image()?;
        self.node.authorize_read(PROPOSE_TIMEOUT).await?;
        let operator = ReplacementOperator { login: session.login_name.clone(), principal_id: authenticated_id(session)? };
        if self.machine.engine()?.auth.has_exec_context(session.session_id) || !self.machine.authorize_replacement(&operator) { return Err(forbidden()); }
        let message = match epoch {
            Some(epoch) => self.change_group(epoch, operator, &name, &action, self.node.node_id()).await?,
            None => {
                if let Action::Join(options) = &action { check_group_options(options, self.group_members().len())?; }
                self.ask_primary(operator, name, action == Action::Failover).await?
            }
        };
        Ok(ExecResult { info_messages: vec![message], ..Default::default() })
    }

    /// Pede ao líder e, no failover, só confirma quando este nó prova que é a nova primária, com quórum e o log aplicado.
    async fn ask_primary(&self, operator: ReplacementOperator, group: String, failover: bool) -> CasResult<String> {
        if !valid_name(&group, 128) { return Err(missing(&group)); }
        let term = self.node.status().term;
        let request = PeerRequest { login: operator.login, principal_id: operator.principal_id, group, failover };
        let reply = self.node.request_leader(&serde_json::to_vec(&request)?, PEER_WAIT).await?
            .and_then(|bytes| serde_json::from_slice::<PeerReply>(&bytes).ok());
        let message = match reply {
            Some(Err((number, message))) if !failover || number != 41131 => return Err(error(number, message)),
            Some(Ok(message)) if !failover => return Ok(message),
            None if !failover => return Err(error(976, "A primária não respondeu ao JOIN; repita o comando.")),
            Some(Ok(message)) => message,
            _ => "Esta réplica assumiu como primária.".into(),
        };
        let deadline = tokio::time::Instant::now() + PROPOSE_TIMEOUT;
        while tokio::time::Instant::now() < deadline {
            if self.node.leader_epoch().is_some_and(|epoch| epoch.term > term) && self.node.authorize_read(Duration::from_secs(1)).await.is_ok()
                && self.node.is_leader() { return Ok(message); }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        Err(unconfirmed())
    }

    /// Passa a atender os pedidos das secundárias. Retém só referências fracas: o encerramento precisa ser o último dono do nó.
    pub(super) fn serve_group_requests(&self) {
        let (node, machine) = (Arc::downgrade(&self.node), Arc::downgrade(&self.machine));
        self.node.set_peer_handler(Box::new(move |from, frame| {
            let owner = node.upgrade().zip(machine.upgrade());
            Box::pin(async move {
                let Some((node, machine)) = owner else { return Vec::new(); };
                let backend = Backend { node, machine, routing: None, sharding: None };
                // Destacado: o prazo da conexão entre os nós não pode soltar a barreira no meio da troca de primária.
                let reply: PeerReply = leader::await_detached(async move { backend.answer_secondary(from, &frame).await }).await.map_err(|error| {
                    let (number, _, _, message) = cassql_exec::classify_error(&error);
                    (number, message)
                });
                serde_json::to_vec(&reply).unwrap_or_default()
            })
        }));
    }

    async fn answer_secondary(&self, from: u64, frame: &[u8]) -> CasResult<String> {
        let request: PeerRequest = serde_json::from_slice(frame).map_err(|_| unsupported())?;
        // O encerramento espera este pedido, e um pedido novo não começa depois dele.
        let _admission = self.machine.tds_admission.clone().try_read_owned().map_err(|_| not_leader())?;
        if !self.node.sql_v4_enabled() { return Err(unsupported()); }
        let epoch = self.node.leader_epoch().ok_or_else(not_leader)?;
        self.node.require_sql_v4_image()?;
        self.node.authorize_read(PROPOSE_TIMEOUT).await?;
        let operator = ReplacementOperator { login: request.login, principal_id: request.principal_id };
        if !self.machine.authorize_replacement(&operator) { return Err(forbidden()); }
        if !self.node.can_lead(from) { return Err(error(41142, "A réplica não está sincronizada com a primária; nada mudou.")); }
        if !request.failover { return self.change_group(epoch, operator, &request.group, &Action::Join(Vec::new()), from).await; }
        let replica = {
            let engine = self.machine.engine()?;
            let catalog = engine.catalog.lock().map_err(|_| unclean())?;
            let group = catalog.availability_group().filter(|group| same(&group.name, &request.group)).ok_or_else(|| missing(&request.group))?;
            group.replica(from).filter(|replica| replica.joined).cloned()
        }.ok_or_else(|| error(41142, "A réplica ainda não aderiu ao grupo. Execute ALTER AVAILABILITY GROUP ... JOIN nela antes do failover."))?;
        tracing::info!(principal = operator.principal_id, group = %request.group, target = from, term = epoch.term, "Failover manual solicitado");
        self.failover_v4(from, epoch).await?;
        tracing::info!(target = from, term = epoch.term, "Failover manual concluído");
        Ok(format!("A réplica '{}' assumiu como primária.", replica.name))
    }

    /// `node` é o nó que pediu: só o JOIN depende dele.
    async fn change_group(&self, epoch: LeaderEpoch, operator: ReplacementOperator, name: &str, action: &Action, node: u64) -> CasResult<String> {
        if self.node.leader_epoch() != Some(epoch) { return Err(not_leader()); }
        let engine = self.machine.engine()?;
        let members = self.group_members();
        let (expected, planned) = {
            let catalog = engine.catalog.lock().map_err(|_| unclean())?;
            let databases: Vec<_> = catalog.list_databases().into_iter().filter(|database| database.database_id > 4).map(|database| database.name.clone()).collect();
            let current = catalog.availability_group().cloned();
            let planned = plan(current.as_ref(), name, action, &members, &databases, node)?;
            (current, planned)
        };
        let next = match planned {
            Plan::Nothing(message) => return Ok(message),
            Plan::Change(next) => next,
        };
        tracing::info!(principal = operator.principal_id, group = %name, term = epoch.term, "Alteração do grupo de disponibilidade enviada ao log");
        let change = GroupChange { login: operator.login, principal_id: operator.principal_id, expected, next };
        self.propose_effect(epoch, self.node.sql_policy_index(), Vec::new(), Effects { availability: Some(change), ..Default::default() }).await?;
        Ok("Grupo de disponibilidade atualizado.".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYNC: &str = ", AVAILABILITY_MODE = SYNCHRONOUS_COMMIT";

    fn run(current: Option<&AvailabilityGroupMeta>, sql: &str, count: u16) -> CasResult<Plan> {
        let members: Vec<_> = (1..=count).map(|id| Member { id: id.into(), raft: SocketAddr::from(([127, 0, 0, 1], 5000 + id)),
            tds: Some(SocketAddr::from(([127, 0, 0, 1], 6000 + id * 10))) }).collect();
        let (name, action) = command(sql).unwrap_or_else(|| panic!("{sql}"));
        plan(current, &name, &action, &members, &["loja".into(), "rh".into()], 1)
    }

    fn next(current: Option<&AvailabilityGroupMeta>, sql: &str) -> Option<AvailabilityGroupMeta> {
        match run(current, sql, 3) { Ok(Plan::Change(next)) => next, other => panic!("{sql}: {other:?}") }
    }

    fn number(current: Option<&AvailabilityGroupMeta>, sql: &str, count: u16) -> i32 {
        match run(current, sql, count) { Err(CasError::Sql { number, .. }) => number, other => panic!("{sql}: {other:?}") }
    }

    fn create(options: [&str; 3]) -> String {
        let replicas: Vec<_> = (1..=3).zip(options)
            .map(|(id, extra)| format!("N'no{id}' WITH (ENDPOINT_URL = N'TCP://127.0.0.1:{}', FAILOVER_MODE = AUTOMATIC{extra})", 5000 + id)).collect();
        format!("CREATE AVAILABILITY GROUP ag FOR DATABASE loja, rh REPLICA ON {}", replicas.join(", "))
    }

    #[test]
    fn grupo_exige_o_que_o_cluster_garante_e_recusa_o_resto() {
        let base = create([SYNC; 3]);
        let group = next(None, &base).unwrap();
        assert_eq!(group.replicas.iter().map(|replica| (replica.node, replica.joined)).collect::<Vec<_>>(), [(1, true), (2, false), (3, false)]);
        assert_eq!([number(None, &base, 2), number(None, &base, 4), number(Some(&group), &base, 3)], [40510, 40510, 41042]);
        assert_eq!(number(Some(&group), &base.replace("GROUP ag", "GROUP outro"), 3), 40510, "um grupo por cluster");
        assert_eq!(number(None, &base.replace("loja, rh", "loja"), 3), 40510, "faltou banco");
        assert_eq!(number(None, &base.replace("loja, rh", "loja, rh, master"), 3), 911);
        for extra in [", AVAILABILITY_MODE = ASYNCHRONOUS_COMMIT".to_owned(), String::new(), format!("{SYNC}, SESSION_TIMEOUT = 10"),
            format!("{SYNC}, SEEDING_MODE = MANUAL"), format!("{SYNC}{SYNC}")] {
            assert_eq!(number(None, &create([&extra, SYNC, SYNC]), 3), 40510, "{extra}");
        }
        assert_eq!(number(None, &base.replace("AUTOMATIC", "MANUAL"), 3), 40510);
        assert_eq!(number(None, &base.replace(":5003", ":5999"), 3), 40510);
        for (option, accepted) in [("CLUSTER_TYPE = EXTERNAL", true), ("CLUSTER_TYPE = WSFC", false), ("DB_FAILOVER = ON", false), ("HEALTH_CHECK_TIMEOUT = 30000", false),
            ("REQUIRED_SYNCHRONIZED_SECONDARIES_TO_COMMIT = 1", true), ("REQUIRED_SYNCHRONIZED_SECONDARIES_TO_COMMIT = 0", false)] {
            assert_eq!(run(None, &base.replace("GROUP ag", &format!("GROUP ag WITH ({option})")), 3).is_ok(), accepted, "{option}");
        }
        for (action, code) in [("FAILOVER", 41122), ("REMOVE DATABASE loja", 40510), ("ADD DATABASE nada", 911), ("REMOVE REPLICA ON N'no2'", 40510),
            ("REMOVE REPLICA ON N'no9'", 15151), ("RESTART LISTENER N'x'", 15151), ("FORCE_FAILOVER_ALLOW_DATA_LOSS", 40510), ("OFFLINE", 40510)] {
            assert_eq!(number(Some(&group), &format!("ALTER AVAILABILITY GROUP ag {action}"), 3), code, "{action}");
        }
        assert_eq!(number(Some(&group), "DROP AVAILABILITY GROUP outro", 3), 15151);
        assert!(matches!(run(Some(&group), "ALTER AVAILABILITY GROUP ag JOIN", 3), Ok(Plan::Nothing(_))));
        assert_eq!(next(Some(&group), "DROP AVAILABILITY GROUP AG"), None);
        assert!(command("SELECT name FROM sys.availability_groups").is_none() && command("DROP AVAILABILITY GROUP ag; SELECT 1").is_none());
    }

    #[test]
    fn ouvinte_nao_disputa_endereco_de_no_e_rota_exige_url() {
        let group = next(None, &create([SYNC; 3])).unwrap();
        let add = |spec: &str| format!("ALTER AVAILABILITY GROUP ag ADD LISTENER N'l' ({spec})");
        for (spec, code) in [("WITH IP ((N'127.0.0.1', N'255.0.0.0')), PORT = 6010", 19476), ("WITH IP ((N'127.0.0.1')), PORT = 6011", 19476),
            ("WITH IP ((N'127.0.0.1')), PORT = 5002", 19476), ("WITH DHCP", 40510), ("WITH IP ((N'0.0.0.0')), PORT = 7000", 40510),
            ("WITH IP ((N'10.0.0.1')), PORT = 7000", 40510), ("WITH IP ((N'127.0.0.1', N'255.0.255.0')), PORT = 7000", 40510),
            ("WITH IP ((N'127.0.0.1'), (N'127.0.0.1')), PORT = 7000", 40510)] {
            assert_eq!(number(Some(&group), &add(spec), 3), code, "{spec}");
        }
        let with = next(Some(&group), &add("WITH IP ((N'127.0.0.1', N'255.0.0.0'), (N'127.0.0.2')), PORT = 7000")).unwrap();
        assert_eq!(number(Some(&with), &add("WITH IP ((N'127.0.0.3')), PORT = 7001"), 3), 40510, "um ouvinte por grupo");
        let moved = next(Some(&with), "ALTER AVAILABILITY GROUP ag MODIFY LISTENER N'L' (PORT = 7001)").unwrap();
        let again = next(Some(&moved), "ALTER AVAILABILITY GROUP ag RESTART LISTENER N'l'").unwrap().listener.unwrap();
        assert_eq!((again.port, again.restarts, again.ips.len(), again.id), (7001, 1, 2, with.listener.as_ref().unwrap().id));
        assert_eq!(next(Some(&with), "ALTER AVAILABILITY GROUP ag REMOVE LISTENER N'l'").unwrap().listener, None);
        let routed = next(Some(&group), "ALTER AVAILABILITY GROUP ag MODIFY REPLICA ON N'no2' WITH (SECONDARY_ROLE (ALLOW_CONNECTIONS = READ_ONLY, \
            READ_ONLY_ROUTING_URL = N'TCP://no2:1434'))").unwrap();
        let list = "ALTER AVAILABILITY GROUP ag MODIFY REPLICA ON N'no1' WITH (PRIMARY_ROLE (READ_ONLY_ROUTING_LIST = (N'no2')))";
        assert_eq!(number(Some(&group), list, 3), 40510, "destino sem URL");
        assert_eq!(number(Some(&routed), &list.replace("(N'no2')", "(N'no9')"), 3), 15151);
        assert_eq!(next(Some(&routed), list).unwrap().replicas[0].routing_list, [["no2"]]);
    }

    #[test]
    fn leitura_segue_a_lista_da_primaria_e_o_papel_do_no() {
        let role = |url: u16, access: &str, list: &str| format!("{SYNC}, SECONDARY_ROLE (ALLOW_CONNECTIONS = {access}, READ_ONLY_ROUTING_URL = N'TCP://localhost:{url}'), \
            PRIMARY_ROLE (READ_ONLY_ROUTING_LIST = {list})");
        let sql = create([&role(1, "READ_ONLY", "((N'no2', N'no3'), N'no1')"), &role(2, "NO", "(N'no3')"), &role(3, "ALL", "NONE")]);
        let mut group = next(None, &sql).unwrap();
        let port = |group: &AvailabilityGroupMeta, primary, down: u64, turn| read_target(group, primary, |id| id != down, turn).map(|(_, port)| port);
        assert_eq!(port(&group, 1, 0, 0), None, "sem JOIN, a leitura fica na primária, que está na lista");
        for replica in &mut group.replicas { replica.joined = true; }
        assert_eq!([port(&group, 1, 0, 0), port(&group, 1, 0, 1), port(&group, 1, 3, 0)], [Some(3), Some(3), None], "no2 não aceita leitura");
        group.replicas[1].secondary = SecondaryAccess::ReadOnly;
        assert_eq!([port(&group, 1, 0, 0), port(&group, 1, 0, 1), port(&group, 3, 0, 0)], [Some(2), Some(3), None]);
        let mut exclusive = group.clone();
        exclusive.replicas[0].routing_list = vec![vec!["no1".into()], vec!["no2".into()]];
        assert_eq!(port(&exclusive, 1, 0, 0), None);
        exclusive.replicas[0].primary_read_write = true;
        assert_eq!(port(&exclusive, 1, 0, 0), Some(2), "a primária READ_WRITE recusaria a leitura");
        let code = |node, primary, intent| refused_access(&group, node, primary, intent).map_or(0, |(number, _)| number);
        assert_eq!([code(1, true, false), code(1, true, true), code(2, true, true), code(3, true, true)], [0, 0, 979, 979]);
        assert_eq!([code(2, false, true), code(2, false, false), code(3, false, false), code(9, false, false)], [0, 978, 0, 976]);
        assert_eq!([code(9, true, false), code(9, true, true)], [0, 979], "fora do grupo, só a primária atende");
        group.replicas[1].secondary = SecondaryAccess::No;
        assert_eq!(refused_access(&group, 2, false, true).unwrap().0, 976);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ouvinte_abre_repassa_e_fecha_conforme_o_catalogo() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};
        struct Fixed(String);
        impl GatewayTargets for Fixed {
            fn rw_target(&self) -> Option<String> { Some(self.0.clone()) }
            fn ro_targets(&self) -> Vec<String> { Vec::new() }
        }
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = Arc::new(Fixed(backend.local_addr().unwrap().to_string()));
        let echo = tokio::spawn(async move { while let Ok((mut stream, _)) = backend.accept().await { let _ = stream.write_u8(7).await; } });
        let (nodes, _listeners) = crate::cluster::cluster_resources_tests::Group::new();
        let machine = nodes.machine(0);
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut group = next(None, &create([SYNC; 3])).unwrap();
        // O segundo IP é de documentação: não existe nesta máquina e não pode impedir o primeiro.
        group.listener = Some(AvailabilityListenerMeta { id: Uuid::new_v4(), name: "l".into(), port, restarts: 0,
            ips: vec![("127.0.0.1".parse().unwrap(), None), ("192.0.2.1".parse().unwrap(), None)] });
        let store = |group: Option<AvailabilityGroupMeta>| machine.engine().unwrap().catalog.lock().unwrap().set_availability_group(group).unwrap();
        store(Some(group.clone()));
        let (stop, stopped) = watch::channel(false);
        let serving = tokio::spawn(serve_listener(machine.clone(), target, 4, stopped));
        let reached = || async { match TcpStream::connect(("127.0.0.1", port)).await { Ok(mut stream) => stream.read_u8().await.ok() == Some(7), Err(_) => false } };
        let wait = |expected: bool| async move {
            tokio::time::timeout(Duration::from_secs(15), async { while reached().await != expected { tokio::time::sleep(Duration::from_millis(50)).await; } }).await.unwrap();
        };
        wait(true).await;
        group.listener.as_mut().unwrap().restarts += 1;
        store(Some(group));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        wait(true).await;
        store(None);
        wait(false).await;
        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(10), serving).await.unwrap().unwrap().unwrap();
        echo.abort();
    }
}
