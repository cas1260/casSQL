use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use cassql_catalog::CatalogManager;
use cassql_exec::Engine;
use cassql_net::{TdsServer, TdsServerConfig};
use cassql_tds::{
    encode_all_headers, encode_login7, encode_password, encode_prelogin_response_full,
    encode_rpc_request, parse_prelogin, read_packet_async, write_packet_async, AllHeaders,
    EncryptionMode, Login7Request, Packet, PacketType, PreLoginRequest, PreLoginVersion, RpcParam,
    RpcProc, RpcRequest, SpecialProcId, DONE_COUNT, DONE_ERROR, DONE_FINAL, DONE_MORE, ENVCHANGE_DATABASE, ENVCHANGE_PACKET_SIZE,
    ENVCHANGE_SQL_COLLATION, PARAM_STATUS_BY_REF, TDS_7_4, TOKEN_COLMETADATA, TOKEN_DONE,
    TOKEN_DONEINPROC, TOKEN_DONEPROC, TOKEN_ENVCHANGE, TOKEN_ERROR, TOKEN_INFO, TOKEN_LOGINACK,
    TOKEN_RETURNSTATUS, TOKEN_RETURNVALUE, TOKEN_ROW, TYPE_BIGVARBIN, TYPE_BIGVARCHAR, TYPE_BITN,
    TYPE_DATE, TYPE_DATETIME2, TYPE_DATETIMEOFFSET, TYPE_DATETIMN, TYPE_DECIMALN, TYPE_FLTN,
    TYPE_GUID, TYPE_INTN, TYPE_MONEYN, TYPE_NUMERICN, TYPE_NVARCHAR, TYPE_TIME,
};
use cassql_types::{SqlType, SqlValue};
use cassql_wal::{WalManager, WalRecordType};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::task::JoinHandle;

// ============================================================================
// Real E2E Test Harness (Temp Data Dir + Real Engine + Real TCP TdsServer)
// ============================================================================

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "cassql_e2e_{}_{}",
            tag,
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> PathBuf {
        self.path.clone()
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct LiveServer {
    engine: Arc<Engine>,
    addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    handle: JoinHandle<cassql_core::CasResult<()>>,
}

impl LiveServer {
    async fn start(data_dir: PathBuf, sa_password: Option<&str>) -> Self {
        let engine = Arc::new(Engine::open(data_dir).expect("Engine::open failed"));
        if let Some(pw) = sa_password {
            engine
                .auth
                .alter_login_password("sa", pw)
                .expect("set sa password");
        }
        let cfg = TdsServerConfig {
            listen_addr: "127.0.0.1".to_string(),
            port: 0,
            max_connections: 64,
            tls_cert_path: None,
            tls_key_path: None,
            require_auth: true,
            ..TdsServerConfig::default()
        };
        let (server, addr) = TdsServer::bind(engine.clone(), cfg)
            .await
            .expect("TdsServer::bind failed");
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = tokio::spawn(async move { server.run_until_shutdown(shutdown_rx).await });
        Self {
            engine,
            addr,
            shutdown_tx,
            handle,
        }
    }

    async fn shutdown_clean(self) {
        let _ = self.shutdown_tx.send(true);
        self.handle
            .await
            .expect("server task panicked")
            .expect("server returned error");
        // Flush storage checkpoint & WAL identically to cassql-server::main
        {
            let mut cat = self.engine.catalog.lock().expect("catalog lock");
            cat.storage().checkpoint().expect("storage checkpoint");
        }
        {
            let mut wal = self.engine.wal.lock().expect("wal lock");
            let _ = wal.append(0, WalRecordType::Checkpoint);
            wal.flush().expect("wal flush");
        }
        drop(self.engine);
    }
}

// ============================================================================
// Typed MS-TDS Wire Decoder (No Mocks — Decodes Real Wire Bytes Over TCP)
// ============================================================================

#[derive(Debug, Clone)]
struct ColMetaEntry {
    name: String,
    type_id: u8,
    max_len: u16,
    scale: u8,
}

#[derive(Debug, Clone)]
struct TdsResultSet {
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
}

#[derive(Debug, Clone)]
struct TdsErrorInfo {
    number: i32,
    message: String,
}

#[derive(Debug, Clone)]
struct TdsEnvChange {
    env_type: u8,
    new_val_len: u8,
    descriptor: Option<[u8; 8]>,
}

#[derive(Debug, Clone)]
struct TdsReturnValue {
    name: String,
    value: String,
}

#[derive(Debug, Clone)]
struct TdsDone {
    token: u8,
    status: u16,
    rowcount: u64,
}

#[derive(Debug, Default)]
struct TdsResponse {
    env_changes: Vec<TdsEnvChange>,
    login_ack: bool,
    fedauth_ack: bool,
    errors: Vec<TdsErrorInfo>,
    infos: Vec<TdsErrorInfo>,
    result_sets: Vec<TdsResultSet>,
    return_status: Option<i32>,
    return_values: Vec<TdsReturnValue>,
    dones: Vec<TdsDone>,
}

impl TdsResponse {
    fn assert_no_errors(&self, context: &str) {
        assert!(
            self.errors.is_empty(),
            "unexpected SQL error(s) in {}: {:?}",
            context,
            self.errors
        );
    }

    fn last_rows(&self) -> &[Vec<String>] {
        self.result_sets
            .last()
            .map(|rs| rs.rows.as_slice())
            .unwrap_or(&[])
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{:02x}", b);
    }
    s
}

fn decode_utf16le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
    String::from_utf16_lossy(&units)
}

fn read_plp_bytes(data: &[u8], pos: &mut usize) -> Option<Vec<u8>> {
    let total_len = u64::from_le_bytes(data[*pos..*pos + 8].try_into().unwrap());
    *pos += 8;
    if total_len == 0xFFFF_FFFF_FFFF_FFFF {
        return None;
    }
    let mut out = Vec::new();
    loop {
        let chunk_len = u32::from_le_bytes(data[*pos..*pos + 4].try_into().unwrap()) as usize;
        *pos += 4;
        if chunk_len == 0 {
            break;
        }
        out.extend_from_slice(&data[*pos..*pos + chunk_len]);
        *pos += chunk_len;
    }
    Some(out)
}

fn decode_cell(data: &[u8], pos: &mut usize, col: &ColMetaEntry) -> String {
    match col.type_id {
        TYPE_INTN => {
            let len = data[*pos] as usize;
            *pos += 1;
            let val = match len {
                0 => "NULL".to_string(),
                1 => data[*pos].to_string(),
                2 => i16::from_le_bytes(data[*pos..*pos + 2].try_into().unwrap()).to_string(),
                4 => i32::from_le_bytes(data[*pos..*pos + 4].try_into().unwrap()).to_string(),
                8 => i64::from_le_bytes(data[*pos..*pos + 8].try_into().unwrap()).to_string(),
                other => panic!("unexpected INTN len {}", other),
            };
            *pos += len;
            val
        }
        TYPE_BITN => {
            let len = data[*pos] as usize;
            *pos += 1;
            let val = if len == 0 {
                "NULL".to_string()
            } else if data[*pos] != 0 {
                "true".to_string()
            } else {
                "false".to_string()
            };
            *pos += len;
            val
        }
        TYPE_FLTN => {
            let len = data[*pos] as usize;
            *pos += 1;
            let val = match len {
                0 => "NULL".to_string(),
                4 => f32::from_le_bytes(data[*pos..*pos + 4].try_into().unwrap()).to_string(),
                8 => f64::from_le_bytes(data[*pos..*pos + 8].try_into().unwrap()).to_string(),
                other => panic!("unexpected FLTN len {}", other),
            };
            *pos += len;
            val
        }
        TYPE_DECIMALN | TYPE_NUMERICN => {
            let len = data[*pos] as usize;
            *pos += 1;
            if len == 0 {
                return "NULL".to_string();
            }
            let sign = data[*pos];
            let mut mag_bytes = [0u8; 16];
            let copy_len = (len - 1).min(16);
            mag_bytes[..copy_len].copy_from_slice(&data[*pos + 1..*pos + 1 + copy_len]);
            let mag = u128::from_le_bytes(mag_bytes);
            *pos += len;
            let signed = if sign == 0 { -(mag as i128) } else { mag as i128 };
            if col.scale == 0 {
                signed.to_string()
            } else {
                let div = 10i128.pow(col.scale as u32);
                let whole = signed / div;
                let frac = (signed % div).abs();
                format!(
                    "{}{}.{:0width$}",
                    if signed < 0 && whole == 0 { "-" } else { "" },
                    whole,
                    frac,
                    width = col.scale as usize
                )
            }
        }
        TYPE_MONEYN => {
            let len = data[*pos] as usize;
            *pos += 1;
            let val = match len {
                0 => "NULL".to_string(),
                4 => i32::from_le_bytes(data[*pos..*pos + 4].try_into().unwrap()).to_string(),
                8 => {
                    let hi = i32::from_le_bytes(data[*pos..*pos + 4].try_into().unwrap()) as i64;
                    let lo = u32::from_le_bytes(data[*pos + 4..*pos + 8].try_into().unwrap()) as i64;
                    ((hi << 32) | lo).to_string()
                }
                other => panic!("unexpected MONEYN len {}", other),
            };
            *pos += len;
            val
        }
        TYPE_NVARCHAR => {
            if col.max_len == 0xFFFF {
                match read_plp_bytes(data, pos) {
                    Some(raw) => decode_utf16le(&raw),
                    None => "NULL".to_string(),
                }
            } else {
                let byte_len = u16::from_le_bytes([data[*pos], data[*pos + 1]]);
                *pos += 2;
                if byte_len == 0xFFFF {
                    "NULL".to_string()
                } else {
                    let s = decode_utf16le(&data[*pos..*pos + byte_len as usize]);
                    *pos += byte_len as usize;
                    s
                }
            }
        }
        // RT: BIGCHAR (0xAF, char(n) desde o TYP) tem o mesmo formato de linha do BIGVARCHAR (len u16 + bytes).
        TYPE_BIGVARCHAR | 0xAF => {
            if col.max_len == 0xFFFF {
                match read_plp_bytes(data, pos) {
                    Some(raw) => String::from_utf8_lossy(&raw).to_string(),
                    None => "NULL".to_string(),
                }
            } else {
                let byte_len = u16::from_le_bytes([data[*pos], data[*pos + 1]]);
                *pos += 2;
                if byte_len == 0xFFFF {
                    "NULL".to_string()
                } else {
                    let s = String::from_utf8_lossy(&data[*pos..*pos + byte_len as usize]).to_string();
                    *pos += byte_len as usize;
                    s
                }
            }
        }
        TYPE_BIGVARBIN => {
            if col.max_len == 0xFFFF {
                match read_plp_bytes(data, pos) {
                    Some(raw) => format!("0x{}", encode_hex(&raw)),
                    None => "NULL".to_string(),
                }
            } else {
                let byte_len = u16::from_le_bytes([data[*pos], data[*pos + 1]]);
                *pos += 2;
                if byte_len == 0xFFFF {
                    "NULL".to_string()
                } else {
                    let s = format!("0x{}", encode_hex(&data[*pos..*pos + byte_len as usize]));
                    *pos += byte_len as usize;
                    s
                }
            }
        }
        TYPE_GUID | TYPE_DATE | TYPE_TIME | TYPE_DATETIME2 | TYPE_DATETIMEOFFSET | TYPE_DATETIMN => {
            let len = data[*pos] as usize;
            *pos += 1;
            if len == 0 {
                "NULL".to_string()
            } else {
                let raw = encode_hex(&data[*pos..*pos + len]);
                *pos += len;
                raw
            }
        }
        other => panic!("unsupported TDS column type 0x{:02X} for {}", other, col.name),
    }
}

fn parse_type_info(data: &[u8], pos: &mut usize, name: String) -> ColMetaEntry {
    let tid = data[*pos];
    *pos += 1;
    let mut max_len = 0u16;
    let mut scale = 0u8;
    match tid {
        TYPE_INTN | TYPE_BITN | TYPE_FLTN | TYPE_MONEYN | TYPE_DATETIMN | TYPE_GUID => {
            max_len = data[*pos] as u16;
            *pos += 1;
        }
        TYPE_DECIMALN | TYPE_NUMERICN => {
            max_len = data[*pos] as u16;
            let _prec = data[*pos + 1];
            scale = data[*pos + 2];
            *pos += 3;
        }
        TYPE_NVARCHAR | TYPE_BIGVARCHAR | 0xAF => {
            max_len = u16::from_le_bytes([data[*pos], data[*pos + 1]]);
            *pos += 2 + 5; // max_len + 5-byte collation
        }
        TYPE_BIGVARBIN => {
            max_len = u16::from_le_bytes([data[*pos], data[*pos + 1]]);
            *pos += 2;
        }
        TYPE_DATE => {}
        TYPE_TIME | TYPE_DATETIME2 | TYPE_DATETIMEOFFSET => {
            scale = data[*pos];
            *pos += 1;
        }
        other => panic!("unexpected TYPE_INFO 0x{:02X}", other),
    }
    ColMetaEntry {
        name,
        type_id: tid,
        max_len,
        scale,
    }
}

fn decode_tds_tokens(data: &[u8]) -> TdsResponse {
    let mut resp = TdsResponse::default();
    let mut pos = 0usize;
    let mut active_cols: Vec<ColMetaEntry> = Vec::new();

    while pos < data.len() {
        let tok = data[pos];
        pos += 1;
        match tok {
            TOKEN_ENVCHANGE => {
                let len = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
                pos += 2;
                let env_type = data[pos];
                let new_val_len = data.get(pos + 1).copied().unwrap_or(0);
                let descriptor = if env_type == cassql_tds::ENVCHANGE_BEGIN_TRAN && new_val_len == 8 {
                    Some(data[pos + 2..pos + 10].try_into().unwrap())
                } else { None };
                pos += len;
                resp.env_changes.push(TdsEnvChange {
                    env_type,
                    new_val_len,
                    descriptor,
                });
            }
            TOKEN_LOGINACK => {
                let len = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
                pos += 2 + len;
                resp.login_ack = true;
            }
            0xAE => {
                while data[pos] != 0xFF {
                    let id = data[pos];
                    let len = u32::from_le_bytes(data[pos + 1..pos + 5].try_into().unwrap()) as usize;
                    if id == cassql_tds::login::FEATURE_FEDAUTH {
                        assert_eq!(len, 0, "confirmação FEDAUTH sem nonce");
                        resp.fedauth_ack = true;
                    }
                    pos += 5 + len;
                }
                pos += 1;
            }
            TOKEN_ERROR | TOKEN_INFO => {
                let len = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
                pos += 2;
                let sub = &data[pos..pos + len];
                pos += len;
                let number = i32::from_le_bytes([sub[0], sub[1], sub[2], sub[3]]);
                let msg_chars = u16::from_le_bytes([sub[6], sub[7]]) as usize;
                let message = decode_utf16le(&sub[8..8 + msg_chars * 2]);
                let entry = TdsErrorInfo { number, message };
                if tok == TOKEN_ERROR {
                    resp.errors.push(entry);
                } else {
                    resp.infos.push(entry);
                }
            }
            TOKEN_COLMETADATA => {
                let col_count = u16::from_le_bytes([data[pos], data[pos + 1]]);
                pos += 2;
                active_cols.clear();
                if col_count != 0xFFFF {
                    for _ in 0..col_count {
                        pos += 6; // UserType(4) + Flags(2)
                        let mut entry = parse_type_info(data, &mut pos, String::new());
                        let name_chars = data[pos] as usize;
                        pos += 1;
                        entry.name = decode_utf16le(&data[pos..pos + name_chars * 2]);
                        pos += name_chars * 2;
                        active_cols.push(entry);
                    }
                    resp.result_sets.push(TdsResultSet {
                        columns: active_cols.iter().map(|c| c.name.clone()).collect(),
                        rows: Vec::new(),
                    });
                }
            }
            TOKEN_ROW => {
                let mut row = Vec::with_capacity(active_cols.len());
                for col in &active_cols {
                    row.push(decode_cell(data, &mut pos, col));
                }
                if let Some(rs) = resp.result_sets.last_mut() {
                    rs.rows.push(row);
                }
            }
            TOKEN_RETURNSTATUS => {
                let v = i32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
                pos += 4;
                resp.return_status = Some(v);
            }
            TOKEN_RETURNVALUE => {
                pos += 2; // ordinal
                let name_chars = data[pos] as usize;
                pos += 1;
                let name = decode_utf16le(&data[pos..pos + name_chars * 2]);
                pos += name_chars * 2;
                pos += 1 + 4 + 2; // status(1) + user_type(4) + flags(2)
                let col = parse_type_info(data, &mut pos, name.clone());
                let value = decode_cell(data, &mut pos, &col);
                resp.return_values.push(TdsReturnValue { name, value });
            }
            TOKEN_DONE | TOKEN_DONEPROC | TOKEN_DONEINPROC => {
                let status = u16::from_le_bytes([data[pos], data[pos + 1]]);
                let rowcount = u64::from_le_bytes(data[pos + 4..pos + 12].try_into().unwrap());
                pos += 12;
                resp.dones.push(TdsDone {
                    token: tok,
                    status,
                    rowcount,
                });
            }
            other => panic!("unexpected TDS token 0x{:02X} at offset {}", other, pos - 1),
        }
    }
    resp
}

struct TdsClient {
    stream: TcpStream,
}

impl TdsClient {
    async fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr)
            .await
            .expect("TCP connect to TdsServer failed");
        Self { stream }
    }

    async fn prelogin(&mut self) -> PreLoginRequest {
        let payload = encode_prelogin_response_full(
            PreLoginVersion::SQL_SERVER_2025,
            EncryptionMode::NotSup,
            "",
            0,
            false,
        );
        write_packet_async(&mut self.stream, PacketType::PreLogin as u8, &payload)
            .await
            .expect("write PreLogin");
        let resp = read_packet_async(&mut self.stream)
            .await
            .expect("read PreLogin response");
        assert_eq!(resp.ptype, PacketType::TabularResult as u8);
        parse_prelogin(&resp.data).expect("parse PreLogin response")
    }

    async fn login7(&mut self, user: &str, password: &str, database: &str) -> (Vec<u8>, TdsResponse) {
        let req = Login7Request {
            tds_version: TDS_7_4,
            packet_size: 4096,
            host_name: "e2e-audit-host".to_string(),
            username: user.to_string(),
            password: password.to_string(),
            app_name: "cassql-e2e-suite".to_string(),
            server_name: "127.0.0.1".to_string(),
            database: database.to_string(),
            ..Login7Request::default()
        };
        let wire = encode_login7(&req);
        write_packet_async(&mut self.stream, PacketType::Login7 as u8, &wire)
            .await
            .expect("write Login7");
        let reply = read_packet_async(&mut self.stream)
            .await
            .expect("read Login7 response");
        (wire, decode_tds_tokens(&reply.data))
    }

    async fn connect_and_login(
        addr: SocketAddr,
        user: &str,
        password: &str,
        database: &str,
    ) -> Self {
        let mut client = Self::connect(addr).await;
        let _ = client.prelogin().await;
        let (_wire, resp) = client.login7(user, password, database).await;
        resp.assert_no_errors("login7");
        assert!(resp.login_ack, "expected LOGINACK token");
        client
    }

    async fn batch(&mut self, sql: &str) -> TdsResponse {
        self.batch_with_status(sql, [0; 8], 0).await
    }

    async fn batch_with_status(&mut self, sql: &str, descriptor: [u8; 8], status: u8) -> TdsResponse {
        let mut payload = encode_all_headers(descriptor, 1);
        for u in sql.encode_utf16() {
            payload.extend_from_slice(&u.to_le_bytes());
        }
        if status == 0 {
            write_packet_async(&mut self.stream, PacketType::SqlBatch as u8, &payload).await.unwrap();
        } else {
            use tokio::io::AsyncWriteExt;
            let header = cassql_tds::PacketHeader {
                ptype: PacketType::SqlBatch as u8, status: cassql_tds::STATUS_EOM | status,
                length: (payload.len() + cassql_tds::PACKET_HEADER_SIZE).try_into().unwrap(),
                spid: 0, packet_id: 1, window: 0,
            };
            self.stream.write_all(&header.encode()).await.unwrap();
            self.stream.write_all(&payload).await.unwrap();
        }
        let reply = read_packet_async(&mut self.stream)
            .await
            .expect("read SqlBatch response");
        decode_tds_tokens(&reply.data)
    }

    async fn rpc(&mut self, req: &RpcRequest) -> TdsResponse {
        let wire = encode_rpc_request(req);
        write_packet_async(&mut self.stream, PacketType::Rpc as u8, &wire)
            .await
            .expect("write RPC");
        let reply = read_packet_async(&mut self.stream)
            .await
            .expect("read RPC response");
        decode_tds_tokens(&reply.data)
    }

    async fn read_raw(&mut self) -> cassql_core::CasResult<Packet> {
        read_packet_async(&mut self.stream).await
    }

    async fn transaction_manager(&mut self, op: cassql_tds::TmRequestType, descriptor: [u8; 8], name: &str) -> TdsResponse {
        use cassql_tds::TmRequestType::*;
        let mut payload = encode_all_headers(descriptor, 1);
        payload.extend((op as u16).to_le_bytes());
        if op == BeginXact { payload.push(2); }
        payload.push(name.encode_utf16().count().try_into().unwrap());
        payload.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
        if matches!(op, CommitXact | RollbackXact) { payload.push(0); }
        write_packet_async(&mut self.stream, PacketType::TransactionManager as u8, &payload).await.unwrap();
        decode_tds_tokens(&self.read_raw().await.unwrap().data)
    }
}

fn certificados_raft(root_path: &std::path::Path, count: u64) -> std::collections::BTreeMap<u64, cassql_core::config::RaftPeerTlsIdentity> {
    certificados_fixture(root_path, (1..=count).map(|id| format!("node-{id}.test")))
}

fn certificados_fixture(root_path: &std::path::Path, names: impl IntoIterator<Item = String>) -> std::collections::BTreeMap<u64, cassql_core::config::RaftPeerTlsIdentity> {
    use cassql_core::config::RaftPeerTlsIdentity;
    let openssl = |args: &[&str]| {
        let output = std::process::Command::new("openssl").current_dir(root_path).args(args).output().unwrap();
        assert!(output.status.success(), "OpenSSL: {}", String::from_utf8_lossy(&output.stderr));
    };
    openssl(&["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes", "-keyout", "ca.key",
        "-out", "ca.pem", "-days", "1", "-subj", "/CN=Raft E2E CA", "-addext", "basicConstraints=critical,CA:TRUE",
        "-addext", "keyUsage=critical,keyCertSign"]);
    let mut identities = std::collections::BTreeMap::new();
    for (index, name) in names.into_iter().enumerate() {
        let id = index as u64 + 1;
        let key = format!("{name}.key");
        let cert = format!("{name}.pem");
        let csr = format!("{name}.csr");
        openssl(&["req", "-new", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes", "-keyout", &key,
            "-out", &csr, "-subj", &format!("/CN={name}"), "-addext", &format!("subjectAltName=DNS:{name}"),
            "-addext", "extendedKeyUsage=serverAuth,clientAuth"]);
        openssl(&["x509", "-req", "-in", &csr, "-CA", "ca.pem", "-CAkey", "ca.key", "-set_serial", &id.to_string(),
            "-copy_extensions", "copy", "-out", &cert, "-days", "1"]);
        identities.insert(id, RaftPeerTlsIdentity { server_name: name, cert_file: root_path.join(cert) });
    }
    identities
}

#[tokio::test]
#[ignore = "requer o auxiliar OIDC de teste e os binários compilados; executado na CI"]
async fn e2e_fedauth_oidc_local() {
    use cassql_tds::login::{encode_fedauth_packet, encode_login7_with_fedauth, parse_fedauth_info, FedAuthFeature};
    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::process::Command;
    use std::process::Stdio;
    use uuid::Uuid;

    let path = |key| PathBuf::from(std::env::var_os(key).expect(key));
    let helper = path("CASSQL_TEST_ENTRA_FIXTURE");
    let root = TempDirGuard::new("fedauth_oidc");
    let data = root.path().join("data");
    let password = cassql_auth::generate_random_sa_password();
    cassql_auth::AuthManager::open_with_sa_password(&data, Some(&password)).unwrap();
    let mut fixture = Command::new(&helper).arg("serve").kill_on_drop(true)
        .stdout(Stdio::piped()).spawn().unwrap();
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(15), BufReader::new(fixture.stdout.take().unwrap()).read_line(&mut line))
        .await.unwrap().unwrap();
    #[derive(serde::Deserialize)]
    struct OidcFixture { port: u16, tenant: Uuid, audience: Uuid, enabled: Uuid, application: Uuid, disabled: Uuid }
    let oidc: OidcFixture = serde_json::from_str(&line).expect("descritor OIDC da fixture");
    let (tenant, audience) = (oidc.tenant, oidc.audience);
    let oidc_port = oidc.port.to_string();
    let certs = certificados_fixture(&root.path(), ["localhost".into()]);
    let cert = &certs[&1].cert_file;
    let ca = root.path().join("ca.pem");
    let mut guard = None;
    for port in 17672..=17699 {
        if let Ok(socket) = std::net::TcpListener::bind(("127.0.0.1", port)) { guard = Some(socket); break; }
    }
    let guard = guard.expect("porta de fixture 176xx");
    let addr = guard.local_addr().unwrap();
    let config = cassql_core::ServerConfig {
        data_dir: data, log_dir: root.path().join("logs"), port: addr.port(),
        entra: Some(cassql_core::config::EntraConfig {
            helper: helper.clone(), tenant_id: tenant, audience, resource: format!("api://{audience}"),
        }),
        ..Default::default()
    };
    let config_path = root.path().join("config.json");
    config.save(&config_path).unwrap();
    drop(guard);
    let mut server = Command::new(env!("CARGO_BIN_EXE_cassql")).kill_on_drop(true)
        .arg("--config").arg(&config_path).arg("--tls-cert").arg(cert)
        .arg("--tls-key").arg(cert.with_extension("key"))
        .env("CASSQL_TEST_OIDC_PORT", &oidc_port).env("RUST_LOG", "error")
        .stdout(Stdio::null()).spawn().unwrap();

    let connect = || {
        Command::new("openssl").kill_on_drop(true)
            .args(["s_client", "-quiet", "-verify_return_error", "-alpn", "tds/8.0", "-connect"])
            .arg(addr.to_string()).arg("-CAfile").arg(&ca)
            .args(["-servername", "localhost", "-verify_hostname", "localhost"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap()
    };
    tokio::time::timeout(Duration::from_secs(20), async {
        while TcpStream::connect(addr).await.is_err() {
            assert!(server.try_wait().unwrap().is_none(), "servidor FEDAUTH encerrou durante a inicialização");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }).await.expect("porta TLS da fixture");

    async fn transmit(client: &mut tokio::process::Child, kind: PacketType, payload: &[u8]) -> Packet {
        tokio::time::timeout(Duration::from_secs(15), async {
            write_packet_async(client.stdin.as_mut().unwrap(), kind as u8, payload).await.unwrap();
            read_packet_async(client.stdout.as_mut().unwrap()).await.unwrap()
        }).await.expect("resposta TDS no prazo")
    }
    async fn sql(client: &mut tokio::process::Child, sql: &str) -> TdsResponse {
        let mut payload = encode_all_headers([0; 8], 1);
        payload.extend(sql.encode_utf16().flat_map(u16::to_le_bytes));
        decode_tds_tokens(&transmit(client, PacketType::SqlBatch, &payload).await.data)
    }

    let mut admin = connect();
    let mut request = Login7Request { tds_version: cassql_tds::TDS_8_0, ..Default::default() };
    let prelogin = cassql_tds::packet::encode_prelogin_with_fedauth(
        PreLoginVersion::SQL_SERVER_2025, EncryptionMode::Req, "", 0, false, Some(true));
    transmit(&mut admin, PacketType::PreLogin, &prelogin).await;
    request.username = "sa".into();
    request.password.clone_from(&password);
    assert!(decode_tds_tokens(&transmit(&mut admin, PacketType::Login7, &encode_login7(&request)).await.data).login_ack);
    for (login, object) in [("qa_fedauth", oidc.enabled), ("qa_app", oidc.application), ("qa_disabled", oidc.disabled)] {
        let ddl = format!("CREATE LOGIN {login} FROM EXTERNAL PROVIDER WITH TENANT_ID='{tenant}', OBJECT_ID='{object}'");
        sql(&mut admin, &ddl).await.assert_no_errors("cadastro do login de fixture");
    }
    for command in ["ALTER LOGIN qa_disabled DISABLE", "CREATE USER qa_fedauth FOR LOGIN qa_fedauth", "CREATE USER qa_app FOR LOGIN qa_app",
        "CREATE TABLE dbo.pt05_publico (id INT)", "CREATE TABLE dbo.pt05_privado (id INT)",
        "INSERT dbo.pt05_publico VALUES (17689)", "GRANT SELECT ON dbo.pt05_publico TO qa_fedauth",
        "GRANT SELECT ON dbo.pt05_publico TO qa_app"] {
        sql(&mut admin, command).await.assert_no_errors(command);
    }

    let mut direct = connect();
    let pre = transmit(&mut direct, PacketType::PreLogin, &prelogin).await;
    assert_eq!(parse_prelogin(&pre.data).unwrap().fed_auth_required, Some(1));
    request.username.clear();
    request.password.clear();
    let raw = encode_login7_with_fedauth(&request, &FedAuthFeature::Adal { echo: true, workflow: 3 }).unwrap();
    let info = parse_fedauth_info(&transmit(&mut direct, PacketType::Login7, &raw).await.data).unwrap();
    assert_eq!(info.sts_url, format!("https://login.microsoftonline.com/{tenant}"));
    assert_eq!(info.spn, config.entra.as_ref().unwrap().resource);
    let mut issuer = Command::new(&helper).env("CASSQL_TEST_OIDC_PORT", &oidc_port).kill_on_drop(true)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut input = issuer.stdin.take().unwrap();
    input.write_all(&serde_json::to_vec(&json!({"operation":"acquire", "tenant":tenant, "user":"valid"})).unwrap()).await.unwrap();
    drop(input);
    let issued = tokio::time::timeout(Duration::from_secs(10), issuer.wait_with_output()).await.unwrap().unwrap();
    assert!(issued.status.success());
    let token: Value = serde_json::from_slice(&issued.stdout).unwrap();
    let mut token: Vec<_> = token["token"].as_str().unwrap().encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut packet = encode_fedauth_packet(&token, None).unwrap();
    token.fill(0);
    let ack = decode_tds_tokens(&transmit(&mut direct, PacketType::FedAuth, &packet).await.data);
    packet.fill(0);
    assert!(ack.login_ack && ack.fedauth_ack);
    assert_eq!(sql(&mut direct, "SELECT SUSER_SNAME()").await.last_rows(), [vec!["qa_fedauth".to_owned()]]);
    println!("PT-05 local: FEDAUTHINFO e login delegado aprovado");

    for (label, feature, valid_sql_password) in [
        ("token ausente", &[3, 0, 0, 0, 0][..], false),
        ("sem fallback SQL", &[5, 3][..], true),
    ] {
        let mut client = connect();
        transmit(&mut client, PacketType::PreLogin, &prelogin).await;
        let mut wire = encode_login7_with_fedauth(&Login7Request {
            username: if valid_sql_password { "sa".into() } else { String::new() },
            password: if valid_sql_password { password.clone() } else { String::new() },
            ..request.clone()
        }, &FedAuthFeature::Adal { echo: true, workflow: 3 }).unwrap();
        let start = wire.len() - 7;
        wire.truncate(start);
        wire.extend_from_slice(&(feature.len() as u32).to_le_bytes());
        wire.extend_from_slice(feature);
        wire.push(0xFF);
        let length = wire.len() as u32;
        wire[..4].copy_from_slice(&length.to_le_bytes());
        let result = decode_tds_tokens(&transmit(&mut client, PacketType::Login7, &wire).await.data);
        assert!(!result.login_ack && !result.fedauth_ack, "{label}");
        assert_eq!(result.errors.first().map(|error| error.number), Some(18456), "{label}");
        println!("PT-05 local: {label} recusado");
    }

    // O teste do cliente roda em outro processo para limitar todas as variáveis à fixture.
    let mut studio = Command::new(path("CASSQL_TEST_CASSTUDIO_HARNESS"));
    studio.args(["itest::fedauth_oidc_local", "--ignored", "--exact", "--nocapture"])
        .env("CASSTUDIO_TEST_FEDAUTH_PORT", addr.port().to_string())
        .env("CASSTUDIO_TEST_FEDAUTH_HOST", &certs[&1].server_name)
        .env("CASSTUDIO_TEST_CA", &ca)
        .env("CASSQL_ENTRA_HELPER", &helper).env("CASSQL_ENTRA_TENANT_ID", tenant.to_string())
        .env("CASSQL_ENTRA_RESOURCE", &config.entra.as_ref().unwrap().resource)
        .env("CASSQL_TEST_OIDC_PORT", &oidc_port).kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(120), studio.output()).await.unwrap().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    print!("{stdout}");
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "cliente casStudio da fixture");
    assert_eq!(stdout.lines().filter(|line| line.starts_with("PT-05 local: casStudio ")).count(), 9,
        "os nove cenários do casStudio devem ser executados");

    // R-11: emissão de token pela fixture, fora do servidor.
    let acquire = |user: &'static str| {
        let (helper, oidc_port) = (helper.clone(), oidc_port.clone());
        async move {
            let mut issuer = Command::new(&helper).env("CASSQL_TEST_OIDC_PORT", &oidc_port).kill_on_drop(true)
                .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
            let mut input = issuer.stdin.take().unwrap();
            input.write_all(&serde_json::to_vec(&json!({"operation":"acquire", "tenant":tenant, "user":user})).unwrap()).await.unwrap();
            drop(input);
            let issued = tokio::time::timeout(Duration::from_secs(10), issuer.wait_with_output()).await.unwrap().unwrap();
            assert!(issued.status.success());
            issued
        }
    };
    let downloads = || async {
        let mut http = TcpStream::connect(("127.0.0.1", oidc.port)).await.unwrap();
        http.write_all(b"GET /stats HTTP/1.1\r\nHost: fixture\r\n\r\n").await.unwrap();
        let mut body = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut http, &mut body).await.unwrap();
        let stats: Value = serde_json::from_str(body.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        stats["downloads"].as_u64().unwrap()
    };
    let login_token = |issued: &std::process::Output| {
        let mut client = connect();
        let token: Value = serde_json::from_slice(&issued.stdout).unwrap();
        let mut token: Vec<_> = token["token"].as_str().unwrap().encode_utf16().flat_map(u16::to_le_bytes).collect();
        let wire = encode_login7_with_fedauth(&request, &FedAuthFeature::SecurityToken { echo: true, token: &token, nonce: None }).unwrap();
        token.fill(0);
        let prelogin = prelogin.clone();
        async move {
            let mut wire = wire;
            transmit(&mut client, PacketType::PreLogin, &prelogin).await;
            let result = decode_tds_tokens(&transmit(&mut client, PacketType::Login7, &wire).await.data);
            wire.fill(0);
            result
        }
    };
    // Vários logons simultâneos com `kid` desconhecido: no máximo uma renovação no intervalo, mesmo entre processos.
    let before = downloads().await;
    let mut unknown = Vec::new();
    for _ in 0..6 { unknown.push(acquire("unknownkey").await); }
    let mut logons = tokio::task::JoinSet::new();
    for issued in &unknown { logons.spawn(login_token(issued)); }
    let refused = logons.join_all().await;
    assert!(refused.iter().all(|result| !result.login_ack), "token com chave fora do JWKS recusado");
    let extra = downloads().await - before;
    assert!(extra <= 1, "renovação do JWKS limitada a uma por intervalo; houve {extra}");
    println!("PT-05 local: chave desconhecida recusada com {extra} renovação no intervalo");

    // Reserva vencida disputada por vários processos: só um renova.
    let cache = root.path().join("data").join("entra-oidc-cache");
    let reservations: Vec<_> = std::fs::read_dir(&cache).unwrap().flatten().map(|file| file.path())
        .filter(|file| file.extension().is_some_and(|ext| ext == "refresh")).collect();
    assert_eq!(reservations.len(), 1, "uma reserva por emissor");
    let expired = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() - 6 * 60 * 1000;
    std::fs::write(&reservations[0], expired.to_string()).unwrap();
    let before = downloads().await;
    let mut logons = tokio::task::JoinSet::new();
    for issued in &unknown { logons.spawn(login_token(issued)); }
    assert!(logons.join_all().await.iter().all(|result| !result.login_ack));
    let renewed = downloads().await - before;
    assert_eq!(renewed, 1, "reserva vencida renovada por um único processo");
    println!("PT-05 local: reserva vencida disputada renovada {renewed} vez");

    // Um token emitido antes de desligar o emissor ainda valida, com o metadata guardado em disco.
    let issued = acquire("valid").await;
    let files: Vec<_> = std::fs::read_dir(&cache).expect("diretório do cache OIDC").flatten().map(|file| file.path()).collect();
    assert!(!files.iter().any(|file| file.extension().is_some_and(|ext| ext == "tmp")), "sem temporários: {files:?}");
    let cached: Vec<_> = files.into_iter().filter(|file| file.extension().is_some_and(|ext| ext == "json")).collect();
    assert_eq!(cached.len(), 1, "um documento de metadata por emissor");
    let entry: Value = serde_json::from_str(&std::fs::read_to_string(&cached[0]).unwrap()).unwrap();
    let keys: Value = serde_json::from_str(entry["Keys"].as_str().unwrap()).unwrap();
    let keys = keys["keys"].as_array().unwrap();
    assert!(!keys.is_empty() && keys.iter().all(|key| key.get("d").is_none() && key["n"].is_string()),
        "cache guarda só chaves públicas");
    fixture.kill().await.unwrap();
    let mut offline = connect();
    transmit(&mut offline, PacketType::PreLogin, &prelogin).await;
    let token: Value = serde_json::from_slice(&issued.stdout).unwrap();
    let mut token: Vec<_> = token["token"].as_str().unwrap().encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut wire = encode_login7_with_fedauth(&request, &FedAuthFeature::SecurityToken { echo: true, token: &token, nonce: None }).unwrap();
    token.fill(0);
    let ack = decode_tds_tokens(&transmit(&mut offline, PacketType::Login7, &wire).await.data);
    wire.fill(0);
    assert!(ack.login_ack && ack.fedauth_ack, "logon com o emissor desligado usa o metadata em cache");
    println!("PT-05 local: metadata OIDC em cache com o emissor desligado");

    // Documento corrompido não bloqueia: sem emissor, o logon é recusado em vez de aceitar metadata inválido.
    std::fs::write(&cached[0], b"{corrompido").unwrap();
    let mut broken = connect();
    transmit(&mut broken, PacketType::PreLogin, &prelogin).await;
    let token: Value = serde_json::from_slice(&issued.stdout).unwrap();
    let mut token: Vec<_> = token["token"].as_str().unwrap().encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut wire = encode_login7_with_fedauth(&request, &FedAuthFeature::SecurityToken { echo: true, token: &token, nonce: None }).unwrap();
    token.fill(0);
    let refused = decode_tds_tokens(&transmit(&mut broken, PacketType::Login7, &wire).await.data);
    wire.fill(0);
    assert!(!refused.login_ack && refused.errors.first().map(|error| error.number) == Some(18456));
    println!("PT-05 local: cache corrompido descartado sem aceitar o token");
    drop((admin, direct, offline, broken));
    server.kill().await.unwrap();
}

#[tokio::test]
#[ignore = "requer OpenSSL no PATH para os certificados efêmeros e o cliente TLS"]
async fn e2e_shards_commit_rollback_e_reeleicao() {
    use cassql_core::config::{RaftPeerTlsConfig, ShardGroup, ShardTransportConfig, ShardTransportPeer, ShardingConfig};
    use tokio::io::AsyncWriteExt;
    use tokio::sync::Notify;

    let root = TempDirGuard::new("dois_shards");
    let path = root.path();
    let certificates = certificados_raft(&path, 6);
    let ca = path.join("ca.pem");
    let (base, mut sockets) = (17672..=17673).find_map(|base| {
        let sockets = (base..base + 27).map(|port| std::net::TcpListener::bind(("127.0.0.1", port)))
            .collect::<Result<Vec<_>, _>>().ok()?;
        Some((base, sockets))
    }).expect("27 portas consecutivas de fixture 176xx");
    let endpoint = |index: usize, offset: u16| SocketAddr::from(([127, 0, 0, 1], base + index as u16 * 4 + offset));
    let group = |index: usize| index as u64 / 3 + 1;
    let actual_shard = |i: usize| SocketAddr::from(([127, 0, 0, 1], base + 24 + (i - 3) as u16));
    // O relay só repassa bytes TLS. O corte conta conexões para a réplica real e não simula respostas.
    let mut relays = tokio::task::JoinSet::new();
    let cuts: Vec<_> = (3..6).map(|i| {
        let socket = sockets.swap_remove(i * 4 + 3);
        socket.set_nonblocking(true).unwrap();
        let listener = tokio::net::TcpListener::from_std(socket).unwrap();
        let (cut, mut armed) = watch::channel(None::<(usize, Arc<Notify>)>);
        let target = actual_shard(i);
        relays.spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            let mut remaining = None;
            loop {
                tokio::select! {
                    biased;
                    Ok(()) = armed.changed() => {
                        remaining = armed.borrow_and_update().clone().map(|(count, notify)| (count, Some(notify)));
                        connections.abort_all();
                    }
                    _ = connections.join_next(), if !connections.is_empty() => {}
                    accepted = listener.accept() => {
                        let (mut source, _) = accepted.unwrap();
                        if let Some((count, reached)) = &mut remaining {
                            if *count == 0 {
                                if let Some(reached) = reached.take() {
                                    reached.notify_one();
                                    connections.spawn(async move {
                                        tokio::time::sleep(Duration::from_secs(6)).await;
                                        drop(source);
                                    });
                                }
                                continue;
                            }
                            *count -= 1;
                        }
                        connections.spawn(async move {
                            if let Ok(mut target) = TcpStream::connect(target).await {
                                let _ = tokio::io::copy_bidirectional(&mut source, &mut target).await;
                            }
                        });
                    }
                }
            }
        });
        cut
    }).collect();
    let cut_after = |i: usize, count| {
        let reached = Arc::new(Notify::new());
        cuts[i - 3].send(Some((count, reached.clone()))).unwrap();
        reached
    };
    let restore = |i: usize| cuts[i - 3].send(None).unwrap();
    let peers = |g| (0..6).filter(|&i| group(i) == g).map(|i| cassql_core::ClusterPeer {
        id: i as u64 + 1, raft_addr: endpoint(i, 0).to_string(), tds_addr: endpoint(i, 1).to_string(),
    }).collect::<Vec<_>>();
    let transport_peers: Vec<_> = (0..6).map(|i| {
        let cert = &certificates[&(i as u64 + 1)];
        ShardTransportPeer { group_id: group(i), node_id: i as u64 + 1, address: endpoint(i, 3),
            server_name: cert.server_name.clone(), cert_file: cert.cert_file.clone() }
    }).collect();
    let secrets = [path.join("raft-1.secret"), path.join("raft-2.secret")];
    for secret in &secrets { std::fs::write(secret, cassql_core::det::DetSeed::fresh().seed).unwrap(); }
    let password = cassql_auth::generate_random_sa_password();
    let spawn = |i: usize, bootstrap: bool| {
        let id = i as u64 + 1;
        let g = group(i);
        let cert = &certificates[&id];
        let key = cert.cert_file.with_extension("key");
        let mut transport_peers = transport_peers.clone();
        if g == 2 { transport_peers[i].address = actual_shard(i); }
        let config = cassql_core::ServerConfig {
            data_dir: path.join(format!("data-{id}")), log_dir: path.join(format!("log-{id}")),
            port: endpoint(i, 1).port(),
            cluster: cassql_core::ClusterConfig {
                mode: cassql_core::ClusterMode::Raft, node_id: id, raft_listen: endpoint(i, 0).to_string(),
                peers: peers(g), secret_file: Some(secrets[(g - 1) as usize].clone()),
                replacement_transport: Some(RaftPeerTlsConfig { ca_file: ca.clone(), cert_file: cert.cert_file.clone(), key_file: key.clone(),
                    peers: certificates.iter().filter(|&(&id, _)| group(id as usize - 1) == g).map(|(&id, cert)| (id, cert.clone())).collect() }),
                sharding: Some(ShardingConfig { group_id: g, groups: vec![ShardGroup { group_id: 3 - g, peers: peers(3 - g) }],
                    transport: Some(ShardTransportConfig { coordinator_group: 1, ca_file: ca.clone(), cert_file: cert.cert_file.clone(),
                         key_file: key.clone(), peers: transport_peers }) }),
                ..Default::default()
            }, ..Default::default()
        };
        let config_path = path.join(format!("config-{id}.json"));
        config.save(&config_path).unwrap();
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_cassql"));
        if bootstrap { command.arg("--bootstrap-raft"); }
        command.kill_on_drop(true).arg("--config").arg(config_path)
            .arg("--tls-cert").arg(&cert.cert_file).arg("--tls-key").arg(key)
            .env(cassql_auth::ENV_SA_PASSWORD, &password).env("RUST_LOG", "warn")
            .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).spawn().unwrap()
    };
    drop(sockets);
    let mut nodes: Vec<_> = (0..6).map(|i| Some(spawn(i, true))).collect();

    async fn query(client: &mut tokio::process::Child, sql: &str, descriptor: [u8; 8]) -> TdsResponse {
        tokio::time::timeout(Duration::from_secs(40), async {
            let mut payload = encode_all_headers(descriptor, 1);
            payload.extend(sql.encode_utf16().flat_map(u16::to_le_bytes));
            let stream = client.stdin.as_mut().unwrap();
            write_packet_async(stream, PacketType::SqlBatch as u8, &payload).await.unwrap();
            stream.flush().await.unwrap();
            decode_tds_tokens(&read_packet_async(client.stdout.as_mut().unwrap()).await.unwrap().data)
        }).await.expect("resposta TDS dentro do prazo")
    }
    let ca = &ca;
    let certificates = &certificates;
    let password = &password;
    let connect = |i| async move {
        let mut client = tokio::process::Command::new("openssl").kill_on_drop(true)
            .args(["s_client", "-quiet", "-verify_return_error", "-alpn", "tds/8.0", "-connect"])
            .arg(endpoint(i, 1).to_string()).arg("-CAfile").arg(ca)
            .arg("-servername").arg(&certificates[&(i as u64 + 1)].server_name)
            .arg("-verify_hostname").arg(&certificates[&(i as u64 + 1)].server_name)
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null())
            .spawn().ok()?;
        let request = Login7Request { tds_version: cassql_tds::TDS_8_0, username: "sa".into(), password: password.clone(), ..Default::default() };
        let stream = client.stdin.as_mut()?;
        write_packet_async(stream, PacketType::Login7 as u8, &encode_login7(&request)).await.ok()?;
        stream.flush().await.ok()?;
        let reply = read_packet_async(client.stdout.as_mut()?).await.ok()?;
        decode_tds_tokens(&reply.data).login_ack.then_some(client)
    };
    let leader = |excluded, shard_group| async move {
        tokio::time::timeout(Duration::from_secs(50), async {
            loop {
                for i in (0..6).filter(|i| group(*i) == shard_group && Some(*i) != excluded) {
                    if let Ok(Some(mut client)) = tokio::time::timeout(Duration::from_secs(2), connect(i)).await {
                        // Consulta sem rota é recusada pelo líder com 40510; seguidores recusam com 976.
                        let response = query(&mut client, "SELECT 1", [0; 8]).await;
                        if response.errors.first().is_some_and(|error| error.number == 40510) { return (i, client); }
                    }
                }
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
        }).await.expect("líder do grupo coordenador")
    };
    let (first, mut client) = leader(None, 1).await;
    let ddl = "CREATE TABLE Pedidos(Id INT PRIMARY KEY, Valor INT NOT NULL)";
    let batch = query(&mut client, &format!("{ddl}\nGO"), [0; 8]).await;
    assert_eq!(batch.errors.first().map(|error| error.number), Some(40510));
    query(&mut client, ddl, [0; 8]).await.assert_no_errors("DDL de shards");
    query(&mut client, ddl, [0; 8]).await.assert_no_errors("repetição do mesmo DDL");
    let conflict = query(&mut client, "CREATE TABLE Pedidos(Id INT PRIMARY KEY, Valor INT)", [0; 8]).await;
    assert_eq!(conflict.errors.first().map(|error| error.number), Some(2714));
    let map = serde_json::json!({"table":"Pedidos","map":{"version":1,"key_column":"Id","ranges":[
        {"start":i32::MIN,"end":0,"group_id":1}, {"start":0,"end":i64::from(i32::MAX)+1,"group_id":2}
    ]}});
    query(&mut client, &format!("EXEC cassql_partition_table {map}"), [0; 8]).await.assert_no_errors("mapa de shards");
    query(&mut client, &format!("EXEC cassql_partition_table {map}"), [0; 8]).await.assert_no_errors("repetição do mesmo mapa");
    query(&mut client, "INSERT Pedidos(Id,Valor) VALUES(3,55)", [0; 8]).await.assert_no_errors("autocommit remoto");
    let response = query(&mut client, "SELECT Valor FROM Pedidos WHERE Id=3", [0; 8]).await;
    response.assert_no_errors("leitura remota de autocommit");
    assert_eq!(response.last_rows(), &[vec!["55".to_owned()]]);
    let begin = query(&mut client, "BEGIN TRANSACTION", [0; 8]).await;
    begin.assert_no_errors("BEGIN distribuído");
    let descriptor = begin.env_changes.iter().find_map(|change| change.descriptor).unwrap();
    for sql in ["INSERT Pedidos(Id,Valor) VALUES(-1,17)", "INSERT Pedidos(Id,Valor) VALUES(1,42)", "COMMIT TRANSACTION"] {
        query(&mut client, sql, descriptor).await.assert_no_errors(sql);
    }
    for (sql, expected) in [("SELECT Valor FROM Pedidos WHERE Id=-1", "17"), ("SELECT Valor FROM Pedidos WHERE Id=1", "42")] {
        let result = query(&mut client, sql, [0; 8]).await;
        result.assert_no_errors("roteamento por chave após commit");
        assert_eq!(result.last_rows(), &[vec![expected.to_owned()]]);
    }
    let begin = query(&mut client, "BEGIN TRANSACTION", [0; 8]).await;
    let descriptor = begin.env_changes.iter().find_map(|change| change.descriptor).unwrap();
    for sql in ["INSERT Pedidos(Id,Valor) VALUES(-2,1)", "INSERT Pedidos(Id,Valor) VALUES(2,1)", "ROLLBACK TRANSACTION"] {
        query(&mut client, sql, descriptor).await.assert_no_errors(sql);
    }
    let begin = query(&mut client, "BEGIN TRANSACTION", [0; 8]).await;
    let descriptor = begin.env_changes.iter().find_map(|change| change.descriptor).unwrap();
    for sql in ["INSERT Pedidos(Id,Valor) VALUES(-2,1)", "INSERT Pedidos(Id,Valor) VALUES(1,99)"] {
        query(&mut client, sql, descriptor).await.assert_no_errors(sql);
    }
    assert!(!query(&mut client, "COMMIT TRANSACTION", descriptor).await.errors.is_empty());
    for key in [-2, 2] {
        let response = query(&mut client, &format!("SELECT Valor FROM Pedidos WHERE Id={key}"), [0; 8]).await;
        response.assert_no_errors("nenhum efeito de rollback ou abort de preparo");
        assert!(response.last_rows().is_empty());
    }

    async fn remote_leader(client: &mut tokio::process::Child) -> usize {
        let value = query(client, "EXEC cassql_shard_leader 2", [0; 8]).await;
        value.assert_no_errors("identificar líder do segundo grupo");
        value.last_rows()[0][0].parse::<usize>().unwrap() - 1
    }
    async fn await_shard_state(client: &mut tokio::process::Child, status: &str, expected: &str) {
        tokio::time::timeout(Duration::from_secs(40), async {
            loop {
                let progress = query(client, status, [0; 8]).await;
                if progress.errors.is_empty() && progress.last_rows() == [vec![expected.to_owned()]] { break; }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }).await.unwrap_or_else(|_| panic!("transação deveria chegar ao estado {expected}"));
    }

    async fn block_shard_reads(client: &mut tokio::process::Child) {
        for sql in ["SELECT Valor FROM Pedidos WHERE Id=-5", "SELECT Valor FROM Pedidos WHERE Id=5"] {
            let response = query(client, sql, [0; 8]).await;
            assert_eq!(response.errors.first().map(|error| error.number), Some(1222));
            assert!(response.last_rows().is_empty());
        }
    }

    let snapshot = |i: usize| std::fs::read_dir(path.join(format!("data-{}/raft", i + 1)))
        .is_ok_and(|entries| entries.flatten().any(|entry| entry.file_name().to_str()
            .is_some_and(|name| name.starts_with("snapshot-") && name.ends_with(".raft"))));
    let remote = remote_leader(&mut client).await;
    let other = (3..6).find(|&node| node != remote).unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        for (i, group) in [(first, 1), (other, 2)] {
            query(&mut client, &format!("EXEC cassql_shard_snapshot {group}"), [0; 8]).await.assert_no_errors("solicitar snapshot do grupo");
            while !snapshot(i) { tokio::time::sleep(Duration::from_millis(100)).await; }
        }
    }).await.expect("snapshots dos nós que serão reiniciados");
    let begin = query(&mut client, "BEGIN TRANSACTION", [0; 8]).await;
    begin.assert_no_errors("iniciar transação a interromper no preparo");
    let descriptor = begin.env_changes.iter().find_map(|change| change.descriptor).unwrap();
    let transaction = begin.infos.iter().find_map(|info| info.message.rsplit(' ').next().and_then(|id| uuid::Uuid::parse_str(id).ok())).unwrap();
    for sql in ["INSERT Pedidos(Id,Valor) VALUES(-5,100)", "INSERT Pedidos(Id,Valor) VALUES(5,200)"] {
        query(&mut client, sql, descriptor).await.assert_no_errors(sql);
    }
    let mut observer = connect(first).await.unwrap();
    let status = format!("EXEC cassql_shard_transaction {transaction}");
    // Primeiro acesso ao líder remoto é o PREPARE, após preparo local e antes da decisão.
    nodes[other].take().unwrap().kill().await.unwrap();
    let reached = cut_after(remote, 0);
    let mut interrupted = Box::pin(query(&mut client, "COMMIT TRANSACTION", descriptor));
    tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(25), reached.notified()) => result.expect("corte antes do PREPARE remoto"),
        _ = &mut interrupted => panic!("COMMIT retornou antes da interrupção no preparo"),
    }
    let state = query(&mut observer, &status, [0; 8]).await;
    state.assert_no_errors("leitura da intenção no coordenador original");
    assert_eq!(state.last_rows(), [vec!["preparing".to_owned()]]);
    block_shard_reads(&mut observer).await;
    nodes[remote].take().unwrap().kill().await.unwrap();
    nodes[first].take().unwrap().kill().await.unwrap();
    drop(interrupted);
    drop(client);
    drop(observer);
    restore(remote);
    let (second, mut client) = leader(Some(first), 1).await;
    await_shard_state(&mut client, &status, "aborting").await;
    block_shard_reads(&mut client).await;
    nodes[other] = Some(spawn(other, false));
    await_shard_state(&mut client, &status, "aborted").await;
    for key in [-5, 5] {
        let response = query(&mut client, &format!("SELECT Valor FROM Pedidos WHERE Id={key}"), [0; 8]).await;
        response.assert_no_errors("retomada não expõe alterações do abort");
        assert!(response.last_rows().is_empty());
    }
    let response = query(&mut client, "SELECT Valor FROM Pedidos WHERE Id=1", [0; 8]).await;
    response.assert_no_errors("leitura após troca do coordenador");
    assert_eq!(response.last_rows(), &[vec!["42".to_owned()]]);

    nodes[first] = Some(spawn(first, false));
    let recovered = path.join(format!("data-{}/engine-current.raft", first + 1));
    tokio::time::timeout(Duration::from_secs(35), async {
        while !recovered.is_file() || connect(first).await.is_none() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.expect("coordenador original reabriu o disco após o abort");
    let remote = remote_leader(&mut client).await;
    let begin = query(&mut client, "BEGIN TRANSACTION", [0; 8]).await;
    begin.assert_no_errors("iniciar transação a interromper na finalização");
    let descriptor = begin.env_changes.iter().find_map(|change| change.descriptor).unwrap();
    let transaction = begin.infos.iter().find_map(|info| info.message.rsplit(' ').next().and_then(|id| uuid::Uuid::parse_str(id).ok())).unwrap();
    for sql in ["INSERT Pedidos(Id,Valor) VALUES(-5,100)", "INSERT Pedidos(Id,Valor) VALUES(5,200)"] {
        query(&mut client, sql, descriptor).await.assert_no_errors(sql);
    }
    let mut observer = connect(second).await.unwrap();
    let status = format!("EXEC cassql_shard_transaction {transaction}");
    // Deixa passar o PREPARE; a conexão seguinte é FINISH, após COMMIT e finalização local.
    let reached = cut_after(remote, 1);
    let mut interrupted = Box::pin(query(&mut client, "COMMIT TRANSACTION", descriptor));
    tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(25), reached.notified()) => result.expect("corte após o PREPARE remoto"),
        _ = &mut interrupted => panic!("COMMIT retornou antes da interrupção na finalização"),
    }
    let state = query(&mut observer, &status, [0; 8]).await;
    state.assert_no_errors("leitura da decisão irrevogável no coordenador original");
    assert_eq!(state.last_rows(), [vec!["committing".to_owned()]]);
    block_shard_reads(&mut observer).await;
    let result = interrupted.await;
    assert_eq!(result.errors.first().map(|error| error.number), Some(40511));
    block_shard_reads(&mut observer).await;
    nodes[second].take().unwrap().kill().await.unwrap();
    drop(client);
    drop(observer);
    let (_, mut client) = leader(Some(second), 1).await;
    await_shard_state(&mut client, &status, "committing").await;
    block_shard_reads(&mut client).await;
    restore(remote);
    await_shard_state(&mut client, &status, "committed").await;
    for (key, value) in [(-5, "100"), (5, "200")] {
        let response = query(&mut client, &format!("SELECT Valor FROM Pedidos WHERE Id={key}"), [0; 8]).await;
        response.assert_no_errors("COMMIT retomado publica ambos os shards");
        assert_eq!(response.last_rows(), [vec![value.to_owned()]]);
    }
    query(&mut client, "INSERT Pedidos(Id,Valor) VALUES(6,61)", [0; 8]).await.assert_no_errors("novo commit no grupo recuperado");
    let result = query(&mut client, "SELECT Valor FROM Pedidos WHERE Id=6", [0; 8]).await;
    result.assert_no_errors("novo commit depois de retomar finalização");
    assert_eq!(result.last_rows(), &[vec!["61".to_owned()]]);
    drop(client);
    for mut child in nodes.into_iter().flatten() { child.kill().await.unwrap(); }
}

#[tokio::test]
#[ignore = "requer OpenSSL no PATH para gerar certificados mTLS efêmeros"]
async fn e2e_cluster_tds_substitui_no_sem_disco() {
    use cassql_core::config::RaftPeerTlsConfig;
    use std::collections::BTreeMap;

    let root = TempDirGuard::new("raft_reposicao");
    let root_path = root.path();
    let identities = certificados_raft(&root_path, 4);
    let (base, sockets) = (17860..=17888).find_map(|base| {
        let listeners = (base..base+12).map(|port| std::net::TcpListener::bind(("127.0.0.1", port)))
            .collect::<Result<Vec<_>, _>>().ok()?;
        Some((base, listeners))
    }).expect("portas 17860–17899 disponíveis");
    let addr = |node: u16, offset: u16| SocketAddr::from(([127, 0, 0, 1], base + 3 * (node - 1) + offset));
    let peers: Vec<_> = (1..=3u16).map(|id| cassql_core::ClusterPeer {
        id: id.into(), raft_addr: addr(id, 0).to_string(), tds_addr: addr(id, 1).to_string(),
    }).collect();
    let secret = root_path.join("raft.secret");
    std::fs::write(&secret, cassql_core::det::DetSeed::fresh().seed).unwrap();
    let password = cassql_auth::generate_random_sa_password();
    let reader_password = cassql_auth::generate_random_sa_password();
    let spawn = |id: u16, bootstrap: bool| {
        let node = u64::from(id);
        let identity = &identities[&node];
        let config = cassql_core::ServerConfig {
            data_dir: root_path.join(format!("data-{id}")), log_dir: root_path.join(format!("log-{id}")),
            port: addr(id, 1).port(),
            cluster: cassql_core::ClusterConfig {
                mode: cassql_core::ClusterMode::Raft, node_id: node, raft_listen: addr(id, 0).to_string(),
                peers: peers.clone(), secret_file: Some(secret.clone()), replacement_learner: id == 4,
                replacement_transport: Some(RaftPeerTlsConfig {
                    ca_file: root_path.join("ca.pem"), cert_file: identity.cert_file.clone(),
                    key_file: identity.cert_file.with_extension("key"), peers: identities.clone(),
                }), ..Default::default()
            }, ..Default::default()
        };
        let config_path = root_path.join(format!("node-{id}.json"));
        config.save(&config_path).unwrap();
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_cassql"));
        if bootstrap { command.arg("--bootstrap-raft"); }
        command.arg("--config").arg(config_path).env(cassql_auth::ENV_SA_PASSWORD, &password)
            .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).kill_on_drop(true).spawn().unwrap()
    };
    drop(sockets);
    let mut nodes = BTreeMap::from([(1, spawn(1, true)), (2, spawn(2, true)), (3, spawn(3, true)), (4, spawn(4, false))]);
    let login = |address, username: String, password: String| async move {
        let mut stream = TcpStream::connect(address).await.ok()?;
        let req = Login7Request { tds_version: TDS_7_4, username, password, ..Default::default() };
        write_packet_async(&mut stream, PacketType::Login7 as u8, &encode_login7(&req)).await.ok()?;
        let response = read_packet_async(&mut stream).await.ok()?;
        decode_tds_tokens(&response.data).login_ack.then_some(TdsClient { stream })
    };
    let (leader, mut client) = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            for id in 1..=3 {
                if let Ok(Some(mut client)) = tokio::time::timeout(Duration::from_secs(2), login(addr(id, 1), "sa".into(), password.clone())).await {
                    if client.batch("SELECT 1").await.errors.is_empty() { return (id, client); }
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.expect("líder inicial com quórum");
    assert!(nodes.get_mut(&4).unwrap().try_wait().unwrap().is_none());
    assert!(!matches!(tokio::time::timeout(Duration::from_millis(500), login(addr(4, 1), "sa".into(), password.clone())).await, Ok(Some(_))));

    for sql in ["CREATE TABLE reposicao(v int)".to_string(), "INSERT reposicao VALUES(17),(42)".into(),
        "CREATE TABLE restrita(v int)".into(), format!("CREATE LOGIN leitor WITH PASSWORD = '{}'", reader_password.replace('\'', "''")),
        "CREATE USER leitor FOR LOGIN leitor".into(), "GRANT SELECT ON dbo.reposicao TO leitor".into()] {
        client.batch(&sql).await.assert_no_errors("estado inicial da recuperação");
    }
    for sql in ["CREATE TABLE efeito_agent(v int)", "EXEC msdb.dbo.sp_add_job @job_name=N'reposicao_job'",
        "EXEC msdb.dbo.sp_add_jobstep @job_name=N'reposicao_job', @step_name=N'primeiro', @command=N'INSERT efeito_agent VALUES(7)'",
        "EXEC msdb.dbo.sp_start_job @job_name=N'reposicao_job'"] {
        client.batch(sql).await.assert_no_errors("SQL Agent antes da substituição");
    }
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let result = client.batch("SELECT v FROM efeito_agent").await;
            result.assert_no_errors("passo do Agent aplicado no líder");
            if !result.result_sets[0].rows.is_empty() { break; }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.unwrap();
    for sql in ["CREATE DATABASE prova_reposicao", "USE prova_reposicao", "CREATE TABLE pais(id int)",
        "ALTER TABLE pais ADD CONSTRAINT pk_pais PRIMARY KEY(id)", "INSERT pais VALUES(1)",
        "CREATE TABLE filhas(id int PRIMARY KEY, pai int NOT NULL REFERENCES pais(id))",
        "CREATE INDEX ix_pai ON filhas(pai DESC) INCLUDE (id)", "INSERT filhas VALUES(17,1),(42,1)", "USE master"] {
        client.batch(sql).await.assert_no_errors(sql);
    }
    let retired = (1..=3).find(|id| *id != leader).unwrap();
    nodes.remove(&retired).unwrap().kill().await.unwrap();
    let intent = serde_json::json!({"request": uuid::Uuid::new_v4(), "retired_id": retired, "new_id": 4,
        "raft_addr": addr(4, 0), "tds_addr": addr(4, 1)});
    let sql = format!("EXEC cassql_replace_raft_node {intent}");
    tokio::time::timeout(Duration::from_secs(75), async {
        loop {
            let result = client.batch(&sql).await;
            result.assert_no_errors("pedido de substituição");
            if result.infos.iter().any(|info| info.message.contains("confirmada")) { break; }
            assert!(result.infos.iter().any(|info| info.message.contains("pendente")), "{result:?}");
        }
    }).await.expect("aprendiz promovido");
    let mut reader = tokio::time::timeout(Duration::from_secs(25), async {
        loop {
            if let Ok(Some(reader)) = tokio::time::timeout(Duration::from_secs(2), login(addr(4, 2), "leitor".into(), reader_password.clone())).await { break reader; }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.expect("LOGIN7 do aprendiz promovido");
    let result = reader.batch("SELECT v FROM reposicao ORDER BY v").await;
    result.assert_no_errors("leitura autorizada no nó novo");
    assert_eq!(result.result_sets[0].rows, vec![vec!["17".to_owned()], vec!["42".to_owned()]]);
    assert_eq!(reader.batch("SELECT v FROM restrita").await.errors.first().map(|error| error.number), Some(229));
    let mut promoted = login(addr(4, 2), "sa".into(), password.clone()).await.unwrap();
    promoted.batch("USE prova_reposicao").await.assert_no_errors("banco de usuário no aprendiz");
    let rows = promoted.batch("SELECT id,pai FROM filhas ORDER BY id").await;
    rows.assert_no_errors("linhas replicadas no aprendiz");
    assert_eq!(rows.last_rows(), [vec!["17".to_owned(), "1".to_owned()], vec!["42".to_owned(), "1".to_owned()]]);
    let indexes = promoted.batch("SELECT name FROM sys.indexes WHERE object_id=OBJECT_ID('dbo.filhas') ORDER BY name").await;
    indexes.assert_no_errors("catálogo de índices no aprendiz");
    let names: std::collections::BTreeSet<_> = indexes.last_rows().iter().map(|row| row[0].as_str()).collect();
    assert_eq!(names, ["ix_pai", "PK_filhas"].into_iter().collect());
    let data = root_path.join("data-4");
    let selector: serde_json::Value = serde_json::from_slice(&std::fs::read(data.join("engine-current.raft")).unwrap()).unwrap();
    let generation = data.join(format!("engine-{}", selector["generation"].as_str().unwrap()));
    let indexes: serde_json::Value = serde_json::from_slice(&std::fs::read(generation.join("indexes.json")).unwrap()).unwrap();
    for name in ["PK_filhas", "ix_pai"] {
        let (key, index) = indexes["indexes"].as_object().unwrap().iter().find(|(key, _)|
            key.starts_with("prova_reposicao.dbo.filhas#") && key.ends_with(&format!("::{name}"))).unwrap();
        assert_eq!(index["entry_count"].as_u64(), Some(2), "{key}");
    }
    drop(promoted);
    let repeated = client.batch(&sql).await;
    repeated.assert_no_errors("repetição do pedido confirmado");
    assert!(repeated.infos.iter().any(|info| info.message.contains("confirmada")));
    drop(reader);
    nodes.remove(&4).unwrap().kill().await.unwrap();
    nodes.insert(4, spawn(4, false));
    let mut recovered = tokio::time::timeout(Duration::from_secs(40), async {
        loop {
            assert!(nodes.get_mut(&4).unwrap().try_wait().unwrap().is_none(), "o novo nó saiu antes de recuperar");
            if let Ok(Some(reader)) = tokio::time::timeout(Duration::from_secs(2), login(addr(4, 2), "sa".into(), password.clone())).await { break reader; }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.expect("LOGIN7 após queda do nó de reposição");
    let agent = recovered.batch("SELECT v FROM efeito_agent").await;
    agent.assert_no_errors("efeito do Agent preservado após queda do nó novo");
    assert_eq!(agent.result_sets[0].rows, vec![vec!["7".to_owned()]]);
    let mut old = spawn(retired, false);
    assert!(!matches!(tokio::time::timeout(Duration::from_secs(3), login(addr(retired, 1), "sa".into(), password.clone())).await, Ok(Some(_))));
    if old.try_wait().unwrap().is_none() { old.kill().await.unwrap(); }
    for (_, mut child) in nodes { child.kill().await.unwrap(); }
}

#[tokio::test]
async fn e2e_cluster_tds_quorum_failover_and_read_only() {
    let root = TempDirGuard::new("raft");
    let password = cassql_auth::generate_random_sa_password();
    let secret = root.path().join("raft.secret");
    std::fs::write(&secret, cassql_auth::generate_random_sa_password() + &cassql_auth::generate_random_sa_password()).unwrap();
    let count = 15;
    let (base, reservations) = (17600..=(17700 - count)).find_map(|base| {
        let sockets = (base..base + count).map(|port| std::net::TcpListener::bind(("127.0.0.1", port)))
            .collect::<Result<Vec<_>, _>>().ok()?;
        Some((base, sockets))
    }).expect("portas de teste Raft 176xx disponíveis");
    let addr = |offset| SocketAddr::from(([127, 0, 0, 1], base + offset));
    let peers: Vec<_> = (0..3u16).map(|i| cassql_core::ClusterPeer {
        id: u64::from(i) + 1, raft_addr: addr(i * 3).to_string(), tds_addr: addr(i * 3 + 1).to_string(),
    }).collect();
    let configs: Vec<_> = (0..3u16).map(|i| {
        let cfg = cassql_core::ServerConfig {
            data_dir: root.path().join(format!("data-{i}")), log_dir: root.path().join(format!("log-{i}")),
            port: addr(i * 3 + 1).port(),
            cluster: cassql_core::ClusterConfig {
                mode: cassql_core::ClusterMode::Raft, node_id: u64::from(i) + 1,
                raft_listen: peers[i as usize].raft_addr.clone(), peers: peers.clone(),
                secret_file: Some(secret.clone()),
                gateway_rw_listen: Some(addr(9 + 2 * i).to_string()),
                gateway_ro_listen: Some(addr(10 + 2 * i).to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let path = root.path().join(format!("config-{i}.json"));
        cfg.save(&path).unwrap();
        path
    }).collect();
    drop(reservations);

    let spawn = |i: usize, bootstrap: bool| {
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_cassql"));
        if bootstrap { cmd.arg("--bootstrap-raft"); }
        cmd.kill_on_drop(true).arg("--config").arg(&configs[i])
            .env(cassql_auth::ENV_SA_PASSWORD, &password).stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::inherit());
        cmd.spawn().unwrap()
    };
    let mut nodes = [spawn(0, true), spawn(1, true), spawn(2, true)];
    let password = &password;
    let login_as = |address, username: String, password: String| async move {
        let stream = TcpStream::connect(address).await.ok()?;
        let mut client = TdsClient { stream };
        let req = Login7Request { tds_version: TDS_7_4, username, password, ..Default::default() };
        write_packet_async(&mut client.stream, PacketType::Login7 as u8, &encode_login7(&req)).await.ok()?;
        let response = read_packet_async(&mut client.stream).await.ok()?;
        decode_tds_tokens(&response.data).login_ack.then_some(client)
    };
    let login = |address| login_as(address, "sa".into(), password.to_owned());
    let wait_login = |address| async move {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                if let Ok(Some(client)) = tokio::time::timeout(Duration::from_secs(2), login(address)).await {
                    return client;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await.expect("LOGIN7 do cluster")
    };
    let leader = |excluded| async move {
        tokio::time::timeout(Duration::from_secs(90), async {
            loop {
                for i in (0..3u16).filter(|i| Some(*i) != excluded) {
                    if let Ok(Some(mut client)) = tokio::time::timeout(Duration::from_secs(2), login(addr(i * 3 + 1))).await {
                        if client.batch("SELECT 1").await.errors.is_empty() {
                            return i;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
        }).await.expect("eleição Raft")
    };

    let first = leader(None).await;
    let mut follower_rw = wait_login(addr(((first + 1) % 3) * 3 + 1)).await;
    assert_eq!(follower_rw.batch("SELECT 1").await.errors[0].number, 976);
    let gateway = (first + 1) % 3;
    let rw_addr = addr(9 + 2 * gateway);
    let ro_addr = addr(10 + 2 * gateway);
    let mut legacy = TdsClient::connect(rw_addr).await;
    let request = Login7Request {
        tds_version: cassql_tds::TDS_7_3B,
        username: "sa".into(),
        password: password.to_owned(),
        ..Default::default()
    };
    write_packet_async(&mut legacy.stream, PacketType::Login7 as u8, &encode_login7(&request)).await.unwrap();
    let reply = decode_tds_tokens(&legacy.read_raw().await.unwrap().data);
    reply.assert_no_errors("login TDS 7.3B pelo gateway TCP");
    assert!(reply.login_ack);
    assert!(!reply.env_changes.iter().any(|change| change.env_type == cassql_tds::ENVCHANGE_ROUTING));
    let reply = legacy.batch("SELECT 1").await;
    reply.assert_no_errors("consulta TDS 7.3B pelo gateway TCP");
    assert_eq!(reply.last_rows(), &[vec!["1".to_owned()]]);
    drop(legacy);
    let mut rw = wait_login(rw_addr).await;
    rw.batch("CREATE TABLE replayed(id uniqueidentifier DEFAULT NEWID(), occurred_at datetime2 DEFAULT SYSDATETIME(), amount int)").await.assert_no_errors("DDL Raft");
    let overflow = rw.batch("SELECT GETUTCDATE() + 2147483647").await;
    assert_eq!(overflow.errors.first().map(|error| error.number), Some(8115), "{overflow:?}");

    let text = |name: &str, value: &str| RpcParam {
        name: name.into(), status_flags: 0, sql_type: SqlType::NVarChar { max: None }, value: SqlValue::String(value.into()),
    };
    let int = |name: &str, value| RpcParam {
        name: name.into(), status_flags: 0, sql_type: SqlType::Int, value,
    };
    let headers = AllHeaders { outstanding_request_count: 1, ..Default::default() };
    let select = RpcRequest {
        headers: headers.clone(), proc: RpcProc::Named("sys.sp_executesql".into()), option_flags: 0,
        params: vec![
            text("@stmt", "SELECT @a AS a, @b AS b, @c AS c"), text("@params", "@a int, @b int, @c int"),
            int("@c", SqlValue::Null), int("@b", SqlValue::I32(72)), int("@a", SqlValue::I32(37)),
        ],
    };
    let insert = RpcRequest {
        headers: headers.clone(), proc: RpcProc::Special(SpecialProcId::SpExecuteSql), option_flags: 0,
        params: vec![
            text("", "INSERT replayed(amount) VALUES (@amount)"), text("", "@amount int"),
            int("@amount", SqlValue::I32(37)),
        ],
    };
    let rpc_done = |response: &TdsResponse, statement: Option<(u16, u64)>, final_status| {
        let mut expected = Vec::new();
        if let Some((status, rowcount)) = statement {
            expected.push((TOKEN_DONEINPROC, status | DONE_MORE, rowcount));
        }
        expected.push((TOKEN_DONEPROC, final_status, 0));
        let actual: Vec<_> = response.dones.iter().map(|done| (done.token, done.status, done.rowcount)).collect();
        assert_eq!(actual, expected);
        assert_eq!(response.return_status, (final_status == DONE_FINAL).then_some(0));
    };
    let mut ro = wait_login(ro_addr).await;
    for client in [&mut rw, &mut ro] {
        let response = client.rpc(&select).await;
        response.assert_no_errors("SELECT RPC Raft");
        assert_eq!(response.last_rows(), &[vec!["37".to_string(), "72".into(), "NULL".into()]]);
        rpc_done(&response, Some((DONE_COUNT, 1)), DONE_FINAL);
    }
    let mut follower_insert = insert.clone();
    follower_insert.params[2].value = SqlValue::I32(72);
    let rejected = follower_rw.rpc(&follower_insert).await;
    assert_eq!(rejected.errors.first().map(|error| error.number), Some(976), "{rejected:?}");
    rpc_done(&rejected, Some((DONE_ERROR, 0)), DONE_ERROR);
    let mut invalid = insert.clone();
    invalid.params[2] = text("@amount", "x");
    assert!(!rw.rpc(&invalid).await.errors.is_empty(), "texto que não converte para int não grava");
    let rejected = ro.rpc(&insert).await;
    assert_eq!(rejected.errors[0].number, 3906);
    rpc_done(&rejected, Some((DONE_ERROR, 0)), DONE_ERROR);
    let written = rw.rpc(&insert).await;
    written.assert_no_errors("INSERT RPC Raft após rejeições");
    rpc_done(&written, Some((DONE_COUNT, 1)), DONE_FINAL);
    let query = "SELECT id, occurred_at, amount FROM replayed ORDER BY id";
    let first_rows = rw.batch(query).await.last_rows().to_vec();
    assert_eq!(first_rows.len(), 1);
    assert_eq!(first_rows[0][2], "37");
    assert_eq!(ro.batch("INSERT replayed DEFAULT VALUES").await.errors[0].number, 3906);
    assert!(!rw.batch("EXEC sp_start_job 'replayed'").await.errors.is_empty(), "job inexistente");
    let rejected = rw.rpc(&RpcRequest {
        headers: headers.clone(), proc: RpcProc::Special(SpecialProcId::SpExecuteSql), option_flags: 0, params: vec![],
    }).await;
    assert_eq!(rejected.errors[0].number, 201);
    rpc_done(&rejected, Some((DONE_ERROR, 0)), DONE_ERROR);
    let prepared = |proc, sql: &str| RpcRequest {
        headers: headers.clone(), proc: RpcProc::Special(proc), option_flags: 0,
        params: vec![RpcParam { status_flags: PARAM_STATUS_BY_REF, ..int("@handle", SqlValue::Null) },
            text("@params", "@amount int"), text("@stmt", sql)],
    };
    let prepared_handle = |response: &TdsResponse| {
        response.assert_no_errors("RPC de preparo");
        assert_eq!(response.return_status, Some(0));
        let handle = response.return_values.iter().find(|value| value.name == "@handle").unwrap();
        handle.value.parse::<i32>().unwrap()
    };
    let use_handle = |proc, handle, value: Option<i32>| {
        let mut params = vec![int("@handle", SqlValue::I32(handle))];
        if let Some(value) = value { params.push(int("@amount", SqlValue::I32(value))); }
        RpcRequest { headers: headers.clone(), proc: RpcProc::Special(proc), option_flags: 0, params }
    };
    let handle = prepared_handle(&rw.rpc(&prepared(SpecialProcId::SpPrepare, "SELECT @amount AS amount")).await);
    let execute = use_handle(SpecialProcId::SpExecute, handle, Some(72));
    let response = rw.rpc(&execute).await;
    assert_eq!(response.last_rows(), &[vec!["72".to_string()]]);
    rpc_done(&response, Some((DONE_COUNT, 1)), DONE_FINAL);
    assert_eq!(ro.rpc(&execute).await.errors[0].number, 8179);
    let mut prepexec = prepared(SpecialProcId::SpPrepExec, "SELECT @amount AS amount");
    prepexec.params.push(int("@amount", SqlValue::I32(81)));
    let response = rw.rpc(&prepexec).await;
    assert_eq!(response.last_rows(), &[vec!["81".to_string()]]);
    let handle2 = prepared_handle(&response);
    let released = rw.rpc(&use_handle(SpecialProcId::SpUnprepare, handle2, None)).await;
    released.assert_no_errors("sp_unprepare Raft");
    rpc_done(&released, None, DONE_FINAL);
    assert_eq!(rw.rpc(&use_handle(SpecialProcId::SpExecute, handle2, Some(1))).await.errors[0].number, 8179);

    write_packet_async(&mut rw.stream, PacketType::TransactionManager as u8, &[]).await.unwrap();
    assert_eq!(decode_tds_tokens(&rw.read_raw().await.unwrap().data).errors[0].number, 40510);
    use cassql_tds::TmRequestType::*;
    let begin = |response: &TdsResponse| {
        response.assert_no_errors("BEGIN Raft");
        let descriptor = response.env_changes.iter().find_map(|env| env.descriptor).unwrap();
        assert_ne!(descriptor, [0; 8]);
        assert!(response.dones.iter().any(|done| done.status & cassql_tds::DONE_INXACT != 0));
        descriptor
    };
    let descriptor = begin(&rw.transaction_manager(BeginXact, [0; 8], "").await);
    let update = |descriptor, value| RpcRequest {
        headers: AllHeaders { transaction_descriptor: descriptor, ..headers.clone() },
        proc: RpcProc::Special(SpecialProcId::SpExecuteSql), option_flags: 0,
        params: vec![text("@stmt", "UPDATE replayed SET amount = @amount"), text("@params", "@amount int"), int("@amount", SqlValue::I32(value))],
    };
    rw.rpc(&update(descriptor, 41)).await.assert_no_errors("UPDATE parametrizado na transação");
    rw.transaction_manager(SaveXact, descriptor, "saved").await.assert_no_errors("TM SAVE");
    let mut delete = update(descriptor, 41);
    delete.params[0] = text("@stmt", "DELETE FROM replayed WHERE amount = @amount");
    rw.rpc(&delete).await.assert_no_errors("DELETE parametrizado após SAVE");
    let own = rw.batch_with_status("SELECT COUNT(*) FROM replayed", descriptor, 0).await;
    own.assert_no_errors("visão própria depois de DELETE");
    assert_eq!(own.last_rows(), &[vec!["0".to_string()]]);
    let visible = ro.batch(query).await;
    visible.assert_no_errors("visão confirmada antes do commit");
    assert_eq!(visible.last_rows(), first_rows);
    let mut contender = wait_login(rw_addr).await;
    contender.batch("SET LOCK_TIMEOUT 0").await.assert_no_errors("prazo de trava do concorrente");
    assert_eq!(contender.rpc(&update([0; 8], 44)).await.errors[0].number, 1222);
    rw.transaction_manager(RollbackXact, descriptor, "saved").await.assert_no_errors("TM ROLLBACK ao savepoint");
    let retained = rw.batch_with_status("SELECT amount FROM replayed", descriptor, cassql_tds::STATUS_RESET_CONNECTION_SKIP_TRAN).await;
    retained.assert_no_errors("RESETCONNECTIONSKIPTRAN");
    assert!(retained.env_changes.iter().any(|env| env.env_type == 18));
    assert_eq!(retained.last_rows(), &[vec!["41".to_string()]]);
    let mut stale = execute;
    stale.headers.transaction_descriptor = descriptor;
    assert_eq!(rw.rpc(&stale).await.errors[0].number, 8179);
    let commit = rw.transaction_manager(CommitXact, descriptor, "").await;
    commit.assert_no_errors("TM COMMIT após reset preservado");
    assert!(commit.env_changes.iter().any(|env| env.env_type == cassql_tds::ENVCHANGE_COMMIT_TRAN));
    let committed = rw.batch(query).await.last_rows().to_vec();
    assert_eq!(committed.len(), 1);
    assert_eq!(committed[0][2], "41");

    let fresh = prepared_handle(&rw.rpc(&prepared(SpecialProcId::SpPrepare, "SELECT @amount AS amount")).await);
    assert!(fresh > handle2);
    let descriptor = begin(&rw.batch("BEGIN TRANSACTION").await);
    rw.rpc(&update(descriptor, 50)).await.assert_no_errors("UPDATE antes do reset com rollback");
    let reset = rw.batch_with_status(query, [0; 8], cassql_tds::STATUS_RESET_CONNECTION).await;
    reset.assert_no_errors("RESETCONNECTION desfaz a transação");
    assert!(reset.env_changes.iter().any(|env| env.env_type == 18));
    assert!(reset.env_changes.iter().any(|env| env.env_type == cassql_tds::ENVCHANGE_ROLLBACK_TRAN));
    assert_eq!(reset.last_rows(), committed);
    assert_eq!(rw.rpc(&use_handle(SpecialProcId::SpExecute, fresh, Some(1))).await.errors[0].number, 8179);
    let replicas = (0..3u16).filter(|i| *i != first);
    for i in replicas {
        let mut replica = wait_login(addr(i * 3 + 2)).await;
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if replica.batch(query).await.last_rows() == committed {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await.expect("aplicação na réplica");
    }

    let app_password = cassql_auth::generate_random_sa_password();
    let create = format!("CREATE LOGIN raft_reader WITH PASSWORD = '{}'", app_password.replace('\'', "''"));
    for sql in [create.as_str(), "CREATE USER raft_reader FOR LOGIN raft_reader", "CREATE ROLE readers",
        "ALTER ROLE readers ADD MEMBER raft_reader", "GRANT SELECT ON dbo.replayed TO readers"] {
        rw.batch(sql).await.assert_no_errors("política replicada");
    }
    let mut app = login_as(addr(((first + 1) % 3) * 3 + 2), "raft_reader".into(), app_password)
        .await.expect("LOGIN7 de leitor na réplica");
    let handle = prepared_handle(&app.rpc(&prepared(SpecialProcId::SpPrepare, "SELECT amount FROM replayed WHERE amount = @amount")).await);
    let read_prepared = use_handle(SpecialProcId::SpExecute, handle, Some(41));
    let allowed = app.rpc(&read_prepared).await;
    allowed.assert_no_errors("leitor preparado autorizado");
    assert_eq!(allowed.last_rows(), &[vec!["41".to_string()]]);
    rw.batch("DENY SELECT ON dbo.replayed TO readers").await.assert_no_errors("DENY replicado");
    assert_eq!(app.rpc(&read_prepared).await.errors[0].number, 229);
    rw.batch("REVOKE SELECT ON dbo.replayed FROM readers").await.assert_no_errors("REVOKE replicado");
    assert_eq!(app.rpc(&read_prepared).await.errors[0].number, 229);
    rw.batch("DENY CONNECT SQL TO raft_reader").await.assert_no_errors("revogação do logon");
    assert_eq!(app.rpc(&read_prepared).await.errors[0].number, 18456);

    for sql in ["CREATE TABLE job_effects(step int)", "EXEC msdb.dbo.sp_add_job @job_name=N'carga'",
        "EXEC msdb.dbo.sp_add_jobstep @job_name=N'carga', @step_name=N'primeiro', @command=N'INSERT job_effects VALUES (7)', @on_success_action=3",
        "EXEC msdb.dbo.sp_add_jobstep @job_name=N'carga', @step_name=N'segundo', @command=N'INSERT job_effects VALUES (9)'"] {
        rw.batch(sql).await.assert_no_errors("configuração do Agent Raft");
    }
    let history = "EXEC msdb.dbo.sp_help_jobhistory @job_name=N'carga'";
    let start_job = "EXEC msdb.dbo.sp_start_job @job_name=N'carga'";
    assert_eq!(ro.batch(start_job).await.errors[0].number, 3906);
    let mut lost = wait_login(addr(first * 3 + 1)).await;
    assert_eq!(ro.batch(query).await.last_rows(), committed);
    // O disparo é um comando do log e espera as transações abertas: vem antes da que será perdida.
    rw.batch(start_job).await.assert_no_errors("disparo manual registrado");
    let lost_descriptor = begin(&lost.transaction_manager(BeginXact, [0; 8], "").await);
    lost.rpc(&update(lost_descriptor, 99)).await.assert_no_errors("UPDATE que não será confirmado");
    // Use a primeira amostra com progresso para exigir a queda entre passos.
    let progress = tokio::time::timeout(Duration::from_secs(25), async {
        loop {
            let response = ro.batch(history).await;
            response.assert_no_errors("progresso confirmado antes da queda do líder");
            if !response.last_rows().is_empty() { break response; }
            tokio::time::sleep(Duration::from_millis(75)).await;
        }
    }).await.expect("primeiro passo do Agent");
    let rows = progress.last_rows();
    assert!(!rows.iter().any(|row| row[3] == "0"), "job já concluído antes da queda: {rows:?}");
    assert_eq!(rows.len(), 1, "esperado só o primeiro passo antes da queda: {rows:?}");
    assert_eq!((rows[0][3].as_str(), rows[0][8].as_str()), ("1", "1"));
    let effects = ro.batch("SELECT step FROM job_effects ORDER BY step").await;
    effects.assert_no_errors("primeiro efeito confirmado antes da queda do líder");
    assert_eq!(effects.last_rows(), &[vec!["7".to_string()]]);
    nodes[first as usize].kill().await.unwrap();
    let second = leader(Some(first)).await;
    let mut rw = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let mut candidate = wait_login(rw_addr).await;
            if candidate.batch("SELECT 1").await.errors.is_empty() {
                return candidate;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
    }).await.expect("reconexão pelo mesmo gateway rw");
    let recover = rw.batch(query).await;
    recover.assert_no_errors("rollback da época anterior");
    assert_eq!(recover.last_rows(), committed);
    let lost_commit = rw.transaction_manager(CommitXact, lost_descriptor, "").await;
    assert_eq!(lost_commit.errors[0].number, 40510, "descritor antigo não pertence à conexão nova");
    let late_rpc = rw.rpc(&update(lost_descriptor, 100)).await;
    assert_eq!(late_rpc.errors[0].number, 40510, "um descritor antigo não autoriza outro cliente após eleição");
    rw.batch("INSERT replayed DEFAULT VALUES").await.assert_no_errors("escrita após eleição");
    assert_eq!(rw.batch("SELECT COUNT(*) FROM replayed").await.last_rows(), &[vec!["2".to_string()]]);
    let mut promoted_ro = wait_login(addr(second * 3 + 2)).await;
    assert_eq!(promoted_ro.batch("INSERT replayed DEFAULT VALUES").await.errors[0].number, 3906);

    let completed = tokio::time::timeout(Duration::from_secs(40), async {
        loop {
            let response = promoted_ro.batch(history).await;
            response.assert_no_errors("histórico replicado do Agent");
            if response.last_rows().iter().any(|row| row[3] == "0") { break response; }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }).await.expect("job terminou após eleição");
    let mut steps: Vec<_> = completed.last_rows().iter().map(|row| (row[3].as_str(), row[8].as_str())).collect();
    steps.sort_unstable();
    assert_eq!(steps, [("0", "1"), ("1", "1"), ("2", "1")]);
    let other = (0..3u16).find(|i| *i != first && *i != second).unwrap();
    let mut surviving_replica = wait_login(addr(other * 3 + 2)).await;
    for client in [&mut promoted_ro, &mut surviving_replica] {
        assert_eq!(client.batch(history).await.last_rows(), completed.last_rows());
        assert_eq!(client.batch("SELECT step FROM job_effects ORDER BY step").await.last_rows(),
            &[vec!["7".to_string()], vec!["9".to_string()]]);
    }
    let mut leader_client = wait_login(addr(second * 3 + 1)).await;
    nodes[other as usize].kill().await.unwrap();
    let mut without_quorum = insert;
    without_quorum.params[2].value = SqlValue::I32(99);
    let result = tokio::time::timeout(Duration::from_secs(15), leader_client.rpc(&without_quorum))
        .await.expect("resposta sem quórum");
    // 976 recusa antes do append; 40511 deixa o resultado indeterminado. Envie só uma vez.
    let error = result.errors.first().expect("erro RPC sem quórum");
    assert!(matches!(error.number, 976 | 40511), "{result:?}");
    if error.number == 40511 {
        assert!(error.message.contains("indeterminado"), "{error:?}");
    }
    eprintln!("RPC sem quórum retornou {}", error.number);
    rpc_done(&result, Some((DONE_ERROR, 0)), DONE_ERROR);
    let denied = tokio::time::timeout(Duration::from_secs(15), promoted_ro.batch("SELECT COUNT(*) FROM replayed"))
        .await.expect("recusa de leitura sem quórum");
    assert_eq!(denied.errors[0].number, 976);
    assert!(denied.result_sets.is_empty());
    nodes[second as usize].kill().await.unwrap();

    let marker = std::fs::read(root.path().join(format!("data-{first}/cluster-v1"))).unwrap();
    let marker: serde_json::Value = serde_json::from_slice(&marker).unwrap();
    assert!(marker.get("clean").is_some_and(serde_json::Value::is_null));
    let mut restart = spawn(first as usize, false);
    match tokio::time::timeout(Duration::from_secs(10), restart.wait()).await {
        Ok(status) => assert!(!status.unwrap().success()),
        Err(_) => {
            assert!(tokio::time::timeout(Duration::from_secs(2), login(addr(first * 3 + 2))).await.ok().flatten().is_none());
            restart.kill().await.unwrap();
        }
    }
}

/// Binário real em nível de depuração: nenhum valor enviado pelo cliente chega aos logs.
#[tokio::test]
async fn e2e_logs_nao_recebem_segredos() {
    let root = TempDirGuard::new("log_segredo");
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let password = cassql_auth::generate_random_sa_password();
    let logs = root.path().join("logs");
    let _server = tokio::process::Command::new(env!("CARGO_BIN_EXE_cassql"))
        .arg("--data-dir").arg(root.path().join("data")).arg("--log-dir").arg(&logs).args(["--port", &port.to_string()])
        .env(cassql_auth::ENV_SA_PASSWORD, &password).env("RUST_LOG", "debug").kill_on_drop(true)
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    tokio::time::timeout(Duration::from_secs(120), async {
        while TcpStream::connect(addr).await.is_err() { tokio::time::sleep(Duration::from_millis(80)).await; }
    }).await.expect("servidor não abriu a porta");
    let mut client = TdsClient::connect_and_login(addr, "sa", &password, "master").await;
    client.batch("CREATE TABLE cofre (pin varchar(40) PRIMARY KEY)").await.assert_no_errors("tabela");
    for sql in ["CREATE LOGIN a WITH PASSWORD = 'm4rca'", "CREATE LOGIN a WITH PASX = 'x'm4rca'", "ALTER LOGIN sa WITH PASX = m4rca",
        "EXEC('CREATE USER u WITH PASS' + 'WORD = ''m4rca''')", "SELECT CAST('a''m4rca' AS int)", "RAISERROR('valor m4rca recusado', 16, 1)",
        "INSERT cofre VALUES ('m4rca'); INSERT cofre VALUES ('m4rca')", "SELECT 1 -- m4rca"] {
        client.batch(sql).await;
        client.rpc(&RpcRequest {
            headers: AllHeaders::default(), proc: RpcProc::Special(SpecialProcId::SpExecuteSql), option_flags: 0,
            params: vec![RpcParam { name: String::new(), status_flags: 0, sql_type: SqlType::NVarChar { max: None }, value: SqlValue::String(sql.to_string()) }],
        }).await;
    }
    let text: String = std::fs::read_dir(&logs).unwrap().flatten().map(|f| String::from_utf8_lossy(&std::fs::read(f.path()).unwrap()).into_owned()).collect();
    let leaks: Vec<_> = text.lines().filter(|line| line.contains("m4rca")).collect();
    assert!(leaks.is_empty(), "{} linhas com o segredo:\n{}", leaks.len(), leaks.join("\n"));
    assert!(text.contains("Executing TDS SQL batch") && text.contains("number=2627"), "{text}");
}

// ============================================================================
// TEST A: TDS Auth & Handshake (PreLogin, Login7 obfuscation, LOGINACK, 18456)
// ============================================================================

#[tokio::test]
async fn e2e_test_a_tds_auth_and_handshake() {
    let dir = TempDirGuard::new("test_a_auth");
    let srv = LiveServer::start(dir.path(), Some("AuditPass#2026")).await;

    // 1. Valid PreLogin -> Login7 with real XOR-0xA5 + nibble-swap obfuscated password
    {
        let mut client = TdsClient::connect(srv.addr).await;
        let pre = client.prelogin().await;
        assert_eq!(pre.version, Some(PreLoginVersion::SQL_SERVER_2025));
        assert_eq!(pre.encryption, EncryptionMode::NotSup);

        let expected_obfuscated = encode_password("AuditPass#2026");
        assert!(!expected_obfuscated.is_empty());

        let (login_wire, resp) = client.login7("sa", "AuditPass#2026", "master").await;
        // Confirm real MS-TDS password obfuscation bytes are present on the wire (never plaintext)
        assert!(
            login_wire
                .windows(expected_obfuscated.len())
                .any(|w| w == expected_obfuscated.as_slice()),
            "Login7 wire bytes must carry MS-TDS obfuscated password"
        );
        assert!(
            !login_wire
                .windows("AuditPass#2026".len())
                .any(|w| w == b"AuditPass#2026"),
            "Login7 wire bytes must not contain plaintext password"
        );

        resp.assert_no_errors("valid sa login");
        assert!(resp.login_ack, "expected LOGINACK token on valid login");
        assert!(
            resp.env_changes
                .iter()
                .any(|e| e.env_type == ENVCHANGE_DATABASE && e.new_val_len == 6),
            "expected ENVCHANGE_DATABASE(master): {:?}",
            resp.env_changes
        );
        assert!(
            resp.env_changes
                .iter()
                .any(|e| e.env_type == ENVCHANGE_SQL_COLLATION && e.new_val_len == 5),
            "expected ENVCHANGE_SQL_COLLATION"
        );
        assert!(
            resp.env_changes
                .iter()
                .any(|e| e.env_type == ENVCHANGE_PACKET_SIZE && e.new_val_len > 0),
            "expected ENVCHANGE_PACKET_SIZE"
        );
        assert!(
            resp.infos
                .iter()
                .any(|i| i.number == 5701 && i.message.contains("master")),
            "expected INFO 5701 database context change"
        );

        // Execute a real query on the authenticated session
        let ping = client.batch("SELECT 42 AS answer, @@VERSION AS ver;").await;
        ping.assert_no_errors("authenticated ping");
        assert_eq!(ping.result_sets[0].columns, vec!["answer", "ver"]);
        assert_eq!(ping.last_rows().len(), 1);
        assert_eq!(ping.last_rows()[0][0], "42");
        assert!(ping.last_rows()[0][1].contains("casSQL"));
        assert!(ping.dones.iter().any(|d| d.rowcount == 1));
    }

    // 2. Wrong password must return authentic SQL Server error 18456 + DONE_ERROR and close socket
    {
        let mut client = TdsClient::connect(srv.addr).await;
        let _ = client.prelogin().await;
        let (_wire, resp) = client.login7("sa", "WrongSecret!999", "master").await;
        assert!(!resp.login_ack, "must NOT emit LOGINACK on invalid password");
        assert!(
            resp.errors
                .iter()
                .any(|e| e.number == 18456 && e.message.contains("Login failed")),
            "expected SQL error 18456, got {:?}",
            resp.errors
        );
        assert!(
            resp.dones.iter().any(|d| (d.status & DONE_ERROR) != 0),
            "expected DONE_ERROR after failed login"
        );
        assert!(
            client.read_raw().await.is_err(),
            "server must close connection after 18456 login failure"
        );
    }

    // 3. Unauthenticated SQLBatch without Login7 must be rejected with 18456
    {
        let mut client = TdsClient::connect(srv.addr).await;
        let resp = client.batch("SELECT 1;").await;
        assert!(
            resp.errors.iter().any(|e| e.number == 18456),
            "expected 18456 for unauthenticated SQLBatch, got {:?}",
            resp.errors
        );
    }

    // O comprimento interno do LOGIN7 deve corresponder à mensagem TDS remontada.
    let request = Login7Request {
        username: "sa".into(), password: "AuditPass#2026".into(), ..Default::default()
    };
    let valid = encode_login7(&request);
    let exact = u32::try_from(valid.len()).unwrap();
    for declared in [exact - 1, exact + 1] {
        let mut client = TdsClient::connect(srv.addr).await;
        client.prelogin().await;
        let mut wire = valid.clone();
        wire[..4].copy_from_slice(&declared.to_le_bytes());
        write_packet_async(&mut client.stream, PacketType::Login7 as u8, &wire).await.unwrap();
        let packet = tokio::time::timeout(Duration::from_secs(5), client.read_raw()).await.unwrap().unwrap();
        let reply = decode_tds_tokens(&packet.data);
        assert!(!reply.login_ack, "LOGIN7 com comprimento divergente");
        assert_eq!(reply.errors.first().map(|error| error.number), Some(17832));
        assert!(tokio::time::timeout(Duration::from_secs(5), client.read_raw()).await.unwrap().is_err());
    }

    srv.shutdown_clean().await;
}

// ============================================================================
// TEST D & F: DQL/DML/DDL, Constraints, Indexes, Window/CTE/JSON, System Views
// ============================================================================

#[tokio::test]
async fn e2e_test_d_f_dql_dml_ddl_constraints_indexes_and_system_views() {
    let dir = TempDirGuard::new("test_df_sql");
    let srv = LiveServer::start(dir.path(), Some("SqlPass#2026")).await;
    let mut client = TdsClient::connect_and_login(srv.addr, "sa", "SqlPass#2026", "master").await;

    // DDL with IDENTITY, PK, UNIQUE, CHECK, DEFAULT, NOT NULL, and FK ON DELETE CASCADE
    client
        .batch(
            "CREATE TABLE departments ( \
                dept_id INT IDENTITY(10, 10) PRIMARY KEY, \
                code VARCHAR(20) NOT NULL UNIQUE, \
                budget INT DEFAULT 1000 CHECK (budget >= 0) \
             ); \
             CREATE TABLE employees ( \
                emp_id INT PRIMARY KEY, \
                dept_id INT FOREIGN KEY REFERENCES departments(dept_id) ON DELETE CASCADE, \
                name NVARCHAR(50) NOT NULL, \
                salary INT NOT NULL CHECK (salary > 0) \
             );",
        )
        .await
        .assert_no_errors("DDL tables");

    // Multi-row INSERT with IDENTITY + DEFAULT + OUTPUT INSERTED.*
    let ins_depts = client
        .batch(
            "INSERT INTO departments (code) \
             OUTPUT INSERTED.dept_id, INSERTED.code, INSERTED.budget \
             VALUES ('ENG'), ('SALES'), ('OPS');",
        )
        .await;
    ins_depts.assert_no_errors("INSERT departments OUTPUT");
    assert_eq!(
        ins_depts.last_rows(),
        &[
            vec!["10".to_string(), "ENG".to_string(), "1000".to_string()],
            vec!["20".to_string(), "SALES".to_string(), "1000".to_string()],
            vec!["30".to_string(), "OPS".to_string(), "1000".to_string()],
        ]
    );

    // Constraint violation checks over live TDS
    let err_uniq = client
        .batch("INSERT INTO departments (code, budget) VALUES ('ENG', 500);")
        .await;
    assert!(
        err_uniq.errors.iter().any(|e| e.number == 2627),
        "expected UNIQUE violation 2627, got {:?}",
        err_uniq.errors
    );
    let err_chk = client
        .batch("INSERT INTO departments (code, budget) VALUES ('BAD', -50);")
        .await;
    assert!(
        err_chk.errors.iter().any(|e| e.number == 547),
        "expected CHECK violation 547, got {:?}",
        err_chk.errors
    );
    let err_nn = client
        .batch("INSERT INTO departments (code, budget) VALUES (NULL, 100);")
        .await;
    assert!(
        err_nn.errors.iter().any(|e| e.number == 515),
        "expected NOT NULL violation 515, got {:?}",
        err_nn.errors
    );
    let err_fk = client
        .batch("INSERT INTO employees VALUES (1, 999, N'Ghost', 5000);")
        .await;
    assert!(
        err_fk.errors.iter().any(|e| e.number == 547),
        "expected FK violation 547, got {:?}",
        err_fk.errors
    );

    // CREATE INDEX + populate employees
    client
        .batch(
            "CREATE INDEX IX_departments_code ON departments (code); \
             CREATE INDEX IX_employees_dept ON employees (dept_id); \
             INSERT INTO employees VALUES \
                (1, 10, N'Alice', 120), \
                (2, 10, N'Bob', 100), \
                (3, 10, N'Cara', 100), \
                (4, 20, N'Dan', 90), \
                (5, 20, N'Eve', 110), \
                (6, 30, N'Frank', 80);",
        )
        .await
        .assert_no_errors("CREATE INDEX & INSERT employees");

    // UPDATE with OUTPUT DELETED/INSERTED
    let upd = client
        .batch("UPDATE departments SET budget += 500 OUTPUT DELETED.budget, INSERTED.budget WHERE code = 'ENG';")
        .await;
    upd.assert_no_errors("UPDATE OUTPUT");
    assert_eq!(upd.last_rows(), &[vec!["1000".to_string(), "1500".to_string()]]);

    // DELETE parent department 30 -> FK ON DELETE CASCADE removes Frank (emp_id=6)
    client
        .batch("DELETE FROM departments WHERE dept_id = 30;")
        .await
        .assert_no_errors("DELETE cascade");
    let after_del = client
        .batch("SELECT COUNT(*) FROM employees WHERE emp_id = 6;")
        .await;
    after_del.assert_no_errors("check cascade");
    assert_eq!(after_del.last_rows(), &[vec!["0".to_string()]]);

    // MERGE (WHEN MATCHED UPDATE + WHEN NOT MATCHED INSERT)
    client
        .batch(
            "CREATE TABLE dept_stage (code VARCHAR(20), budget INT); \
             INSERT INTO dept_stage VALUES ('SALES', 2200), ('HR', 750); \
             MERGE INTO departments AS t \
             USING dept_stage AS s ON t.code = s.code \
             WHEN MATCHED THEN UPDATE SET budget = s.budget \
             WHEN NOT MATCHED THEN INSERT (code, budget) VALUES (s.code, s.budget);",
        )
        .await
        .assert_no_errors("MERGE");
    let merged = client
        .batch("SELECT code, budget FROM departments WHERE code IN ('SALES', 'HR') ORDER BY code ASC;")
        .await;
    merged.assert_no_errors("SELECT after MERGE");
    assert_eq!(
        merged.last_rows(),
        &[
            vec!["HR".to_string(), "750".to_string()],
            vec!["SALES".to_string(), "2200".to_string()],
        ]
    );

    // JOIN + GROUP BY + HAVING + ORDER BY
    let join_grp = client
        .batch(
            "SELECT d.code, COUNT(e.emp_id) AS emp_cnt, SUM(e.salary) AS total_sal \
             FROM departments d \
             INNER JOIN employees e ON d.dept_id = e.dept_id \
             GROUP BY d.code \
             HAVING SUM(e.salary) >= 200 \
             ORDER BY total_sal DESC;",
        )
        .await;
    join_grp.assert_no_errors("JOIN GROUP BY HAVING");
    assert_eq!(
        join_grp.last_rows(),
        &[
            vec!["ENG".to_string(), "3".to_string(), "320".to_string()],
            vec!["SALES".to_string(), "2".to_string(), "200".to_string()],
        ]
    );

    // TOP + OFFSET/FETCH
    let top_res = client
        .batch("SELECT TOP 2 emp_id, name FROM employees ORDER BY salary DESC, emp_id ASC;")
        .await;
    top_res.assert_no_errors("TOP 2");
    assert_eq!(
        top_res.last_rows(),
        &[
            vec!["1".to_string(), "Alice".to_string()],
            vec!["5".to_string(), "Eve".to_string()],
        ]
    );

    let offset_res = client
        .batch("SELECT emp_id, name FROM employees ORDER BY emp_id ASC OFFSET 1 ROWS FETCH NEXT 2 ROWS ONLY;")
        .await;
    offset_res.assert_no_errors("OFFSET FETCH");
    assert_eq!(
        offset_res.last_rows(),
        &[
            vec!["2".to_string(), "Bob".to_string()],
            vec!["3".to_string(), "Cara".to_string()],
        ]
    );

    // Window functions: ROW_NUMBER, RANK, SUM OVER (PARTITION BY ...)
    let win = client
        .batch(
            "SELECT name, \
                    ROW_NUMBER() OVER (PARTITION BY dept_id ORDER BY salary DESC, emp_id ASC) AS rn, \
                    RANK() OVER (PARTITION BY dept_id ORDER BY salary DESC) AS rnk, \
                    SUM(salary) OVER (PARTITION BY dept_id) AS dept_sum \
             FROM employees \
             WHERE dept_id = 10 \
             ORDER BY emp_id ASC;",
        )
        .await;
    win.assert_no_errors("Window functions");
    assert_eq!(
        win.last_rows(),
        &[
            vec!["Alice".to_string(), "1".to_string(), "1".to_string(), "320".to_string()],
            vec!["Bob".to_string(), "2".to_string(), "2".to_string(), "320".to_string()],
            vec!["Cara".to_string(), "3".to_string(), "2".to_string(), "320".to_string()],
        ]
    );

    // Recursive CTE
    let cte = client
        .batch(
            "WITH nums AS ( \
                SELECT 1 AS n \
                UNION ALL \
                SELECT n + 1 FROM nums WHERE n < 5 \
             ) \
             SELECT n FROM nums ORDER BY n ASC;",
        )
        .await;
    cte.assert_no_errors("Recursive CTE");
    assert_eq!(
        cte.last_rows(),
        &[
            vec!["1".to_string()],
            vec!["2".to_string()],
            vec!["3".to_string()],
            vec!["4".to_string()],
            vec!["5".to_string()],
        ]
    );

    // FOR JSON PATH
    let json_res = client
        .batch("SELECT emp_id, name FROM employees WHERE dept_id = 20 ORDER BY emp_id ASC FOR JSON PATH;")
        .await;
    json_res.assert_no_errors("FOR JSON PATH");
    assert_eq!(json_res.last_rows().len(), 1);
    let parsed_json: serde_json::Value =
        serde_json::from_str(&json_res.last_rows()[0][0]).expect("valid JSON from FOR JSON PATH");
    let arr = parsed_json.as_array().expect("JSON array");
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["name"], "Dan");
    assert_eq!(arr[1]["name"], "Eve");

    // System views: sys.tables & INFORMATION_SCHEMA.TABLES
    let sys_tbls = client
        .batch("SELECT name FROM sys.tables WHERE name IN ('departments', 'employees') ORDER BY name ASC;")
        .await;
    sys_tbls.assert_no_errors("sys.tables");
    assert_eq!(
        sys_tbls.last_rows(),
        &[vec!["departments".to_string()], vec!["employees".to_string()]]
    );

    let info_tbls = client
        .batch(
            "SELECT TABLE_NAME, TABLE_TYPE FROM INFORMATION_SCHEMA.TABLES \
             WHERE TABLE_NAME IN ('departments', 'employees') ORDER BY TABLE_NAME ASC;",
        )
        .await;
    info_tbls.assert_no_errors("INFORMATION_SCHEMA.TABLES");
    assert_eq!(
        info_tbls.last_rows(),
        &[
            vec!["departments".to_string(), "BASE TABLE".to_string()],
            vec!["employees".to_string(), "BASE TABLE".to_string()],
        ]
    );

    // DBCC CHECKDB
    let checkdb = client.batch("DBCC CHECKDB;").await;
    checkdb.assert_no_errors("DBCC CHECKDB");
    assert_eq!(checkdb.last_rows().len(), 1);
    assert_eq!(checkdb.last_rows()[0].last().map(|s| s.as_str()), Some("OK"));

    drop(client);
    srv.shutdown_clean().await;
}

// ============================================================================
// TEST E: Stored Procedures, Triggers, TRY/CATCH & TDS RPC (0x03)
// ============================================================================

#[tokio::test]
async fn e2e_test_e_stored_procedures_triggers_try_catch_and_tds_rpc() {
    let dir = TempDirGuard::new("test_e_proc_rpc");
    let srv = LiveServer::start(dir.path(), Some("ProcPass#2026")).await;
    let mut client = TdsClient::connect_and_login(srv.addr, "sa", "ProcPass#2026", "master").await;

    // Create orders + audit table + AFTER INSERT trigger
    client
        .batch(
            "CREATE TABLE orders (order_id INT PRIMARY KEY, amount INT NOT NULL); \
             CREATE TABLE order_audit (event_type VARCHAR(20), order_id INT, amount INT);",
        )
        .await
        .assert_no_errors("create orders & audit");

    client
        .batch(
            "CREATE TRIGGER dbo.trg_orders_after_ins ON dbo.orders AFTER INSERT AS \
             BEGIN \
                INSERT INTO order_audit (event_type, order_id, amount) \
                SELECT 'AFTER_INS', order_id, amount FROM inserted; \
             END",
        )
        .await
        .assert_no_errors("create AFTER INSERT trigger");

    // Create Stored Procedure with input params + OUTPUT params + BEGIN TRY/CATCH + RETURN
    client
        .batch(
            "CREATE PROCEDURE dbo.usp_RecordOrder \
                @order_id INT, \
                @amount INT, \
                @status_code INT OUTPUT, \
                @err_msg VARCHAR(200) OUTPUT \
             AS \
             BEGIN \
                BEGIN TRY \
                    IF @amount <= 0 \
                        THROW 51001, 'Amount must be positive', 1; \
                    INSERT INTO orders (order_id, amount) VALUES (@order_id, @amount); \
                    SET @status_code = 200; \
                    SET @err_msg = 'OK'; \
                    RETURN 7; \
                END TRY \
                BEGIN CATCH \
                    SET @status_code = ERROR_NUMBER(); \
                    SET @err_msg = ERROR_MESSAGE(); \
                    RETURN -1; \
                END CATCH \
             END",
        )
        .await
        .assert_no_errors("create stored procedure");

    // 1. Invoke via SQL EXEC (success path -> fires trigger)
    let exec_ok = client
        .batch(
            "DECLARE @st INT, @msg VARCHAR(200), @rc INT; \
             EXEC @rc = dbo.usp_RecordOrder @order_id = 101, @amount = 250, @status_code = @st OUTPUT, @err_msg = @msg OUTPUT; \
             SELECT @rc AS rc, @st AS st, @msg AS msg;",
        )
        .await;
    exec_ok.assert_no_errors("SQL EXEC success");
    assert_eq!(
        exec_ok.last_rows(),
        &[vec!["7".to_string(), "200".to_string(), "OK".to_string()]]
    );

    // 2. Invoke via SQL EXEC (TRY/CATCH error path)
    let exec_catch = client
        .batch(
            "DECLARE @st INT, @msg VARCHAR(200), @rc INT; \
             EXEC @rc = dbo.usp_RecordOrder @order_id = 102, @amount = -10, @status_code = @st OUTPUT, @err_msg = @msg OUTPUT; \
             SELECT @rc AS rc, @st AS st, @msg AS msg;",
        )
        .await;
    exec_catch.assert_no_errors("SQL EXEC TRY/CATCH");
    assert_eq!(
        exec_catch.last_rows(),
        &[vec![
            "-1".to_string(),
            "51001".to_string(),
            "Amount must be positive".to_string()
        ]]
    );

    // 3. Invoke TDS RPC (0x03): sp_executesql with input + OUTPUT param
    let rpc_execsql = RpcRequest {
        headers: AllHeaders {
            transaction_descriptor: [0u8; 8],
            outstanding_request_count: 1,
            total_length: 22,
        },
        proc: RpcProc::Special(SpecialProcId::SpExecuteSql),
        option_flags: 0,
        params: vec![
            RpcParam {
                name: String::new(),
                status_flags: 0,
                sql_type: SqlType::NVarChar { max: Some(4000) },
                value: SqlValue::String(
                    "SET @out_val = @x * 10; SELECT @x + 5 AS computed;".into(),
                ),
            },
            RpcParam {
                name: String::new(),
                status_flags: 0,
                sql_type: SqlType::NVarChar { max: Some(4000) },
                value: SqlValue::String("@x INT, @out_val INT OUTPUT".into()),
            },
            RpcParam {
                name: "@x".into(),
                status_flags: 0,
                sql_type: SqlType::Int,
                value: SqlValue::I32(9),
            },
            RpcParam {
                name: "@out_val".into(),
                status_flags: PARAM_STATUS_BY_REF,
                sql_type: SqlType::Int,
                value: SqlValue::Null,
            },
        ],
    };
    let rpc_res1 = client.rpc(&rpc_execsql).await;
    rpc_res1.assert_no_errors("TDS RPC sp_executesql");
    assert_eq!(rpc_res1.last_rows(), &[vec!["14".to_string()]]);
    assert_eq!(rpc_res1.return_status, Some(0));
    assert!(
        rpc_res1
            .return_values
            .iter()
            .any(|rv| rv.name == "@out_val" && rv.value == "90"),
        "expected RETURNVALUE @out_val = 90, got {:?}",
        rpc_res1.return_values
    );
    assert!(
        rpc_res1.dones.iter().any(|d| d.token == TOKEN_DONEPROC),
        "expected DONEPROC token"
    );

    // 4. Invoke TDS RPC (0x03): user stored procedure dbo.usp_RecordOrder with OUTPUT params
    let rpc_user_proc = RpcRequest {
        headers: AllHeaders {
            transaction_descriptor: [0u8; 8],
            outstanding_request_count: 1,
            total_length: 22,
        },
        proc: RpcProc::Named("dbo.usp_RecordOrder".into()),
        option_flags: 0,
        params: vec![
            RpcParam {
                name: "@order_id".into(),
                status_flags: 0,
                sql_type: SqlType::Int,
                value: SqlValue::I32(202),
            },
            RpcParam {
                name: "@amount".into(),
                status_flags: 0,
                sql_type: SqlType::Int,
                value: SqlValue::I32(450),
            },
            RpcParam {
                name: "@status_code".into(),
                status_flags: PARAM_STATUS_BY_REF,
                sql_type: SqlType::Int,
                value: SqlValue::Null,
            },
            RpcParam {
                name: "@err_msg".into(),
                status_flags: PARAM_STATUS_BY_REF,
                sql_type: SqlType::VarChar { max: Some(200) },
                value: SqlValue::Null,
            },
        ],
    };
    let rpc_res2 = client.rpc(&rpc_user_proc).await;
    rpc_res2.assert_no_errors("TDS RPC user proc");
    assert_eq!(rpc_res2.return_status, Some(7));
    assert!(
        rpc_res2
            .return_values
            .iter()
            .any(|rv| rv.name == "@status_code" && rv.value == "200"),
        "expected @status_code=200, got {:?}",
        rpc_res2.return_values
    );
    assert!(
        rpc_res2
            .return_values
            .iter()
            .any(|rv| rv.name == "@err_msg" && rv.value == "OK"),
        "expected @err_msg=OK, got {:?}",
        rpc_res2.return_values
    );

    // Verify AFTER INSERT trigger wrote audit rows for BOTH SQL EXEC (101) and TDS RPC (202)
    let audit = client
        .batch("SELECT event_type, order_id, amount FROM order_audit ORDER BY order_id ASC;")
        .await;
    audit.assert_no_errors("select order_audit");
    assert_eq!(
        audit.last_rows(),
        &[
            vec!["AFTER_INS".to_string(), "101".to_string(), "250".to_string()],
            vec!["AFTER_INS".to_string(), "202".to_string(), "450".to_string()],
        ]
    );

    drop(client);
    srv.shutdown_clean().await;
}

// ============================================================================
// TEST G: Full Restart Persistence (Tables, Rows, Indexes, Procs, Triggers, Logins)
// ============================================================================

#[tokio::test]
async fn e2e_test_g_restart_persistence() {
    let dir = TempDirGuard::new("test_g_restart");

    // Phase 1: Boot server, populate schema, rows, index, proc, trigger, custom login, then shut down
    {
        let srv = LiveServer::start(dir.path(), Some("RestartPass#1")).await;
        let mut client =
            TdsClient::connect_and_login(srv.addr, "sa", "RestartPass#1", "master").await;

        client
            .batch("CREATE LOGIN persist_user WITH PASSWORD = 'CustomUser#2026';")
            .await
            .assert_no_errors("CREATE LOGIN persist_user");

        client
            .batch("CREATE DATABASE PersistDB;")
            .await
            .assert_no_errors("CREATE DATABASE PersistDB");
        client
            .batch("USE PersistDB;")
            .await
            .assert_no_errors("USE PersistDB");

        client
            .batch(
                "CREATE TABLE products (id INT PRIMARY KEY, sku VARCHAR(30) NOT NULL, qty INT); \
                 CREATE TABLE product_events (sku VARCHAR(30), qty INT); \
                 CREATE INDEX IX_products_sku ON products (sku); \
                 INSERT INTO products VALUES (1, 'SKU-A', 10), (2, 'SKU-B', 25);",
            )
            .await
            .assert_no_errors("create tables, index, rows");

        client
            .batch(
                "CREATE PROCEDURE dbo.usp_GetQty @sku VARCHAR(30) AS \
                 BEGIN \
                    SELECT id, qty FROM products WHERE sku = @sku; \
                 END",
            )
            .await
            .assert_no_errors("create proc");

        client
            .batch(
                "CREATE TRIGGER dbo.trg_products_ins ON dbo.products AFTER INSERT AS \
                 BEGIN \
                    INSERT INTO product_events (sku, qty) SELECT sku, qty FROM inserted; \
                 END",
            )
            .await
            .assert_no_errors("create trigger");

        // Trigger fires once before restart
        client
            .batch("INSERT INTO products VALUES (3, 'SKU-C', 40);")
            .await
            .assert_no_errors("insert pre-restart");

        drop(client);
        srv.shutdown_clean().await;
    }

    // Phase 2: Reopen Engine::open(same_dir) + brand-new TdsServer on fresh port
    {
        let srv = LiveServer::start(dir.path(), None).await;

        // 1. Custom login persisted across restart!
        let mut custom_client =
            TdsClient::connect_and_login(srv.addr, "persist_user", "CustomUser#2026", "master")
                .await;
        let who = custom_client.batch("SELECT SUSER_SNAME();").await;
        who.assert_no_errors("custom login query");
        assert_eq!(who.last_rows(), &[vec!["persist_user".to_string()]]);
        drop(custom_client);

        // 2. Reconnect as sa with persisted password (NOT reset!) and verify everything in PersistDB
        let mut client =
            TdsClient::connect_and_login(srv.addr, "sa", "RestartPass#1", "PersistDB").await;

        let rows = client
            .batch("SELECT id, sku, qty FROM products ORDER BY id ASC;")
            .await;
        rows.assert_no_errors("persisted rows");
        assert_eq!(
            rows.last_rows(),
            &[
                vec!["1".to_string(), "SKU-A".to_string(), "10".to_string()],
                vec!["2".to_string(), "SKU-B".to_string(), "25".to_string()],
                vec!["3".to_string(), "SKU-C".to_string(), "40".to_string()],
            ]
        );

        // Verify persisted index metadata in sys.indexes + index-backed query
        let idx = client
            .batch("SELECT name FROM sys.indexes WHERE name = 'IX_products_sku';")
            .await;
        idx.assert_no_errors("sys.indexes persisted");
        assert_eq!(idx.last_rows(), &[vec!["IX_products_sku".to_string()]]);

        // Verify persisted stored procedure executes cleanly
        let proc_out = client.batch("EXEC dbo.usp_GetQty @sku = 'SKU-B';").await;
        proc_out.assert_no_errors("persisted proc");
        assert_eq!(proc_out.last_rows(), &[vec!["2".to_string(), "25".to_string()]]);

        // Verify persisted trigger STILL fires on a post-restart INSERT
        client
            .batch("INSERT INTO products VALUES (4, 'SKU-D', 99);")
            .await
            .assert_no_errors("post-restart insert");
        let events = client
            .batch("SELECT sku, qty FROM product_events ORDER BY sku ASC;")
            .await;
        events.assert_no_errors("trigger events after restart");
        assert_eq!(
            events.last_rows(),
            &[
                vec!["SKU-C".to_string(), "40".to_string()],
                vec!["SKU-D".to_string(), "99".to_string()],
            ]
        );

        drop(client);
        srv.shutdown_clean().await;
    }
}

// ============================================================================
// TEST C & H: Backup & Restore (.bak MTF Round-Trip into Fresh Target Server)
// ============================================================================

#[tokio::test]
async fn e2e_test_c_h_backup_and_restore_mtf_roundtrip() {
    let src_dir = TempDirGuard::new("test_ch_src");
    let dst_dir = TempDirGuard::new("test_ch_dst");
    let bak_path = src_dir.path().join("sales_full.bak");
    let bak_sql_path = bak_path.to_string_lossy().replace('\'', "''");

    // Source server: create DB, schema, data, view, run BACKUP + HEADERONLY/FILELISTONLY/VERIFYONLY
    {
        let src_srv = LiveServer::start(src_dir.path(), Some("BakPass#2026")).await;
        let mut client =
            TdsClient::connect_and_login(src_srv.addr, "sa", "BakPass#2026", "master").await;

        client
            .batch("CREATE DATABASE SalesBakDB;")
            .await
            .assert_no_errors("CREATE DATABASE SalesBakDB");
        client
            .batch("USE SalesBakDB;")
            .await
            .assert_no_errors("USE SalesBakDB");
        client
            .batch(
                "CREATE TABLE invoices (inv_id INT PRIMARY KEY, customer VARCHAR(50), total INT); \
                 INSERT INTO invoices VALUES (1, 'Acme', 1200), (2, 'Globex', 3400), (3, 'Initech', 560); \
                 CREATE VIEW v_big_invoices AS SELECT inv_id, customer, total FROM invoices WHERE total >= 1000;",
            )
            .await
            .assert_no_errors("populate SalesBakDB");

        client
            .batch(&format!(
                "BACKUP DATABASE SalesBakDB TO DISK = '{}' WITH COMPRESSION, CHECKSUM, INIT;",
                bak_sql_path
            ))
            .await
            .assert_no_errors("BACKUP DATABASE");

        // Verify real MTF 1.0 binary file on disk starts with TAPE header magic
        let bak_bytes = std::fs::read(&bak_path).expect("read .bak file");
        assert!(bak_bytes.len() > 64, "backup file must be non-empty");
        assert_eq!(&bak_bytes[0..4], b"TAPE", "backup must start with MTF TAPE DBLK");

        // RESTORE HEADERONLY
        let hdr = client
            .batch(&format!("RESTORE HEADERONLY FROM DISK = '{}';", bak_sql_path))
            .await;
        hdr.assert_no_errors("RESTORE HEADERONLY");
        assert_eq!(hdr.last_rows().len(), 1);
        // BAK: HEADERONLY has SQL Server's column layout: DatabaseName=[9], Compressed=[4], IsSingleUser=[37], HasBackupChecksums=[38]
        assert_eq!(hdr.last_rows()[0][9], "SalesBakDB");
        assert_eq!(hdr.last_rows()[0][4], "true"); // Compressed
        assert_eq!(hdr.last_rows()[0][38], "true"); // HasBackupChecksums

        // RESTORE FILELISTONLY
        let fl = client
            .batch(&format!("RESTORE FILELISTONLY FROM DISK = '{}';", bak_sql_path))
            .await;
        fl.assert_no_errors("RESTORE FILELISTONLY");
        assert!(!fl.last_rows().is_empty(), "FILELISTONLY must return file entries");

        // RESTORE VERIFYONLY
        let ver = client
            .batch(&format!("RESTORE VERIFYONLY FROM DISK = '{}';", bak_sql_path))
            .await;
        ver.assert_no_errors("RESTORE VERIFYONLY");
        // BAK: VERIFYONLY returns no result set (like SQL Server): success is "no errors"
        assert!(ver.last_rows().is_empty());

        drop(client);
        src_srv.shutdown_clean().await;
    }

    // Fresh target server & fresh data directory: RESTORE DATABASE into new DB name & query/mutate it!
    {
        let dst_srv = LiveServer::start(dst_dir.path(), Some("DstPass#2026")).await;
        let mut client =
            TdsClient::connect_and_login(dst_srv.addr, "sa", "DstPass#2026", "master").await;

        client
            .batch(&format!(
                "RESTORE DATABASE SalesRestored FROM DISK = '{}' WITH REPLACE, RECOVERY;",
                bak_sql_path
            ))
            .await
            .assert_no_errors("RESTORE DATABASE on fresh server");

        client
            .batch("USE SalesRestored;")
            .await
            .assert_no_errors("USE SalesRestored");

        let restored_rows = client
            .batch("SELECT inv_id, customer, total FROM invoices ORDER BY inv_id ASC;")
            .await;
        restored_rows.assert_no_errors("query restored table");
        assert_eq!(
            restored_rows.last_rows(),
            &[
                vec!["1".to_string(), "Acme".to_string(), "1200".to_string()],
                vec!["2".to_string(), "Globex".to_string(), "3400".to_string()],
                vec!["3".to_string(), "Initech".to_string(), "560".to_string()],
            ]
        );

        let restored_view = client
            .batch("SELECT inv_id, customer FROM v_big_invoices ORDER BY inv_id ASC;")
            .await;
        restored_view.assert_no_errors("query restored view");
        assert_eq!(
            restored_view.last_rows(),
            &[
                vec!["1".to_string(), "Acme".to_string()],
                vec!["2".to_string(), "Globex".to_string()],
            ]
        );

        // Verify subsequent INSERT + SELECT works on restored database
        client
            .batch("INSERT INTO invoices VALUES (4, 'Umbrella', 9900);")
            .await
            .assert_no_errors("post-restore INSERT");
        let after_ins = client
            .batch("SELECT COUNT(*), SUM(total) FROM invoices;")
            .await;
        after_ins.assert_no_errors("post-restore SELECT");
        assert_eq!(
            after_ins.last_rows(),
            &[vec!["4".to_string(), "15060".to_string()]]
        );

        drop(client);
        dst_srv.shutdown_clean().await;
    }
}

// ============================================================================
// TEST J: Concurrency, ACID Rollback/Savepoint on Disk, & WAL Crash Recovery
// ============================================================================

#[tokio::test]
async fn e2e_test_j_concurrency_acid_rollback_savepoint_and_crash_recovery() {
    let dir = TempDirGuard::new("test_j_acid_crash");

    // Part 1 & 2: Concurrent TCP TDS sessions + ACID SAVEPOINT / ROLLBACK
    {
        let srv = LiveServer::start(dir.path(), Some("AcidPass#2026")).await;
        let addr = srv.addr;

        // Setup tables over TCP TDS
        {
            let mut setup = TdsClient::connect_and_login(addr, "sa", "AcidPass#2026", "master").await;
            setup
                .batch(
                    "CREATE TABLE conc_items (id INT PRIMARY KEY, worker INT); \
                     CREATE TABLE ledger (id INT PRIMARY KEY, balance INT); \
                     INSERT INTO ledger VALUES (1, 1000), (2, 500);",
                )
                .await
                .assert_no_errors("setup tables");
        }

        // 4 concurrent TCP TDS client sessions inserting disjoint keys & querying simultaneously
        let mut handles = Vec::new();
        for worker in 0..4i32 {
            handles.push(tokio::spawn(async move {
                let mut c = TdsClient::connect_and_login(addr, "sa", "AcidPass#2026", "master").await;
                for i in 1..=10i32 {
                    let id = worker * 100 + i;
                    let r = c
                        .batch(&format!("INSERT INTO conc_items VALUES ({}, {});", id, worker))
                        .await;
                    r.assert_no_errors("concurrent insert");
                }
                let q = c.batch("SELECT COUNT(*) FROM conc_items;").await;
                q.assert_no_errors("concurrent select");
                let cnt: usize = q.last_rows()[0][0].parse().expect("parse count");
                assert!(cnt >= 10, "worker must see at least its own 10 rows");
            }));
        }
        for h in handles {
            h.await.expect("concurrent worker task panicked");
        }

        let mut client = TdsClient::connect_and_login(addr, "sa", "AcidPass#2026", "master").await;
        let conc_cnt = client.batch("SELECT COUNT(*) FROM conc_items;").await;
        conc_cnt.assert_no_errors("verify concurrent count");
        assert_eq!(conc_cnt.last_rows(), &[vec!["40".to_string()]]);

        // ACID SAVE TRAN + ROLLBACK TRAN sp + COMMIT
        client
            .batch(
                "BEGIN TRAN; \
                 UPDATE ledger SET balance = 1200 WHERE id = 1; \
                 SAVE TRAN sp_keep; \
                 UPDATE ledger SET balance = 0 WHERE id = 1; \
                 INSERT INTO ledger VALUES (99, 9999); \
                 ROLLBACK TRAN sp_keep; \
                 COMMIT;",
            )
            .await
            .assert_no_errors("savepoint partial rollback");

        // Full ROLLBACK undoes INSERT, UPDATE, and DELETE
        client
            .batch(
                "BEGIN TRAN; \
                 UPDATE ledger SET balance = 7777 WHERE id = 1; \
                 DELETE FROM ledger WHERE id = 2; \
                 INSERT INTO ledger VALUES (55, 555); \
                 ROLLBACK;",
            )
            .await
            .assert_no_errors("full rollback");

        let check_mem = client
            .batch("SELECT id, balance FROM ledger ORDER BY id ASC;")
            .await;
        check_mem.assert_no_errors("check ledger after rollbacks");
        assert_eq!(
            check_mem.last_rows(),
            &[
                vec!["1".to_string(), "1200".to_string()],
                vec!["2".to_string(), "500".to_string()],
            ]
        );

        drop(client);
        srv.shutdown_clean().await;
    }

    // Verify rollback truly undid disk writes across restart + simulate abrupt crash in caswal.log
    {
        let mut cat = CatalogManager::open(dir.path()).expect("reopen catalog");
        let sk = cat
            .storage_key_for("master", "dbo", "ledger")
            .expect("ledger storage key");

        // Verify on-disk storage has ONLY the 2 committed rows before crash injection
        let disk_rows = cat.storage_ref().scan_rows(&sk).expect("scan disk rows");
        assert_eq!(
            disk_rows.len(),
            2,
            "rolled-back rows must not exist on disk"
        );

        let mut wal = WalManager::open(dir.path().join("caswal.log")).expect("open caswal.log");

        // Crash Case 1: Committed txn 8001 in WAL (not yet flushed to data page -> REDO must replay it)
        let committed_row =
            serde_json::to_vec(&vec![SqlValue::I32(8001), SqlValue::I32(888)]).unwrap();
        wal.append(8001, WalRecordType::Begin).unwrap();
        wal.append(
            8001,
            WalRecordType::Insert {
                table: sk.clone(),
                data: committed_row,
                rid: None,
            },
        )
        .unwrap();
        wal.append(8001, WalRecordType::Commit).unwrap();

        // Crash Case 2: Uncommitted txn 9001 dirty-written to data page + WAL without Commit (-> UNDO must remove it)
        let uncommitted_row =
            serde_json::to_vec(&vec![SqlValue::I32(9001), SqlValue::I32(999)]).unwrap();
        cat.storage()
            .insert_row(&sk, uncommitted_row.clone())
            .expect("inject dirty page row");
        cat.storage().checkpoint().expect("flush dirty page");
        wal.append(9001, WalRecordType::Begin).unwrap();
        wal.append(
            9001,
            WalRecordType::Insert {
                table: sk,
                data: uncommitted_row,
                rid: None,
            },
        )
        .unwrap();
        wal.flush().unwrap();
    }

    // Reopen Engine::open(dir) -> automatic ARIES-style WAL crash recovery runs on startup!
    {
        let srv = LiveServer::start(dir.path(), None).await;
        let mut client =
            TdsClient::connect_and_login(srv.addr, "sa", "AcidPass#2026", "master").await;

        let recovered = client
            .batch("SELECT id, balance FROM ledger ORDER BY id ASC;")
            .await;
        recovered.assert_no_errors("query after crash recovery");
        assert_eq!(
            recovered.last_rows(),
            &[
                vec!["1".to_string(), "1200".to_string()],
                vec!["2".to_string(), "500".to_string()],
                vec!["8001".to_string(), "888".to_string()],
            ],
            "committed txn 8001 must survive via WAL redo and uncommitted txn 9001 must be undone"
        );

        // Give any background tasks a brief yield before clean shutdown
        tokio::time::sleep(Duration::from_millis(10)).await;
        drop(client);
        srv.shutdown_clean().await;
    }
}
