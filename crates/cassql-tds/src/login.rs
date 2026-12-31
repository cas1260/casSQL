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
pub const LOGIN7_MAX_LEN: usize = (128 * 1024) - 1;
const LOGIN7_READ_ONLY_INTENT: u8 = 0x20;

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
pub const ENVCHANGE_ROUTING: u8 = 20;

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
#[derive(Clone, PartialEq, Eq)]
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

impl Login7Request {
    /// `fReadOnlyIntent` em TypeFlags do LOGIN7 (TDS 7.4 e 8.0).
    pub fn read_only_intent(&self) -> bool {
        matches!(negotiate_tds_version(self.tds_version), Ok(TDS_7_4 | TDS_8_0))
            && self.type_flags & LOGIN7_READ_ONLY_INTENT != 0
    }
}

impl std::fmt::Debug for Login7Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Login7Request")
            .field("tds_version", &self.tds_version)
            .field("packet_size", &self.packet_size)
            .field("option_flags2", &self.option_flags2)
            .finish_non_exhaustive()
    }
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
    for chunk in bytes.as_chunks::<2>().0 {
        units.push(u16::from_le_bytes(*chunk));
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
    if length as usize != data.len() || data.len() > LOGIN7_MAX_LEN {
        return Err(CasError::Protocol("Comprimento LOGIN7 inválido.".into()));
    }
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
        match read_u32_le(data, 90) { 0 => cb_sspi_short, len => len as usize }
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
pub const FEATURE_FEDAUTH: u8 = 0x02;
pub const FEATURE_JSONSUPPORT: u8 = 0x0D;
pub const FEATURE_VECTORSUPPORT: u8 = 0x0E;
const FEATURE_TERMINATOR: u8 = 0xFF;

/// LOGIN7 OptionFlags2: autenticação integrada em vez de usuário/senha.
pub const LOGIN7_INTEGRATED_SECURITY: u8 = 0x80;
pub const TOKEN_SSPI: u8 = 0xED;

/// Subconjunto FEDAUTH de LOGIN7: token de segurança ou fluxo com FEDAUTHINFO.
/// Os bytes do token não são incluídos em Debug.
#[derive(Clone, PartialEq, Eq)]
pub enum FedAuthFeature<'a> {
    SecurityToken { echo: bool, token: &'a [u8], nonce: Option<&'a [u8; 32]> },
    Adal { echo: bool, workflow: u8 },
}

impl std::fmt::Debug for FedAuthFeature<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SecurityToken { echo, nonce, .. } => f.debug_struct("SecurityToken").field("echo", echo).field("nonce", &nonce.is_some()).finish_non_exhaustive(),
            Self::Adal { echo, workflow } => f.debug_struct("Adal").field("echo", echo).field("workflow", workflow).finish(),
        }
    }
}

fn invalid_fedauth() -> CasError { CasError::Protocol("FEDAUTH inválido.".into()) }

/// SqlClient transporta o access token Entra em UTF-16LE.
pub fn decode_entra_access_token(data: &[u8]) -> CasResult<String> {
    if data.is_empty() || data.len() > 64 * 1024 || !data.len().is_multiple_of(2) {
        return Err(invalid_fedauth());
    }
    let mut token = String::with_capacity(data.len() / 2);
    for [value, high] in data.as_chunks::<2>().0 {
        if *high != 0 || !(value.is_ascii_alphanumeric() || matches!(*value, b'-' | b'_' | b'.')) {
            return Err(invalid_fedauth());
        }
        token.push(char::from(*value));
    }
    Ok(token)
}

fn fedauth_token_parts(data: &[u8]) -> CasResult<(&[u8], Option<&[u8; 32]>)> {
    let length = u32::from_le_bytes(data.get(..4).ok_or_else(invalid_fedauth)?.try_into().map_err(|_| invalid_fedauth())?) as usize;
    if length == 0 { return Err(invalid_fedauth()); }
    let end = 4usize.checked_add(length).filter(|end| *end <= data.len()).ok_or_else(invalid_fedauth)?;
    let nonce = match &data[end..] {
        [] => None,
        rest if rest.len() == 32 => Some(rest.try_into().map_err(|_| invalid_fedauth())?),
        _ => return Err(invalid_fedauth()),
    };
    Ok((&data[4..end], nonce))
}

fn encode_fedauth_token_parts(token: &[u8], nonce: Option<&[u8; 32]>) -> CasResult<Vec<u8>> {
    let len = u32::try_from(token.len()).map_err(|_| invalid_fedauth())?;
    if len == 0 { return Err(invalid_fedauth()); }
    let total = 4usize.checked_add(token.len()).and_then(|n| n.checked_add(if nonce.is_some() { 32 } else { 0 })).ok_or_else(invalid_fedauth)?;
    if total > u32::MAX as usize { return Err(invalid_fedauth()); }
    let mut data = Vec::with_capacity(total);
    data.extend_from_slice(&len.to_le_bytes());
    data.extend_from_slice(token);
    if let Some(nonce) = nonce { data.extend_from_slice(nonce); }
    Ok(data)
}

/// Codifica apenas FeatureData; o chamador adiciona FeatureId e comprimento.
pub fn encode_fedauth_feature(feature: &FedAuthFeature<'_>) -> CasResult<Vec<u8>> {
    match feature {
        FedAuthFeature::Adal { echo, workflow } => Ok(vec![4 | u8::from(*echo), *workflow]),
        FedAuthFeature::SecurityToken { echo, token, nonce } => {
            let mut out = vec![2 | u8::from(*echo)];
            out.extend_from_slice(&encode_fedauth_token_parts(token, *nonce)?);
            Ok(out)
        }
    }
}

/// Decodifica FeatureData. O significado dos workflows é responsabilidade da integração.
pub fn parse_fedauth_feature(data: &[u8]) -> CasResult<FedAuthFeature<'_>> {
    let (&options, body) = data.split_first().ok_or_else(invalid_fedauth)?;
    let echo = options & 1 != 0;
    match options >> 1 {
        1 => { let (token, nonce) = fedauth_token_parts(body)?; Ok(FedAuthFeature::SecurityToken { echo, token, nonce }) }
        2 if body.len() == 1 => Ok(FedAuthFeature::Adal { echo, workflow: body[0] }),
        _ => Err(invalid_fedauth()),
    }
}

/// Codifica o payload do pacote 0x08 para o fluxo ADAL, sem cabeçalho TDS.
pub fn encode_fedauth_packet(token: &[u8], nonce: Option<&[u8; 32]>) -> CasResult<Vec<u8>> {
    let body = encode_fedauth_token_parts(token, nonce)?;
    let len = u32::try_from(body.len()).map_err(|_| invalid_fedauth())?;
    let capacity = body.len().checked_add(4).ok_or_else(invalid_fedauth)?;
    let mut out = Vec::with_capacity(capacity);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// Decodifica o payload do pacote 0x08; a integração deve conferir a presença e o valor do nonce do PRELOGIN.
pub fn parse_fedauth_packet(data: &[u8]) -> CasResult<(&[u8], Option<&[u8; 32]>)> {
    let head: [u8; 4] = data.get(..4).ok_or_else(invalid_fedauth)?.try_into().map_err(|_| invalid_fedauth())?;
    if u32::from_le_bytes(head) as usize != data.len() - 4 { return Err(invalid_fedauth()); }
    fedauth_token_parts(&data[4..])
}

pub const TOKEN_FEDAUTHINFO: u8 = 0xEE;

/// FEDAUTHINFO do fluxo ADAL; strings recebidas não são confiáveis até validação pela integração.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FedAuthInfo { pub sts_url: String, pub spn: String }

pub fn encode_fedauth_info(info: &FedAuthInfo) -> CasResult<Vec<u8>> {
    if info.sts_url.is_empty() || info.spn.is_empty() { return Err(invalid_fedauth()); }
    let sts: Vec<u8> = info.sts_url.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let spn: Vec<u8> = info.spn.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let sl = u32::try_from(sts.len()).map_err(|_| invalid_fedauth())?;
    let pl = u32::try_from(spn.len()).map_err(|_| invalid_fedauth())?;
    let second = 22u32.checked_add(sl).ok_or_else(invalid_fedauth)?;
    let len = second.checked_add(pl).ok_or_else(invalid_fedauth)?;
    let mut out = Vec::new();
    out.push(TOKEN_FEDAUTHINFO);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&2u32.to_le_bytes());
    for (id, size, offset) in [(1, sl, 22u32), (2, pl, second)] {
        out.push(id); out.extend_from_slice(&size.to_le_bytes()); out.extend_from_slice(&offset.to_le_bytes());
    }
    out.extend_from_slice(&sts); out.extend_from_slice(&spn);
    Ok(out)
}

/// Exige mensagem inteira, STSURL e SPN únicos. Opções desconhecidas são ignoradas.
pub fn parse_fedauth_info(data: &[u8]) -> CasResult<FedAuthInfo> {
    if data.len() < 9 || data[0] != TOKEN_FEDAUTHINFO || read_u32_le(data, 1) as usize != data.len() - 5 { return Err(invalid_fedauth()); }
    let body = &data[5..];
    let count = read_u32_le(body, 0) as usize;
    let header = count.checked_mul(9).and_then(|n| n.checked_add(4)).filter(|n| *n <= body.len()).ok_or_else(invalid_fedauth)?;
    let (mut sts, mut spn) = (None, None);
    for i in 0..count {
        let pos = 4 + i * 9;
        let len = read_u32_le(body, pos + 1) as usize;
        let start = read_u32_le(body, pos + 5) as usize;
        let end = start.checked_add(len).filter(|end| start >= header && *end <= body.len()).ok_or_else(invalid_fedauth)?;
        let dst = match body[pos] { 1 => &mut sts, 2 => &mut spn, _ => continue };
        if dst.is_some() || len == 0 || !len.is_multiple_of(2) { return Err(invalid_fedauth()); }
        let units: Vec<u16> = body[start..end].as_chunks::<2>().0.iter().map(|&pair| u16::from_le_bytes(pair)).collect();
        *dst = Some(String::from_utf16(&units).map_err(|_| invalid_fedauth())?);
    }
    Ok(FedAuthInfo { sts_url: sts.ok_or_else(invalid_fedauth)?, spn: spn.ok_or_else(invalid_fedauth)? })
}

/// Acrescenta FeatureExt a LOGIN7 gerado sem extensão; preserva o encoder existente.
pub fn encode_login7_with_fedauth(req: &Login7Request, feature: &FedAuthFeature<'_>) -> CasResult<Vec<u8>> {
    if !req.extension.is_empty() || req.option_flags3 & 0x10 != 0 || req.option_flags2 & LOGIN7_INTEGRATED_SECURITY != 0 {
        return Err(invalid_fedauth());
    }
    let mut size = LOGIN7_EXT_HEADER_LEN + 4;
    for text in [&req.host_name, &req.username, &req.password, &req.app_name, &req.server_name,
        &req.clt_int_name, &req.language, &req.database, &req.attach_db_file, &req.change_password] {
        let units = text.encode_utf16().count();
        if units > u16::MAX as usize { return Err(invalid_fedauth()); }
        size = size.checked_add(units.checked_mul(2).ok_or_else(invalid_fedauth)?).ok_or_else(invalid_fedauth)?;
    }
    size = size.checked_add(req.sspi.len()).ok_or_else(invalid_fedauth)?;
    if size > u16::MAX as usize { return Err(invalid_fedauth()); }
    let mut request = req.clone();
    request.extension = vec![0; 4];
    let mut wire = encode_login7(&request);
    let pointer = read_u16_le(&wire, 56) as usize;
    if pointer < LOGIN7_EXT_HEADER_LEN || wire.get(pointer..pointer + 4) != Some(&[0; 4]) { return Err(invalid_fedauth()); }
    let data = encode_fedauth_feature(feature)?;
    let total = wire.len().checked_add(6).and_then(|n| n.checked_add(data.len()))
        .filter(|n| *n <= LOGIN7_MAX_LEN).ok_or_else(invalid_fedauth)?;
    let data_len = u32::try_from(data.len()).map_err(|_| invalid_fedauth())?;
    let offset = u32::try_from(wire.len()).map_err(|_| invalid_fedauth())?;
    wire[pointer..pointer + 4].copy_from_slice(&offset.to_le_bytes());
    wire.push(FEATURE_FEDAUTH);
    wire.extend_from_slice(&data_len.to_le_bytes());
    wire.extend_from_slice(&data);
    wire.push(FEATURE_TERMINATOR);
    wire[..4].copy_from_slice(&(total as u32).to_le_bytes());
    Ok(wire)
}

pub fn encode_sspi_token(token: &[u8]) -> CasResult<Vec<u8>> {
    let length = u16::try_from(token.len())
        .map_err(|_| CasError::Protocol("Token SSPI maior que o limite TDS.".into()))?;
    let mut data = Vec::with_capacity(3 + token.len());
    data.push(TOKEN_SSPI);
    data.extend_from_slice(&length.to_le_bytes());
    data.extend_from_slice(token);
    Ok(data)
}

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

/// Uma extensão malformada não pode cair no fluxo de senha por perder o marcador FEDAUTH.
pub fn validate_login7_feature_ext(data: &[u8], request: &Login7Request) -> CasResult<()> {
    if request.option_flags3 & 0x10 == 0 {
        return Ok(());
    }
    let invalid = || CasError::Protocol("Extensão LOGIN7 inválida.".into());
    if request.extension.len() != 4 {
        return Err(invalid());
    }
    let mut pos = read_u32_le(&request.extension, 0) as usize;
    let pointer = u16::from_le_bytes(data.get(56..58).and_then(|v| v.try_into().ok()).ok_or_else(invalid)?) as usize;
    if pos < LOGIN7_EXT_HEADER_LEN || pos < pointer + request.extension.len() {
        return Err(invalid());
    }
    let mut seen_fedauth = false;
    loop {
        if *data.get(pos).ok_or_else(invalid)? == FEATURE_TERMINATOR {
            return Ok(());
        }
        let header = data.get(pos..).and_then(|rest| rest.get(..5)).ok_or_else(invalid)?;
        if header[0] == FEATURE_FEDAUTH {
            if seen_fedauth { return Err(invalid()); }
            seen_fedauth = true;
        }
        pos = (pos + 5).checked_add(read_u32_le(header, 1) as usize).ok_or_else(invalid)?;
    }
}

#[cfg(windows)]
pub mod windows_auth {
    use super::*;
    use std::{mem::size_of, ptr, slice};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, SEC_E_OK, SEC_I_COMPLETE_AND_CONTINUE, SEC_I_COMPLETE_NEEDED, SEC_I_CONTINUE_NEEDED},
        Security::{Authentication::Identity::*, Credentials::SecHandle, Cryptography::*, GetLengthSid, GetTokenInformation, IsValidSid, TOKEN_USER, TokenUser},
    };

    fn failed() -> CasError {
        CasError::Protocol("Falha na autenticação integrada do Windows.".into())
    }

    // RFC 5929: vincula o contexto SPNEGO ao certificado da sessão TLS.
    fn channel_binding(cert: &[u8]) -> CasResult<Vec<u8>> {
        let len = u32::try_from(cert.len()).map_err(|_| failed())?;
        let ctx = unsafe { CertCreateCertificateContext(X509_ASN_ENCODING, cert.as_ptr(), len) };
        if ctx.is_null() {
            return Err(failed());
        }
        let mut alg = [0u16; 128];
        let mut alg_len = size_of::<[u16; 128]>() as u32;
        let ok = unsafe {
            let ok = CertGetCertificateContextProperty(ctx, CERT_SIGN_HASH_CNG_ALG_PROP_ID, alg.as_mut_ptr().cast(), &mut alg_len);
            CertFreeCertificateContext(ctx);
            ok
        };
        if ok == 0 {
            return Err(failed());
        }
        let name = String::from_utf16_lossy(&alg[..alg.iter().position(|&c| c == 0).ok_or_else(failed)?]);
        let hash_name = match name.split_once('/').map(|(_, hash)| hash) {
            Some("SHA1" | "MD5" | "SHA256") => "SHA256",
            Some("SHA384") => "SHA384",
            Some("SHA512") => "SHA512",
            _ => return Err(failed()),
        };
        let hash_name: Vec<u16> = hash_name.encode_utf16().chain([0]).collect();
        let mut hash = [0u8; 64];
        let mut hash_len = 64;
        if unsafe { CryptHashCertificate2(hash_name.as_ptr(), 0, ptr::null(), cert.as_ptr(), len, hash.as_mut_ptr(), &mut hash_len) } == 0 {
            return Err(failed());
        }
        let prefix = b"tls-server-end-point:";
        let mut binding = vec![0u8; 32];
        binding[24..28].copy_from_slice(&(prefix.len() as u32 + hash_len).to_le_bytes());
        binding[28..32].copy_from_slice(&32u32.to_le_bytes());
        binding.extend_from_slice(prefix);
        binding.extend_from_slice(&hash[..hash_len as usize]);
        Ok(binding)
    }

    pub struct Context {
        cred: SecHandle,
        context: Option<SecHandle>,
        target: Option<Vec<u16>>,
        binding: Vec<u8>,
        complete: bool,
    }

    impl Context {
        pub fn new(cert: &[u8], target: Option<&str>) -> CasResult<Self> {
            let binding = channel_binding(cert)?;
            let target = target.map(|s| s.encode_utf16().chain([0]).collect());
            let mut cred = SecHandle::default();
            let mode = if target.is_some() { SECPKG_CRED_OUTBOUND } else { SECPKG_CRED_INBOUND };
            let status = unsafe {
                AcquireCredentialsHandleW(ptr::null(), windows_sys::w!("Negotiate"), mode,
                    ptr::null(), ptr::null(), None, ptr::null(), &mut cred, ptr::null_mut())
            };
            if status != SEC_E_OK {
                return Err(failed());
            }
            Ok(Self { cred, context: None, target, binding, complete: false })
        }

        pub fn complete(&self) -> bool {
            self.complete
        }

        pub fn step(&mut self, token: Option<&[u8]>) -> CasResult<Vec<u8>> {
            if self.complete || token.is_some_and(|t| t.is_empty() || t.len() > u16::MAX as usize) {
                return Err(failed());
            }
            // O SSP pode escrever no buffer de entrada. Nunca passar memória emprestada como mutável.
            let mut token_bytes = token.unwrap_or_default().to_vec();
            let mut input = [
                SecBuffer { cbBuffer: self.binding.len() as u32, BufferType: SECBUFFER_CHANNEL_BINDINGS, pvBuffer: self.binding.as_mut_ptr().cast() },
                SecBuffer { cbBuffer: token_bytes.len() as u32, BufferType: SECBUFFER_TOKEN, pvBuffer: token_bytes.as_mut_ptr().cast() },
            ];
            let input = SecBufferDesc { ulVersion: SECBUFFER_VERSION, cBuffers: if token.is_some() { 2 } else { 1 }, pBuffers: input.as_mut_ptr() };
            let mut output = SecBuffer { cbBuffer: 0, BufferType: SECBUFFER_TOKEN, pvBuffer: ptr::null_mut() };
            let mut desc = SecBufferDesc { ulVersion: SECBUFFER_VERSION, cBuffers: 1, pBuffers: &mut output };
            let old = self.context.as_ref().map_or(ptr::null(), ptr::from_ref);
            let mut next = SecHandle::default();
            let mut attrs = 0;
            let mut expiry = 0;
            let status = unsafe {
                if let Some(target) = &self.target {
                    InitializeSecurityContextW(&self.cred, old, target.as_ptr(), ISC_REQ_CONNECTION | ISC_REQ_ALLOCATE_MEMORY,
                        0, SECURITY_NATIVE_DREP, &input, 0, &mut next, &mut desc, &mut attrs, &mut expiry)
                } else {
                    AcceptSecurityContext(&self.cred, old, &input, ASC_REQ_CONNECTION | ASC_REQ_ALLOCATE_MEMORY,
                        SECURITY_NATIVE_DREP, &mut next, &mut desc, &mut attrs, &mut expiry)
                }
            };
            let continued = matches!(status, SEC_I_CONTINUE_NEEDED | SEC_I_COMPLETE_AND_CONTINUE);
            let success = continued || matches!(status, SEC_E_OK | SEC_I_COMPLETE_NEEDED);
            if success {
                self.context = Some(next);
            }
            let completed = !matches!(status, SEC_I_COMPLETE_NEEDED | SEC_I_COMPLETE_AND_CONTINUE)
                || unsafe { CompleteAuthToken(&next, &desc) } == SEC_E_OK;
            let bytes = if success && completed && output.cbBuffer <= u16::MAX.into() && !output.pvBuffer.is_null() && output.cbBuffer > 0 {
                unsafe { slice::from_raw_parts(output.pvBuffer.cast::<u8>(), output.cbBuffer as usize) }.to_vec()
            } else {
                Vec::new()
            };
            if !output.pvBuffer.is_null() {
                unsafe { FreeContextBuffer(output.pvBuffer) };
            }
            // A validação do canal é delegada ao SSP; não habilitar ALLOW_MISSING_BINDINGS.
            if !success || !completed || output.cbBuffer > u16::MAX.into() || (continued && bytes.is_empty()) {
                return Err(failed());
            }
            self.complete = !continued;
            Ok(bytes)
        }

        /// Pacote escolhido pelo Negotiate (`KERBEROS` ou `NTLM`), para `auth_scheme`.
        pub fn package(&self) -> String {
            let Some(ctx) = self.context.as_ref().filter(|_| self.complete) else { return "NTLM".into() };
            let mut info = SecPkgContext_PackageInfoW::default();
            if unsafe { QueryContextAttributesW(ctx, SECPKG_ATTR_PACKAGE_INFO, ptr::from_mut(&mut info).cast()) } != SEC_E_OK || info.PackageInfo.is_null() {
                return "NTLM".into();
            }
            let name = unsafe {
                let p = (*info.PackageInfo).Name;
                let len = if p.is_null() { 0 } else { (0..64).take_while(|&i| *p.add(i) != 0).count() };
                let name = if p.is_null() { String::new() } else { String::from_utf16_lossy(slice::from_raw_parts(p, len)) };
                FreeContextBuffer(info.PackageInfo.cast());
                name
            };
            if name.eq_ignore_ascii_case("Kerberos") { "KERBEROS".into() } else { "NTLM".into() }
        }

        pub fn peer_sid(&self) -> CasResult<Vec<u8>> {
            let ctx = self.context.as_ref().filter(|_| self.complete && self.target.is_none()).ok_or_else(failed)?;
            let mut token = ptr::null_mut();
            if unsafe { QuerySecurityContextToken(ctx, &mut token) } != SEC_E_OK {
                return Err(failed());
            }
            let result = (|| {
                let mut len = 0;
                unsafe { GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut len) };
                if len < size_of::<TOKEN_USER>() as u32 || len > 4096 {
                    return Err(failed());
                }
                let mut buf = vec![0usize; (len as usize).div_ceil(size_of::<usize>())];
                if unsafe { GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) } == 0 {
                    return Err(failed());
                }
                let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
                if sid.is_null() || unsafe { IsValidSid(sid) } == 0 {
                    return Err(failed());
                }
                Ok(unsafe { slice::from_raw_parts(sid.cast::<u8>(), GetLengthSid(sid) as usize) }.to_vec())
            })();
            unsafe { CloseHandle(token) };
            result
        }
    }

    impl Drop for Context {
        fn drop(&mut self) {
            unsafe {
                if let Some(ctx) = &self.context {
                    DeleteSecurityContext(ctx);
                }
                FreeCredentialsHandle(&self.cred);
            }
        }
    }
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

/// Backward-compatible LOGINACK token advertising TDS 7.4 and SQL Server 2025 (`17.0.1000`).
pub fn encode_login_ack() -> Vec<u8> {
    use cassql_core::version::{PRODUCT_BUILD, PRODUCT_MAJOR, PRODUCT_MINOR};
    encode_login_ack_full(TDS_7_4, "casSQL", PRODUCT_MAJOR, PRODUCT_MINOR, PRODUCT_BUILD)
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

/// Codifica Routing TCP (tipo 20). O integrador deve enviá-lo após LOGINACK.
pub fn encode_envchange_routing(server: &str, port: u16) -> CasResult<Vec<u8>> {
    if port == 0 {
        return Err(CasError::Invalid("A porta de redirecionamento deve ser diferente de zero.".into()));
    }
    let units = server.encode_utf16().count();
    let server_len = u16::try_from(units)
        .map_err(|_| CasError::Invalid("Nome do servidor de redirecionamento excede o limite.".into()))?;
    let routing_len = units.checked_mul(2).and_then(|n| n.checked_add(5))
        .and_then(|n| u16::try_from(n).ok())
        .ok_or_else(|| CasError::Invalid("Dados de redirecionamento excedem o limite.".into()))?;
    u16::try_from(usize::from(routing_len) + 5)
        .map_err(|_| CasError::Invalid("ENVCHANGE de redirecionamento excede o limite.".into()))?;
    Ok(encode_envchange_raw(ENVCHANGE_ROUTING, |buf| {
        buf.extend_from_slice(&routing_len.to_le_bytes());
        buf.push(0); // TCP
        buf.extend_from_slice(&port.to_le_bytes());
        buf.extend_from_slice(&server_len.to_le_bytes());
        for unit in server.encode_utf16() { buf.extend_from_slice(&unit.to_le_bytes()); }
        buf.extend_from_slice(&[0, 0]);
    }))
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

#[cfg(test)]
mod fedauth_codec_tests {
    use super::*;

    #[test]
    fn recusa_feature_fedauth_duplicada_antes_da_autenticacao() {
        let feature = FedAuthFeature::Adal { echo: true, workflow: 3 };
        let mut wire = encode_login7_with_fedauth(&Login7Request::default(), &feature).unwrap();
        let offset = wire.len() - 8;
        let repeated = wire[offset..wire.len() - 1].to_vec();
        assert_eq!(repeated[0], FEATURE_FEDAUTH);
        wire.truncate(wire.len() - 1);
        wire.extend_from_slice(&repeated);
        wire.push(FEATURE_TERMINATOR);
        let length = wire.len() as u32;
        wire[..4].copy_from_slice(&length.to_le_bytes());
        let login = parse_login7(&wire).unwrap();
        assert!(validate_login7_feature_ext(&wire, &login).is_err());
    }

    #[test]
    fn feature_e_pacote_fedauth() {
        let nonce = [7u8; 32];
        for nonce in [None, Some(&nonce)] {
            let feature = FedAuthFeature::SecurityToken { echo: true, token: b"abc", nonce };
            let data = encode_fedauth_feature(&feature).unwrap();
            assert_eq!(&data[..8], &[3, 3, 0, 0, 0, b'a', b'b', b'c']);
            assert_eq!(parse_fedauth_feature(&data).unwrap(), feature);
            assert!(!format!("{feature:?}").contains("abc"));
            let packet = encode_fedauth_packet(b"abc", nonce).unwrap();
            assert_eq!(u32::from_le_bytes(packet[..4].try_into().unwrap()) as usize, packet.len() - 4);
            assert_eq!(parse_fedauth_packet(&packet).unwrap(), (b"abc".as_slice(), nonce));
            let wire = encode_login7_with_fedauth(&Login7Request::default(), &feature).unwrap();
            let login = parse_login7(&wire).unwrap();
            validate_login7_feature_ext(&wire, &login).unwrap();
            let entries = parse_login7_feature_ext(&wire, &login.extension);
            assert_eq!(entries, vec![(FEATURE_FEDAUTH, data)]);
        }
        let adal = FedAuthFeature::Adal { echo: false, workflow: 2 };
        assert_eq!(encode_fedauth_feature(&adal).unwrap(), [4, 2]);
        assert_eq!(parse_fedauth_feature(&[4, 2]).unwrap(), adal);
        for invalid in [&[][..], &[0, 1], &[4], &[4, 1, 0], &[2, 0, 0, 0, 0], &[2, 255, 255, 255, 255]] {
            assert!(parse_fedauth_feature(invalid).is_err());
        }
        assert!(encode_fedauth_packet(&[], None).is_err());
        assert!(parse_fedauth_packet(&[4, 0, 0, 0, 1, 0, 0, 0]).is_err());
        assert!(encode_login7_with_fedauth(&Login7Request { option_flags2: LOGIN7_INTEGRATED_SECURITY, ..Default::default() }, &adal).is_err());
        assert!(encode_login7_with_fedauth(&Login7Request { host_name: "a".repeat(65536), ..Default::default() }, &adal).is_err());
    }

    #[test]
    fn fedauthinfo_formato_e_limites() {
        let info = FedAuthInfo { sts_url: "a".into(), spn: "b".into() };
        let wire = encode_fedauth_info(&info).unwrap();
        assert_eq!(wire, [0xee, 26, 0, 0, 0, 2, 0, 0, 0, 1, 2, 0, 0, 0, 22, 0, 0, 0,
            2, 2, 0, 0, 0, 24, 0, 0, 0, b'a', 0, b'b', 0]);
        assert_eq!(parse_fedauth_info(&wire).unwrap(), info);
        for n in 0..wire.len() { assert!(parse_fedauth_info(&wire[..n]).is_err()); }
        let mut invalid = wire.clone(); invalid[14..18].copy_from_slice(&4u32.to_le_bytes());
        assert!(parse_fedauth_info(&invalid).is_err());
        let mut invalid = wire.clone(); invalid[18] = 1;
        assert!(parse_fedauth_info(&invalid).is_err());
        let mut invalid = wire.clone(); invalid[27..29].copy_from_slice(&[0, 0xd8]);
        assert!(parse_fedauth_info(&invalid).is_err());
        assert!(encode_fedauth_info(&FedAuthInfo { sts_url: String::new(), spn: "b".into() }).is_err());
    }
}
