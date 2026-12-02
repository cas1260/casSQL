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
    RpcProc, RpcRequest, SpecialProcId, DONE_ERROR, ENVCHANGE_DATABASE, ENVCHANGE_PACKET_SIZE,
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
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .collect();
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
                pos += len;
                resp.env_changes.push(TdsEnvChange {
                    env_type,
                    new_val_len,
                });
            }
            TOKEN_LOGINACK => {
                let len = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
                pos += 2 + len;
                resp.login_ack = true;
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
            PreLoginVersion::SQL_SERVER_2022,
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
        let mut payload = encode_all_headers([0u8; 8], 1);
        for u in sql.encode_utf16() {
            payload.extend_from_slice(&u.to_le_bytes());
        }
        write_packet_async(&mut self.stream, PacketType::SqlBatch as u8, &payload)
            .await
            .expect("write SqlBatch");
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
        assert_eq!(pre.version, Some(PreLoginVersion::SQL_SERVER_2022));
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
