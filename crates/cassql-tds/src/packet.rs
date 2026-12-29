use cassql_core::{CasError, CasResult};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::debug;

/// Standard TDS packet header size in bytes.
pub const PACKET_HEADER_SIZE: usize = 8;
/// Default TDS packet size (4096 bytes).
pub const DEFAULT_PACKET_SIZE: usize = 4096;
/// Default maximum reassembled TDS message size (64 MiB) to prevent OOM DoS.
pub const DEFAULT_MAX_MESSAGE_SIZE: usize = 64 * 1024 * 1024;
/// Maximum consecutive zero-payload non-EOM continuation packets allowed.
const MAX_EMPTY_CONTINUATIONS: usize = 16;
/// Minimum allowed TDS packet size on the wire (header + at least 1 byte).
pub const MIN_WIRE_PACKET_SIZE: usize = PACKET_HEADER_SIZE + 1;
/// Maximum allowed TDS packet size on the wire (fits in u16).
pub const MAX_WIRE_PACKET_SIZE: usize = u16::MAX as usize;

/// TDS packet status bitflags (MS-TDS 2.2.3.1.2).
pub const STATUS_NORMAL: u8 = 0x00;
pub const STATUS_EOM: u8 = 0x01;
pub const STATUS_IGNORE: u8 = 0x02;
pub const STATUS_RESET_CONNECTION: u8 = 0x08;
pub const STATUS_RESET_CONNECTION_SKIP_TRAN: u8 = 0x10;

/// MS-TDS 2.2.6.5 PreLogin option tokens.
pub const PRELOGIN_VERSION: u8 = 0x00;
pub const PRELOGIN_ENCRYPTION: u8 = 0x01;
pub const PRELOGIN_INSTOPT: u8 = 0x02;
pub const PRELOGIN_THREADID: u8 = 0x03;
pub const PRELOGIN_MARS: u8 = 0x04;
pub const PRELOGIN_TRACEID: u8 = 0x05;
pub const PRELOGIN_FEDAUTHREQUIRED: u8 = 0x06;
pub const PRELOGIN_NONCEOPT: u8 = 0x07;
pub const PRELOGIN_TERMINATOR: u8 = 0xFF;

/// MS-TDS specification packet type for Transaction Manager Request (`0x0E`).
/// Note: `PacketType::TransactionManager` retains `0x0F` for backward compatibility.
pub const PACKET_TYPE_TRANSACTION_MANAGER_SPEC: u8 = 0x0E;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PacketType {
    PreLogin = 0x12,
    Login7 = 0x10,
    Sspi = 0x11,
    SqlBatch = 0x01,
    Attention = 0x06,
    BulkLoad = 0x07,
    FedAuth = 0x08,
    TransactionManager = 0x0F,
    Rpc = 0x03,
    TabularResult = 0x04,
}

impl PacketType {
    /// Convert a raw TDS packet type byte to `PacketType`.
    /// Accepts both `0x0E` (MS-TDS spec) and `0x0F` (legacy casSQL) for `TransactionManager`.
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x01 => Some(PacketType::SqlBatch),
            0x03 => Some(PacketType::Rpc),
            0x04 => Some(PacketType::TabularResult),
            0x06 => Some(PacketType::Attention),
            0x07 => Some(PacketType::BulkLoad),
            0x08 => Some(PacketType::FedAuth),
            0x0E | 0x0F => Some(PacketType::TransactionManager),
            0x10 => Some(PacketType::Login7),
            0x11 => Some(PacketType::Sspi),
            0x12 => Some(PacketType::PreLogin),
            _ => None,
        }
    }

    /// Returns true if `ptype` represents a Transaction Manager packet (`0x0E` or `0x0F`).
    pub fn is_transaction_manager(ptype: u8) -> bool {
        ptype == PACKET_TYPE_TRANSACTION_MANAGER_SPEC || ptype == (PacketType::TransactionManager as u8)
    }
}

/// Decoded 8-byte TDS packet header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketHeader {
    pub ptype: u8,
    pub status: u8,
    pub length: u16,
    pub spid: u16,
    pub packet_id: u8,
    pub window: u8,
}

impl PacketHeader {
    pub fn parse(hdr: &[u8; PACKET_HEADER_SIZE]) -> CasResult<Self> {
        let length = u16::from_be_bytes([hdr[2], hdr[3]]);
        if (length as usize) < PACKET_HEADER_SIZE {
            return Err(CasError::Protocol(format!(
                "invalid TDS packet length: {} (< {})",
                length, PACKET_HEADER_SIZE
            )));
        }
        Ok(Self {
            ptype: hdr[0],
            status: hdr[1],
            length,
            spid: u16::from_be_bytes([hdr[4], hdr[5]]),
            packet_id: hdr[6],
            window: hdr[7],
        })
    }

    pub fn encode(&self) -> [u8; PACKET_HEADER_SIZE] {
        let len_bytes = self.length.to_be_bytes();
        let spid_bytes = self.spid.to_be_bytes();
        [
            self.ptype,
            self.status,
            len_bytes[0],
            len_bytes[1],
            spid_bytes[0],
            spid_bytes[1],
            self.packet_id,
            self.window,
        ]
    }
}

/// A reassembled TDS message payload.
#[derive(Clone, PartialEq, Eq)]
pub struct Packet {
    pub ptype: u8,
    pub status: u8,
    pub data: Vec<u8>,
}

impl std::fmt::Debug for Packet {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.debug_struct("Packet").field("ptype", &self.ptype).field("status", &self.status)
            .field("payload_len", &self.data.len()).finish()
    }
}

impl Packet {
    pub fn packet_type(&self) -> Option<PacketType> {
        PacketType::from_u8(self.ptype)
    }

    pub fn is_eom(&self) -> bool {
        self.status & STATUS_EOM != 0
    }

    pub fn is_ignore(&self) -> bool {
        self.status & STATUS_IGNORE != 0
    }

    pub fn reset_connection(&self) -> bool {
        self.status & STATUS_RESET_CONNECTION != 0
    }

    pub fn reset_connection_skip_tran(&self) -> bool {
        self.status & STATUS_RESET_CONNECTION_SKIP_TRAN != 0
    }
}

/// Read a complete TDS message (reassembling multi-packet messages until EOM)
/// from any async reader (`TcpStream`, TLS stream, duplex memory stream, etc.),
/// enforcing `max_message_size` to prevent remote OOM DoS.
pub async fn read_packet_with_limit_async<R: AsyncRead + Unpin>(
    stream: &mut R,
    max_message_size: usize,
) -> CasResult<Packet> {
    read_packet_with_type_limit_async(stream, |_| max_message_size).await
}

pub async fn read_packet_with_type_limit_async<R: AsyncRead + Unpin>(
    stream: &mut R, limit: impl FnOnce(u8) -> usize,
) -> CasResult<Packet> {
    let mut hdr_buf = [0u8; PACKET_HEADER_SIZE];
    stream.read_exact(&mut hdr_buf).await.map_err(CasError::Io)?;
    let first = PacketHeader::parse(&hdr_buf)?;
    let max_message_size = limit(first.ptype);
    debug!(
        ptype = first.ptype,
        status = first.status,
        length = first.length,
        spid = first.spid,
        packet_id = first.packet_id,
        "read TDS packet header"
    );

    let payload_len = (first.length as usize) - PACKET_HEADER_SIZE;
    if payload_len > max_message_size {
        return Err(CasError::Protocol(format!(
            "TDS message size {} exceeds limit of {} bytes",
            payload_len, max_message_size
        )));
    }
    let mut full = vec![0u8; payload_len];
    if payload_len > 0 {
        stream.read_exact(&mut full).await.map_err(CasError::Io)?;
    }

    let mut last_status = first.status;
    let mut combined_status = first.status;
    let mut empty_continuations = 0usize;

    while (last_status & STATUS_EOM) == 0 {
        let mut next_hdr_buf = [0u8; PACKET_HEADER_SIZE];
        stream
            .read_exact(&mut next_hdr_buf)
            .await
            .map_err(CasError::Io)?;
        let next = PacketHeader::parse(&next_hdr_buf)?;
        if next.ptype != first.ptype {
            return Err(CasError::Protocol("Tipo de pacote mudou durante a mensagem TDS.".into()));
        }
        debug!(
            ptype = next.ptype,
            status = next.status,
            length = next.length,
            spid = next.spid,
            packet_id = next.packet_id,
            "read continuation TDS packet header"
        );
        let next_payload_len = (next.length as usize) - PACKET_HEADER_SIZE;
        if next_payload_len == 0 && (next.status & STATUS_EOM) == 0 {
            empty_continuations += 1;
            if empty_continuations > MAX_EMPTY_CONTINUATIONS {
                return Err(CasError::Protocol(
                    "too many empty non-EOM continuation TDS packets".into(),
                ));
            }
        } else {
            empty_continuations = 0;
        }
        let new_len = full.len().checked_add(next_payload_len).ok_or_else(|| {
            CasError::Protocol("TDS reassembled message length overflow".into())
        })?;
        if new_len > max_message_size {
            return Err(CasError::Protocol(format!(
                "TDS reassembled message size {} exceeds limit of {} bytes",
                new_len, max_message_size
            )));
        }
        if next_payload_len > 0 {
            let start = full.len();
            full.resize(new_len, 0);
            stream
                .read_exact(&mut full[start..])
                .await
                .map_err(CasError::Io)?;
        }
        last_status = next.status;
        combined_status |= next.status;
    }

    Ok(Packet {
        ptype: first.ptype,
        status: combined_status,
        data: full,
    })
}

/// Read a complete TDS message (reassembling multi-packet messages until EOM)
/// from any async reader using `DEFAULT_MAX_MESSAGE_SIZE` (64 MiB).
pub async fn read_packet_async<R: AsyncRead + Unpin>(stream: &mut R) -> CasResult<Packet> {
    read_packet_with_limit_async(stream, DEFAULT_MAX_MESSAGE_SIZE).await
}

/// Write a TDS message to any async writer with configurable `spid` and `packet_size`.
/// Splits payloads larger than `packet_size - 8` into multiple packets with
/// `packet_id` incrementing across `1..=255` and `STATUS_EOM` set on the final packet.
pub async fn write_packet_with_options_async<W: AsyncWrite + Unpin>(
    stream: &mut W,
    ptype: u8,
    data: &[u8],
    spid: u16,
    packet_size: usize,
) -> CasResult<()> {
    if !(MIN_WIRE_PACKET_SIZE..=MAX_WIRE_PACKET_SIZE).contains(&packet_size) {
        return Err(CasError::Invalid(format!(
            "invalid TDS packet size: {} (must be in {}..={})",
            packet_size, MIN_WIRE_PACKET_SIZE, MAX_WIRE_PACKET_SIZE
        )));
    }

    let max_payload = packet_size - PACKET_HEADER_SIZE;

    if data.is_empty() {
        let hdr = PacketHeader {
            ptype,
            status: STATUS_EOM,
            length: PACKET_HEADER_SIZE as u16,
            spid,
            packet_id: 1,
            window: 0,
        };
        stream
            .write_all(&hdr.encode())
            .await
            .map_err(CasError::Io)?;
        stream.flush().await.map_err(CasError::Io)?;
        return Ok(());
    }

    let mut off = 0usize;
    let mut packet_id: u8 = 1;
    let mut frame = Vec::with_capacity(packet_size.min(data.len() + PACKET_HEADER_SIZE));

    while off < data.len() {
        let end = (off + max_payload).min(data.len());
        let part = &data[off..end];
        let is_last = end >= data.len();
        let hdr = PacketHeader {
            ptype,
            status: if is_last { STATUS_EOM } else { STATUS_NORMAL },
            length: (part.len() + PACKET_HEADER_SIZE) as u16,
            spid,
            packet_id,
            window: 0,
        };

        frame.clear();
        frame.extend_from_slice(&hdr.encode());
        frame.extend_from_slice(part);
        stream.write_all(&frame).await.map_err(CasError::Io)?;

        packet_id = if packet_id == 255 { 1 } else { packet_id + 1 };
        off = end;
    }

    stream.flush().await.map_err(CasError::Io)?;
    Ok(())
}

/// Write a TDS message to any async writer using default `spid = 0` and `DEFAULT_PACKET_SIZE` (4096).
pub async fn write_packet_async<W: AsyncWrite + Unpin>(
    stream: &mut W,
    ptype: u8,
    data: &[u8],
) -> CasResult<()> {
    write_packet_with_options_async(stream, ptype, data, 0, DEFAULT_PACKET_SIZE).await
}

/// Backward-compatible wrapper reading a TDS packet from a `TcpStream`.
pub async fn read_packet(stream: &mut TcpStream) -> CasResult<Packet> {
    read_packet_async(stream).await
}

/// Backward-compatible wrapper writing a TDS packet to a `TcpStream`.
pub async fn write_packet(stream: &mut TcpStream, ptype: u8, data: &[u8]) -> CasResult<()> {
    write_packet_async(stream, ptype, data).await
}

/// MS-TDS PreLogin ENCRYPTION option values (MS-TDS 2.2.6.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum EncryptionMode {
    /// Encryption is available but off unless requested by client (`0x00`).
    Off = 0x00,
    /// Encryption is on (`0x01`).
    On = 0x01,
    /// Encryption is not supported (`0x02`).
    NotSup = 0x02,
    /// Encryption is required (`0x03`).
    Req = 0x03,
}

impl EncryptionMode {
    pub fn from_u8(v: u8) -> Option<Self> {
        // Mask off the high-bit client-cert flag (0x80) if present.
        match v & 0x7F {
            0x00 => Some(EncryptionMode::Off),
            0x01 => Some(EncryptionMode::On),
            0x02 => Some(EncryptionMode::NotSup),
            0x03 => Some(EncryptionMode::Req),
            _ => None,
        }
    }

    pub fn as_u8(self) -> u8 {
        self as u8
    }
}

/// MS-TDS PreLogin 6-byte VERSION field (`UL_VERSION` + `US_SUBBUILD`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreLoginVersion {
    pub major: u8,
    pub minor: u8,
    pub build: u16,
    pub subbuild: u16,
}

impl PreLoginVersion {
    /// SQL Server 2022 RTM (16.0.1000.6). Histórica: o servidor anuncia `SQL_SERVER_2025`.
    pub const SQL_SERVER_2022: Self = Self {
        major: 16,
        minor: 0,
        build: 1000,
        subbuild: 6,
    };

    /// SQL Server 2025 RTM (17.0.1000.7), a versão anunciada pelo casSQL.
    pub const SQL_SERVER_2025: Self = Self {
        major: cassql_core::version::PRODUCT_MAJOR,
        minor: cassql_core::version::PRODUCT_MINOR,
        build: cassql_core::version::PRODUCT_BUILD,
        subbuild: cassql_core::version::PRODUCT_REVISION,
    };

    pub fn to_bytes(self) -> [u8; 6] {
        let build = self.build.to_be_bytes();
        let subbuild = self.subbuild.to_be_bytes();
        [
            self.major,
            self.minor,
            build[0],
            build[1],
            subbuild[0],
            subbuild[1],
        ]
    }

    pub fn from_bytes(b: &[u8]) -> CasResult<Self> {
        if b.len() < 6 {
            return Err(CasError::Protocol(format!(
                "PreLogin VERSION too short: {} bytes (expected 6)",
                b.len()
            )));
        }
        Ok(Self {
            major: b[0],
            minor: b[1],
            build: u16::from_be_bytes([b[2], b[3]]),
            subbuild: u16::from_be_bytes([b[4], b[5]]),
        })
    }
}

impl Default for PreLoginVersion {
    fn default() -> Self {
        Self::SQL_SERVER_2025
    }
}

/// Parsed MS-TDS PreLogin message (client request or server response).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreLoginRequest {
    pub version: Option<PreLoginVersion>,
    pub encryption: EncryptionMode,
    pub instance: Option<String>,
    pub thread_id: Option<u32>,
    pub mars: bool,
    pub fed_auth_required: Option<u8>,
}

/// Parse an MS-TDS PreLogin payload with 5-byte option headers
/// (`token: u8, offset: u16 BE, length: u16 BE`) terminated by `0xFF`.
pub fn parse_prelogin(data: &[u8]) -> CasResult<PreLoginRequest> {
    let mut version = None;
    let mut encryption = EncryptionMode::NotSup;
    let mut instance = None;
    let mut thread_id = None;
    let mut mars = false;
    let mut fed_auth_required = None;

    let mut pos = 0usize;
    let mut found_terminator = false;

    while pos < data.len() {
        let token = data[pos];
        if token == PRELOGIN_TERMINATOR {
            found_terminator = true;
            break;
        }
        if pos + 5 > data.len() {
            return Err(CasError::Protocol(format!(
                "truncated PreLogin option header at byte {}",
                pos
            )));
        }
        let offset = u16::from_be_bytes([data[pos + 1], data[pos + 2]]) as usize;
        let length = u16::from_be_bytes([data[pos + 3], data[pos + 4]]) as usize;
        pos += 5;

        let end = offset.checked_add(length).ok_or_else(|| {
            CasError::Protocol("PreLogin option offset overflow".into())
        })?;
        if end > data.len() {
            return Err(CasError::Protocol(format!(
                "PreLogin option 0x{:02X} out of bounds: offset={}, length={}, total={}",
                token,
                offset,
                length,
                data.len()
            )));
        }
        let val = &data[offset..end];

        match token {
            PRELOGIN_VERSION => {
                if length >= 6 {
                    version = Some(PreLoginVersion::from_bytes(val)?);
                }
            }
            PRELOGIN_ENCRYPTION => {
                if length >= 1 {
                    encryption = EncryptionMode::from_u8(val[0]).ok_or_else(|| {
                        CasError::Protocol(format!(
                            "unknown PreLogin encryption mode: 0x{:02X}",
                            val[0]
                        ))
                    })?;
                }
            }
            PRELOGIN_INSTOPT => {
                let nul_pos = val.iter().position(|&b| b == 0).unwrap_or(val.len());
                let name = String::from_utf8_lossy(&val[..nul_pos]).into_owned();
                instance = Some(name);
            }
            PRELOGIN_THREADID => {
                if length == 4 {
                    thread_id = Some(u32::from_be_bytes([val[0], val[1], val[2], val[3]]));
                }
            }
            PRELOGIN_MARS => {
                if length >= 1 {
                    mars = val[0] != 0;
                }
            }
            PRELOGIN_FEDAUTHREQUIRED => {
                match val {
                    [value @ (0 | 1)] if fed_auth_required.is_none() => fed_auth_required = Some(*value),
                    _ => return Err(CasError::Protocol("PRELOGIN FEDAUTHREQUIRED inválido.".into())),
                }
            }
            _ => {
                debug!(token, length, "ignoring optional PreLogin token");
            }
        }
    }

    if !found_terminator {
        return Err(CasError::Protocol(
            "missing 0xFF terminator in PreLogin packet".into(),
        ));
    }

    Ok(PreLoginRequest {
        version,
        encryption,
        instance,
        thread_id,
        mars,
        fed_auth_required,
    })
}

/// Encode a PreLogin payload from explicit fields using proper 5-byte option headers.
pub fn encode_prelogin_response_full(
    version: PreLoginVersion,
    encryption: EncryptionMode,
    instance: &str,
    thread_id: u32,
    mars: bool,
) -> Vec<u8> {
    encode_prelogin_with_fedauth(version, encryption, instance, thread_id, mars, None)
}

/// Adiciona FEDAUTHREQUIRED somente quando solicitado; não ativa autenticação.
pub fn encode_prelogin_with_fedauth(
    version: PreLoginVersion, encryption: EncryptionMode, instance: &str, thread_id: u32, mars: bool,
    fed_auth_required: Option<bool>,
) -> Vec<u8> {
    let ver_bytes = version.to_bytes();
    let enc_bytes = [encryption.as_u8()];
    let mut inst_bytes = Vec::with_capacity(instance.len() + 1);
    inst_bytes.extend_from_slice(instance.as_bytes());
    inst_bytes.push(0x00);
    let tid_bytes = thread_id.to_be_bytes();
    let mars_bytes = [if mars { 0x01 } else { 0x00 }];
    let fed_bytes = [u8::from(fed_auth_required.unwrap_or(false))];

    let mut options: Vec<(u8, &[u8])> = vec![
        (PRELOGIN_VERSION, &ver_bytes),
        (PRELOGIN_ENCRYPTION, &enc_bytes),
        (PRELOGIN_INSTOPT, &inst_bytes),
        (PRELOGIN_THREADID, &tid_bytes),
        (PRELOGIN_MARS, &mars_bytes),
    ];
    if fed_auth_required.is_some() { options.push((PRELOGIN_FEDAUTHREQUIRED, &fed_bytes)); }

    // 5 bytes per option header + 1 terminator byte (0xFF).
    let header_len = options.len() * 5 + 1;
    let data_len: usize = options.iter().map(|(_, v)| v.len()).sum();
    let mut out = Vec::with_capacity(header_len + data_len);

    let mut offset = header_len;
    for (token, val) in &options {
        out.push(*token);
        out.extend_from_slice(&(offset as u16).to_be_bytes());
        out.extend_from_slice(&(val.len() as u16).to_be_bytes());
        offset += val.len();
    }
    out.push(PRELOGIN_TERMINATOR);

    for (_, val) in &options {
        out.extend_from_slice(val);
    }
    out
}

/// Encode a standard PreLogin response with SQL Server 2025 version (`17.0.1000.7`),
/// the specified `EncryptionMode`, empty instance (`0x00`), thread_id `0`, and `MARS = OFF`.
pub fn encode_prelogin_response(encryption: EncryptionMode) -> Vec<u8> {
    encode_prelogin_response_full(
        PreLoginVersion::SQL_SERVER_2025,
        encryption,
        "",
        0,
        false,
    )
}

/// Backward-compatible PreLogin response using `EncryptionMode::NotSup`.
pub fn prelogin_response() -> Vec<u8> {
    encode_prelogin_response(EncryptionMode::NotSup)
}

#[cfg(test)]
mod fedauth_tests {
    use super::*;

    #[test]
    fn prelogin_opt_in_preserva_formato_anterior() {
        let version = PreLoginVersion::SQL_SERVER_2025;
        let old = encode_prelogin_response_full(version, EncryptionMode::Req, "", 0, false);
        assert_eq!(old, encode_prelogin_with_fedauth(version, EncryptionMode::Req, "", 0, false, None));
        for value in [false, true] {
            let bytes = encode_prelogin_with_fedauth(version, EncryptionMode::Req, "", 0, false, Some(value));
            assert_eq!(parse_prelogin(&bytes).unwrap().fed_auth_required, Some(u8::from(value)));
            assert_eq!(&bytes[25..30], &[6, 0, 44, 0, 1]);
        }
        assert_eq!(PacketType::from_u8(8), Some(PacketType::FedAuth));
    }
}
