use cassql_core::{CasError, CasResult};
use tracing::debug;

/// MS-TDS version constants (MS-TDS 2.2.6.4).
pub const TDS_7_1: u32 = 0x7100_0000;
pub const TDS_7_1_REV1: u32 = 0x7100_0001;
pub const TDS_7_2: u32 = 0x7209_0002;
pub const TDS_7_3A: u32 = 0x730A_0003;
pub const TDS_7_3B: u32 = 0x730B_0003;
pub const TDS_7_4: u32 = 0x7400_0004;
pub const TDS_8_0: u32 = 0x0800_0000;

/// Default SQL Server collation bytes (`SQL_Latin1_General_CP1_CI_AS`).
pub const DEFAULT_COLLATION: [u8; 5] = [0x09, 0x04, 0xD0, 0x00, 0x34];

/// Minimum LOGIN7 header length for TDS 7.1 (up through `ibAtchDBFile`/`cchAtchDBFile`).
const LOGIN7_MIN_HEADER_LEN: usize = 86;
/// Extended LOGIN7 header length for TDS 7.2+ (adds `ibChangePassword`/`cchChangePassword` + `cbSSPILong`).
const LOGIN7_EXT_HEADER_LEN: usize = 94;

/// ENVCHANGE token type byte (`0xE3`).
pub const TOKEN_ENVCHANGE: u8 = 0xE3;
/// LOGINACK token type byte (`0xAD`).
pub const TOKEN_LOGINACK: u8 = 0xAD;

/// ENVCHANGE sub-types (MS-TDS 2.2.7.9).
pub const ENVCHANGE_DATABASE: u8 = 1;
pub const ENVCHANGE_LANGUAGE: u8 = 2;
pub const ENVCHANGE_PACKET_SIZE: u8 = 4;
pub const ENVCHANGE_SQL_COLLATION: u8 = 7;
pub const ENVCHANGE_BEGIN_TRAN: u8 = 8;
pub const ENVCHANGE_COMMIT_TRAN: u8 = 9;
pub const ENVCHANGE_ROLLBACK_TRAN: u8 = 10;

/// Negotiate a supported TDS version from the client's requested version.
/// Supports TDS 7.1 through 7.4 and TDS 8.0 (`0x08000000`).
pub fn negotiate_tds_version(client_version: u32) -> CasResult<u32> {
    match client_version {
        TDS_8_0 => Ok(TDS_8_0),
        TDS_7_4 => Ok(TDS_7_4),
        TDS_7_3B => Ok(TDS_7_3B),
        TDS_7_3A => Ok(TDS_7_3A),
        TDS_7_2 => Ok(TDS_7_2),
        TDS_7_1_REV1 => Ok(TDS_7_1_REV1),
        TDS_7_1 => Ok(TDS_7_1),
        v if (TDS_7_1..=TDS_7_4).contains(&v) => Ok(v),
        v if v > TDS_7_4 && (v >> 24) == 0x74 => Ok(TDS_7_4),
        other => Err(CasError::Protocol(format!(
            "unsupported TDS version: 0x{:08X}",
            other
        ))),
    }
}

/// Complete parsed MS-TDS LOGIN7 request (MS-TDS 2.2.6.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Login7Request {
    pub length: u32,
    pub tds_version: u32,
    pub packet_size: u32,
    pub client_prog_ver: u32,
    pub client_pid: u32,
    pub connection_id: u32,
    pub option_flags1: u8,
    pub option_flags2: u8,
    pub type_flags: u8,
    pub option_flags3: u8,
    pub client_time_zone: i32,
    pub client_lcid: u32,
    pub host_name: String,
    pub username: String,
    pub password: String,
    pub app_name: String,
    pub server_name: String,
    pub clt_int_name: String,
    pub language: String,
    pub database: String,
    pub client_id: [u8; 6],
    pub sspi: Vec<u8>,
    pub attach_db_file: String,
    pub change_password: String,
    pub extension: Vec<u8>,
}

impl Default for Login7Request {
    fn default() -> Self {
        Self {
            length: 0,
            tds_version: TDS_7_4,
            packet_size: 4096,
            client_prog_ver: 0x0700_0000,
            client_pid: 0,
            connection_id: 0,
            option_flags1: 0,
            option_flags2: 0,
            type_flags: 0,
            option_flags3: 0,
            client_time_zone: 0,
            client_lcid: 0x0000_0409,
            host_name: String::new(),
            username: String::new(),
            password: String::new(),
            app_name: String::new(),
            server_name: String::new(),
            clt_int_name: String::new(),
            language: String::new(),
            database: String::new(),
            client_id: [0u8; 6],
            sspi: Vec::new(),
            attach_db_file: String::new(),
            change_password: String::new(),
            extension: Vec::new(),
        }
    }
}

/// Obfuscate a plaintext password for MS-TDS LOGIN7:
/// UTF-16LE bytes, swap nibbles of each byte, then XOR every byte with `0xA5`.
pub fn encode_password(pw: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(pw.len() * 2);
    for cp in pw.encode_utf16() {
        for b in cp.to_le_bytes() {
            let swapped = b.rotate_left(4);
            out.push(swapped ^ 0xA5);
        }
    }
    out
}

/// De-obfuscate a raw MS-TDS LOGIN7 password byte slice:
/// for every byte `b`: `let x = b ^ 0xA5; x.rotate_left(4)`, then decode UTF-16LE.
pub fn decode_password(raw: &[u8]) -> String {
    let mut decoded = Vec::with_capacity(raw.len());
    for &b in raw {
        let x = b ^ 0xA5;
        decoded.push(x.rotate_left(4));
    }
    decode_utf16le(&decoded)
}

fn decode_utf16le(bytes: &[u8]) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for &chunk in bytes.as_chunks::<2>().0 {
        units.push(u16::from_le_bytes(chunk));
    }
    String::from_utf16_lossy(&units)
}

fn read_u16_le(data: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([data[off], data[off + 1]])
}

fn read_u32_le(data: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
}

fn read_var_utf16(data: &[u8], ib: usize, cch: usize, field_name: &str) -> CasResult<String> {
    if cch == 0 {
        return Ok(String::new());
    }
    let byte_len = cch
        .checked_mul(2)
        .ok_or_else(|| CasError::Protocol(format!("Login7 {} length overflow", field_name)))?;
    let end = ib
        .checked_add(byte_len)
        .ok_or_else(|| CasError::Protocol(format!("Login7 {} offset overflow", field_name)))?;
    if end > data.len() {
        return Err(CasError::Protocol(format!(
            "Login7 {} out of bounds: offset={}, cch={}, total={}",
            field_name,
            ib,
            cch,
            data.len()
        )));
    }
    Ok(decode_utf16le(&data[ib..end]))
}

fn read_var_password(data: &[u8], ib: usize, cch: usize, field_name: &str) -> CasResult<String> {
    if cch == 0 {
        return Ok(String::new());
    }
    let byte_len = cch
        .checked_mul(2)
        .ok_or_else(|| CasError::Protocol(format!("Login7 {} length overflow", field_name)))?;
    let end = ib
        .checked_add(byte_len)
        .ok_or_else(|| CasError::Protocol(format!("Login7 {} offset overflow", field_name)))?;
    if end > data.len() {
        return Err(CasError::Protocol(format!(
            "Login7 {} out of bounds: offset={}, cch={}, total={}",
            field_name,
            ib,
            cch,
            data.len()
        )));
    }
    Ok(decode_password(&data[ib..end]))
}

fn read_var_bytes(data: &[u8], ib: usize, cb: usize, field_name: &str) -> CasResult<Vec<u8>> {
    if cb == 0 {
        return Ok(Vec::new());
    }
    let end = ib
        .checked_add(cb)
        .ok_or_else(|| CasError::Protocol(format!("Login7 {} offset overflow", field_name)))?;
    if end > data.len() {
        return Err(CasError::Protocol(format!(
            "Login7 {} out of bounds: offset={}, cb={}, total={}",
            field_name,
            ib,
            cb,
            data.len()
        )));
    }
    Ok(data[ib..end].to_vec())
}

/// Parse a complete MS-TDS LOGIN7 packet payload (supports TDS 7.1..7.4 and TDS 8.0).
pub fn parse_login7(data: &[u8]) -> CasResult<Login7Request> {
    if data.len() < LOGIN7_MIN_HEADER_LEN {
        return Err(CasError::Protocol(format!(
            "Login7 payload too short: {} bytes (minimum {})",
            data.len(),
            LOGIN7_MIN_HEADER_LEN
        )));
    }

    let length = read_u32_le(data, 0);
    let tds_version = read_u32_le(data, 4);
    let packet_size = read_u32_le(data, 8);
    let client_prog_ver = read_u32_le(data, 12);
    let client_pid = read_u32_le(data, 16);
    let connection_id = read_u32_le(data, 20);
    let option_flags1 = data[24];
    let option_flags2 = data[25];
    let type_flags = data[26];
    let option_flags3 = data[27];
    let client_time_zone = i32::from_le_bytes([data[28], data[29], data[30], data[31]]);
    let client_lcid = read_u32_le(data, 32);

    // Variable offset/length table starting at byte 36 (MS-TDS 2.2.6.4):
    let ib_host = read_u16_le(data, 36) as usize;
    let cch_host = read_u16_le(data, 38) as usize;
    let ib_user = read_u16_le(data, 40) as usize;
    let cch_user = read_u16_le(data, 42) as usize;
    let ib_pass = read_u16_le(data, 44) as usize;
    let cch_pass = read_u16_le(data, 46) as usize;
    let ib_app = read_u16_le(data, 48) as usize;
    let cch_app = read_u16_le(data, 50) as usize;
    let ib_server = read_u16_le(data, 52) as usize;
    let cch_server = read_u16_le(data, 54) as usize;
    let ib_ext = read_u16_le(data, 56) as usize;
    let cb_ext = read_u16_le(data, 58) as usize;
    let ib_clt_int = read_u16_le(data, 60) as usize;
    let cch_clt_int = read_u16_le(data, 62) as usize;
    let ib_lang = read_u16_le(data, 64) as usize;
    let cch_lang = read_u16_le(data, 66) as usize;
    let ib_db = read_u16_le(data, 68) as usize;
    let cch_db = read_u16_le(data, 70) as usize;

    let mut client_id = [0u8; 6];
    client_id.copy_from_slice(&data[72..78]);

    let ib_sspi = read_u16_le(data, 78) as usize;
    let cb_sspi_short = read_u16_le(data, 80) as usize;
    let ib_attach_db = read_u16_le(data, 82) as usize;
    let cch_attach_db = read_u16_le(data, 84) as usize;

    // Determine whether the TDS 7.2+ extended header (offsets 86..94) is present.
    // Check both TDS version and that no earlier non-empty field starts before byte 94.
    let min_var_offset = [
        (ib_host, cch_host),
        (ib_user, cch_user),
        (ib_pass, cch_pass),
        (ib_app, cch_app),
        (ib_server, cch_server),
        (ib_ext, cb_ext),
        (ib_clt_int, cch_clt_int),
        (ib_lang, cch_lang),
        (ib_db, cch_db),
        (ib_sspi, cb_sspi_short),
        (ib_attach_db, cch_attach_db),
    ]
    .iter()
    .filter(|(_, len)| *len > 0)
    .map(|(off, _)| *off)
    .min()
    .unwrap_or(data.len());

    let is_tds_72_plus = tds_version == TDS_8_0 || tds_version >= TDS_7_2;
    let has_change_pw = is_tds_72_plus && data.len() >= 90 && min_var_offset >= 90;
    let has_sspi_long = is_tds_72_plus && data.len() >= LOGIN7_EXT_HEADER_LEN && min_var_offset >= LOGIN7_EXT_HEADER_LEN;

    let change_password = if has_change_pw {
        let ib_cpw = read_u16_le(data, 86) as usize;
        let cch_cpw = read_u16_le(data, 88) as usize;
        read_var_password(data, ib_cpw, cch_cpw, "ChangePassword")?
    } else {
        String::new()
    };

    let cb_sspi = if cb_sspi_short == 0xFFFF && has_sspi_long {
        read_u32_le(data, 90) as usize
    } else {
        cb_sspi_short
    };

    let host_name = read_var_utf16(data, ib_host, cch_host, "HostName")?;
    let username = read_var_utf16(data, ib_user, cch_user, "UserName")?;
    let password = read_var_password(data, ib_pass, cch_pass, "Password")?;
    let app_name = read_var_utf16(data, ib_app, cch_app, "AppName")?;
    let server_name = read_var_utf16(data, ib_server, cch_server, "ServerName")?;
    let extension = if (option_flags3 & 0x10) != 0 && cb_ext > 0 {
        read_var_bytes(data, ib_ext, cb_ext, "Extension")?
    } else {
        Vec::new()
    };
    let clt_int_name = read_var_utf16(data, ib_clt_int, cch_clt_int, "CltIntName")?;
    let language = read_var_utf16(data, ib_lang, cch_lang, "Language")?;
    let database = read_var_utf16(data, ib_db, cch_db, "Database")?;
    let sspi = read_var_bytes(data, ib_sspi, cb_sspi, "SSPI")?;
    let attach_db_file = read_var_utf16(data, ib_attach_db, cch_attach_db, "AttachDBFile")?;

    debug!(
        tds_version = format_args!("0x{:08X}", tds_version),
        username = %username,
        database = %database,
        app_name = %app_name,
        host_name = %host_name,
        packet_size,
        "parsed Login7 packet"
    );

    Ok(Login7Request {
        length,
        tds_version,
        packet_size,
        client_prog_ver,
        client_pid,
        connection_id,
        option_flags1,
        option_flags2,
        type_flags,
        option_flags3,
        client_time_zone,
        client_lcid,
        host_name,
        username,
        password,
        app_name,
        server_name,
        clt_int_name,
        language,
        database,
        client_id,
        sspi,
        attach_db_file,
        change_password,
        extension,
    })
}

/// Encode a `Login7Request` into MS-TDS LOGIN7 wire format (94-byte header + variable payload).
pub fn encode_login7(req: &Login7Request) -> Vec<u8> {
    let mut header = vec![0u8; LOGIN7_EXT_HEADER_LEN];
    let mut payload = Vec::new();

    let push_utf16 = |payload: &mut Vec<u8>, s: &str| -> (u16, u16) {
        let offset = (LOGIN7_EXT_HEADER_LEN + payload.len()) as u16;
        let units: Vec<u16> = s.encode_utf16().collect();
        for u in &units {
            payload.extend_from_slice(&u.to_le_bytes());
        }
        (offset, units.len() as u16)
    };

    let push_pw = |payload: &mut Vec<u8>, s: &str| -> (u16, u16) {
        let offset = (LOGIN7_EXT_HEADER_LEN + payload.len()) as u16;
        let enc = encode_password(s);
        let cch = (enc.len() / 2) as u16;
        payload.extend_from_slice(&enc);
        (offset, cch)
    };

    let push_bytes = |payload: &mut Vec<u8>, b: &[u8]| -> (u16, usize) {
        let offset = (LOGIN7_EXT_HEADER_LEN + payload.len()) as u16;
        payload.extend_from_slice(b);
        (offset, b.len())
    };

    let (ib_host, cch_host) = push_utf16(&mut payload, &req.host_name);
    let (ib_user, cch_user) = push_utf16(&mut payload, &req.username);
    let (ib_pass, cch_pass) = push_pw(&mut payload, &req.password);
    let (ib_app, cch_app) = push_utf16(&mut payload, &req.app_name);
    let (ib_server, cch_server) = push_utf16(&mut payload, &req.server_name);
    let (ib_ext, cb_ext) = push_bytes(&mut payload, &req.extension);
    let (ib_clt_int, cch_clt_int) = push_utf16(&mut payload, &req.clt_int_name);
    let (ib_lang, cch_lang) = push_utf16(&mut payload, &req.language);
    let (ib_db, cch_db) = push_utf16(&mut payload, &req.database);
    let (ib_sspi, cb_sspi) = push_bytes(&mut payload, &req.sspi);
    let (ib_attach, cch_attach) = push_utf16(&mut payload, &req.attach_db_file);
    let (ib_cpw, cch_cpw) = push_pw(&mut payload, &req.change_password);

    let total_len = (LOGIN7_EXT_HEADER_LEN + payload.len()) as u32;
    let opt3 = if !req.extension.is_empty() {
        req.option_flags3 | 0x10
    } else {
        req.option_flags3
    };

    header[0..4].copy_from_slice(&total_len.to_le_bytes());
    header[4..8].copy_from_slice(&req.tds_version.to_le_bytes());
    header[8..12].copy_from_slice(&req.packet_size.to_le_bytes());
    header[12..16].copy_from_slice(&req.client_prog_ver.to_le_bytes());
    header[16..20].copy_from_slice(&req.client_pid.to_le_bytes());
    header[20..24].copy_from_slice(&req.connection_id.to_le_bytes());
    header[24] = req.option_flags1;
    header[25] = req.option_flags2;
    header[26] = req.type_flags;
    header[27] = opt3;
    header[28..32].copy_from_slice(&req.client_time_zone.to_le_bytes());
    header[32..36].copy_from_slice(&req.client_lcid.to_le_bytes());

    let write_pair = |hdr: &mut [u8], pos: usize, a: u16, b: u16| {
        hdr[pos..pos + 2].copy_from_slice(&a.to_le_bytes());
        hdr[pos + 2..pos + 4].copy_from_slice(&b.to_le_bytes());
    };

    write_pair(&mut header, 36, ib_host, cch_host);
    write_pair(&mut header, 40, ib_user, cch_user);
    write_pair(&mut header, 44, ib_pass, cch_pass);
    write_pair(&mut header, 48, ib_app, cch_app);
    write_pair(&mut header, 52, ib_server, cch_server);
    write_pair(&mut header, 56, ib_ext, cb_ext as u16);
    write_pair(&mut header, 60, ib_clt_int, cch_clt_int);
    write_pair(&mut header, 64, ib_lang, cch_lang);
    write_pair(&mut header, 68, ib_db, cch_db);
    header[72..78].copy_from_slice(&req.client_id);

    if cb_sspi >= 0xFFFF {
        write_pair(&mut header, 78, ib_sspi, 0xFFFF);
        header[90..94].copy_from_slice(&(cb_sspi as u32).to_le_bytes());
    } else {
        write_pair(&mut header, 78, ib_sspi, cb_sspi as u16);
        header[90..94].copy_from_slice(&0u32.to_le_bytes());
    }
    write_pair(&mut header, 82, ib_attach, cch_attach);
    write_pair(&mut header, 86, ib_cpw, cch_cpw);

    header.extend_from_slice(&payload);
    header
}

/// LOGIN7 FeatureExt IDs (MS-TDS 2.2.6.4).
pub const FEATURE_JSONSUPPORT: u8 = 0x0D;
pub const FEATURE_VECTORSUPPORT: u8 = 0x0E;
const FEATURE_TERMINATOR: u8 = 0xFF;

/// P3: lists the FeatureExt options (`FeatureId`, `FeatureData`) of a LOGIN7 payload.
/// `Extension` holds `ibFeatureExtLong` (DWORD offset from the start of LOGIN7). Never fails: a
/// truncated/garbled block just ends the list, so unknown features can't break the login.
pub fn parse_login7_feature_ext(data: &[u8], extension: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    if extension.len() < 4 {
        return out;
    }
    let mut pos = read_u32_le(extension, 0) as usize;
    while pos < data.len() && data[pos] != FEATURE_TERMINATOR {
        let id = data[pos];
        if pos + 5 > data.len() {
            break;
        }
        let len = read_u32_le(data, pos + 1) as usize;
        let start = pos + 5;
        let Some(end) = start.checked_add(len).filter(|e| *e <= data.len()) else {
            break;
        };
        out.push((id, data[start..end].to_vec()));
        pos = end;
    }
    out
}

/// Backward-compatible helper returning `(username, password)` from a LOGIN7 payload.
pub fn parse_login7_username_password(data: &[u8]) -> (String, String) {
    match parse_login7(data) {
        Ok(req) => (req.username, req.password),
        Err(_) => ("sa".into(), String::new()),
    }
}

fn push_b_varchar(buf: &mut Vec<u8>, s: &str) {
    let units: Vec<u16> = s.encode_utf16().take(255).collect();
    buf.push(units.len() as u8);
    for u in units {
        buf.extend_from_slice(&u.to_le_bytes());
    }
}

fn push_b_varbyte(buf: &mut Vec<u8>, b: &[u8]) {
    let len = b.len().min(255);
    buf.push(len as u8);
    buf.extend_from_slice(&b[..len]);
}

/// Encode a LOGINACK (`0xAD`) token with exact MS-TDS wire layout:
/// - `length: u16 LE` = byte count AFTER the 2-byte length field (`buf.len() - start - 2`)
/// - `interface: u8` (`0x01` = SQL_TSQL)
/// - `tds_version: u32 BE` (network byte order per MS-TDS 2.2.7.13)
/// - `prog_name: B_VARCHAR`
/// - `prog_version: [major, minor, build_hi, build_lo]`
pub fn encode_login_ack_full(
    tds_version: u32,
    prog_name: &str,
    major: u8,
    minor: u8,
    build: u16,
) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.push(TOKEN_LOGINACK);
    let start = buf.len();
    buf.extend_from_slice(&0u16.to_le_bytes()); // length placeholder
    buf.push(0x01); // interface = SQL_TSQL
    buf.extend_from_slice(&tds_version.to_be_bytes());
    push_b_varchar(&mut buf, prog_name);
    buf.push(major);
    buf.push(minor);
    buf.extend_from_slice(&build.to_be_bytes());
    let payload_len = (buf.len() - start - 2) as u16;
    buf[start..start + 2].copy_from_slice(&payload_len.to_le_bytes());
    buf
}

/// FEATUREEXTACK (`0xAE`) token (MS-TDS 2.2.7.11): `(FeatureId, FeatureAckData)*` + terminator.
pub fn encode_feature_ext_ack(features: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut buf = vec![0xAE];
    for (id, data) in features {
        buf.push(*id);
        buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
        buf.extend_from_slice(data);
    }
    buf.push(FEATURE_TERMINATOR);
    buf
}

/// Backward-compatible LOGINACK token advertising TDS 7.4 and SQL Server 2022 compat (`16.0.1000`).
pub fn encode_login_ack() -> Vec<u8> {
    encode_login_ack_full(TDS_7_4, "casSQL", 16, 0, 1000)
}

fn encode_envchange_raw(env_type: u8, body: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.push(TOKEN_ENVCHANGE);
    let start = buf.len();
    buf.extend_from_slice(&0u16.to_le_bytes()); // length placeholder
    buf.push(env_type);
    body(&mut buf);
    let payload_len = (buf.len() - start - 2) as u16;
    buf[start..start + 2].copy_from_slice(&payload_len.to_le_bytes());
    buf
}

/// Encode ENVCHANGE type 1 (Database change): `new_db` + `old_db` as `B_VARCHAR`.
pub fn encode_envchange_database(new_db: &str, old_db: &str) -> Vec<u8> {
    encode_envchange_raw(ENVCHANGE_DATABASE, |buf| {
        push_b_varchar(buf, new_db);
        push_b_varchar(buf, old_db);
    })
}

/// Encode ENVCHANGE type 7 (SQL Collation): `new_collation` (`B_VARBYTE`) + empty old (`0x00`).
pub fn encode_envchange_collation(collation_bytes: &[u8]) -> Vec<u8> {
    encode_envchange_raw(ENVCHANGE_SQL_COLLATION, |buf| {
        push_b_varbyte(buf, collation_bytes);
        push_b_varbyte(buf, &[]);
    })
}

/// Encode ENVCHANGE type 4 (Packet size): decimal ASCII strings as `B_VARCHAR`.
pub fn encode_envchange_packet_size(new_size: u32, old_size: u32) -> Vec<u8> {
    let new_s = new_size.to_string();
    let old_s = old_size.to_string();
    encode_envchange_raw(ENVCHANGE_PACKET_SIZE, |buf| {
        push_b_varchar(buf, &new_s);
        push_b_varchar(buf, &old_s);
    })
}

/// Encode ENVCHANGE type 8 (Begin Transaction): `new = txn_desc (8 bytes)`, `old = empty`.
pub fn encode_envchange_begin_tran(txn_desc: [u8; 8]) -> Vec<u8> {
    encode_envchange_raw(ENVCHANGE_BEGIN_TRAN, |buf| {
        push_b_varbyte(buf, &txn_desc);
        push_b_varbyte(buf, &[]);
    })
}

/// Encode ENVCHANGE type 9 (Commit Transaction): `new = empty`, `old = old_desc (8 bytes)`.
pub fn encode_envchange_commit_tran(old_desc: [u8; 8]) -> Vec<u8> {
    encode_envchange_raw(ENVCHANGE_COMMIT_TRAN, |buf| {
        push_b_varbyte(buf, &[]);
        push_b_varbyte(buf, &old_desc);
    })
}

/// Encode ENVCHANGE type 10 (Rollback Transaction): `new = empty`, `old = old_desc (8 bytes)`.
pub fn encode_envchange_rollback_tran(old_desc: [u8; 8]) -> Vec<u8> {
    encode_envchange_raw(ENVCHANGE_ROLLBACK_TRAN, |buf| {
        push_b_varbyte(buf, &[]);
        push_b_varbyte(buf, &old_desc);
    })
}
