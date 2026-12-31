pub mod login;
pub mod packet;
pub mod rpc;
pub mod tokens;

// Backward-compatible & complete top-level re-exports.
pub use login::{
    decode_password, encode_envchange_begin_tran, encode_envchange_collation,
    encode_envchange_commit_tran, encode_envchange_database, encode_envchange_packet_size,
    encode_envchange_rollback_tran, encode_envchange_routing, encode_login7, encode_login_ack, encode_login_ack_full,
    encode_feature_ext_ack, encode_password, negotiate_tds_version, parse_login7,
    parse_login7_feature_ext, parse_login7_username_password, Login7Request, FEATURE_JSONSUPPORT,
    FEATURE_VECTORSUPPORT, DEFAULT_COLLATION, ENVCHANGE_BEGIN_TRAN, ENVCHANGE_COMMIT_TRAN,
    ENVCHANGE_DATABASE, ENVCHANGE_LANGUAGE, ENVCHANGE_PACKET_SIZE, ENVCHANGE_ROLLBACK_TRAN, ENVCHANGE_ROUTING,
    ENVCHANGE_SQL_COLLATION, TDS_7_1, TDS_7_1_REV1, TDS_7_2, TDS_7_3A, TDS_7_3B, TDS_7_4, TDS_8_0,
    TOKEN_ENVCHANGE, TOKEN_LOGINACK,
};
pub use packet::{
    encode_prelogin_response, encode_prelogin_response_full, parse_prelogin, prelogin_response,
    read_packet, read_packet_async, read_packet_with_limit_async, read_packet_with_type_limit_async, write_packet,
    write_packet_async,
    write_packet_with_options_async, EncryptionMode, Packet, PacketHeader, PacketType,
    PreLoginRequest, PreLoginVersion, DEFAULT_MAX_MESSAGE_SIZE, DEFAULT_PACKET_SIZE,
    PACKET_HEADER_SIZE, PACKET_TYPE_TRANSACTION_MANAGER_SPEC, PRELOGIN_ENCRYPTION,
    PRELOGIN_FEDAUTHREQUIRED, PRELOGIN_INSTOPT, PRELOGIN_MARS, PRELOGIN_NONCEOPT,
    PRELOGIN_TERMINATOR, PRELOGIN_THREADID, PRELOGIN_TRACEID, PRELOGIN_VERSION, STATUS_EOM,
    STATUS_IGNORE, STATUS_NORMAL, STATUS_RESET_CONNECTION, STATUS_RESET_CONNECTION_SKIP_TRAN,
};
pub use rpc::{
    decode_tm_isolation_level, encode_all_headers, encode_attention_ack, encode_rpc_request,
    encode_tm_isolation_level, encode_transaction_manager, is_attention_packet, parse_all_headers,
    parse_attention, parse_rpc, parse_sql_batch, parse_sql_batch_full, parse_transaction_manager,
    AllHeaders, AttentionRequest, RpcParam, RpcProc, RpcRequest, SpecialProcId, SqlBatchRequest,
    TmRequestType, TransactionManagerRequest, HEADER_QUERY_NOTIFICATIONS, HEADER_TRACE_ACTIVITY,
    HEADER_TRANSACTION_DESCRIPTOR, PARAM_STATUS_BY_REF, PARAM_STATUS_DEFAULT,
    PARAM_STATUS_ENCRYPTED, RPC_OPT_NO_METADATA, RPC_OPT_REUSE_METADATA, RPC_OPT_WITH_RECOMP,
};
pub use tokens::{
    encode_colmetadata, encode_done, encode_done_with_status, encode_doneinproc, encode_doneproc,
    encode_error, encode_error_full, encode_info, encode_info_full, encode_returnstatus,
    encode_returnvalue, encode_returnvalue_typed, encode_row, encode_type_info,
    encode_typed_colmetadata, encode_typed_row, encode_typed_value, infer_sql_type, ColumnSpec,
    DAYS_0001_TO_1970, DAYS_1900_TO_1970, DONE_ATTN, DONE_COUNT, DONE_ERROR, DONE_FINAL,
    DONE_INXACT, DONE_MORE, DONE_SRVERROR, TICKS_PER_DAY, TOKEN_COLMETADATA, TOKEN_DONE,
    TOKEN_DONEINPROC, TOKEN_DONEPROC, TOKEN_ERROR, TOKEN_INFO, TOKEN_RETURNSTATUS,
    TOKEN_RETURNVALUE, TOKEN_ROW, TYPE_BIGBINARY, TYPE_BIGCHAR, TYPE_BIGVARBIN, TYPE_BIGVARCHAR,
    TYPE_BIT, TYPE_BITN, TYPE_DATE, TYPE_DATETIME, TYPE_DATETIME2, TYPE_DATETIMEOFFSET,
    TYPE_DATETIM4, TYPE_DATETIMN, TYPE_DECIMALN, TYPE_FLT4, TYPE_FLT8, TYPE_FLTN, TYPE_GUID,
    TYPE_INT1, TYPE_INT2, TYPE_INT4, TYPE_INT8, TYPE_INTN, TYPE_MONEY, TYPE_MONEY4, TYPE_MONEYN,
    TYPE_JSON, TYPE_NCHAR, TYPE_NULL, TYPE_NUMERICN, TYPE_NVARCHAR, TYPE_SSVARIANT, TYPE_TIME,
    TYPE_UDT, TYPE_VECTOR, TYPE_XML,
};

#[cfg(test)]
mod tests {
    use super::*;
    use cassql_core::IsolationLevel;
    use cassql_types::{SqlType, SqlValue};
    use tokio::io::duplex;

    #[test]
    fn test_tvp_com_coluna_udt() {
        let mut wire = crate::rpc::encode_all_headers([0; 8], 1);
        wire.extend_from_slice(&[1, 0, b'p', 0, 0, 0]); // procedure "p", sem opções
        wire.extend_from_slice(&[0, 0, 0xF3, 0, 0, 0, 1, 0]); // parâmetro TVP com uma coluna
        wire.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0xF0, 0, 0, 1, b'P', 0, 0, 0]); // UDT "P" e fim dos metadados
        wire.push(1);
        wire.extend_from_slice(&2u64.to_le_bytes());
        wire.extend_from_slice(&[2, 0, 0, 0, 0xAB, 0xCD, 0, 0, 0, 0]);
        wire.push(1);
        wire.extend_from_slice(&u64::MAX.to_le_bytes());
        wire.push(0);

        let mut esperado = b"\x01CASTVP\x01\x01\x00\x02\x00\x00\x00\x00\x00\x00\x01\x00P".to_vec();
        esperado.extend_from_slice(b"\x01\x01\x02\x00\x00\x00\xAB\xCD\x01\x00\x00\x00\x00\x00\x00");
        assert_eq!(crate::rpc::parse_rpc(&wire).unwrap().params[0].value, SqlValue::Bytes(esperado));
        // Corta o valor no meio do PLP.
        assert!(matches!(crate::rpc::parse_rpc(&wire[..wire.len() - 16]), Err(cassql_core::CasError::Protocol(_))));
    }

    /// TYP: tipos anunciados (char/nchar/binary fixos, rowversion, xml PLP, sql_variant com subtipo).
    #[test]
    fn test_typ_type_info_and_variant_roundtrip() {
        let ti = |t: &SqlType| {
            let mut b = Vec::new();
            encode_type_info(&mut b, t);
            b
        };
        assert_eq!(ti(&SqlType::Char { len: 5 })[0], TYPE_BIGCHAR);
        assert_eq!(ti(&SqlType::NChar { len: 5 })[0], TYPE_NCHAR);
        assert_eq!(ti(&SqlType::Binary { len: 4 })[0], TYPE_BIGBINARY);
        assert_eq!(ti(&SqlType::RowVersion)[0], TYPE_BIGBINARY);
        assert_eq!(ti(&SqlType::Xml), vec![TYPE_XML, 0]);
        assert_eq!(ti(&SqlType::SqlVariant)[0], TYPE_SSVARIANT);

        // sql_variant value body -> decoded back through the RPC parameter reader
        for v in [
            SqlValue::I32(7),
            SqlValue::I64(-5),
            SqlValue::String("olá".into()),
            SqlValue::Bytes(vec![1, 2, 3]),
            SqlValue::F64(1.5),
            SqlValue::Decimal { value: -12345, scale: 2 },
            SqlValue::Bool(true),
        ] {
            let mut wire = vec![TYPE_SSVARIANT];
            wire.extend_from_slice(&8009u32.to_le_bytes());
            encode_typed_value(&mut wire, &SqlType::SqlVariant, &v);
            let mut rpc_body = crate::rpc::encode_all_headers([0; 8], 1);
            rpc_body.extend_from_slice(&0xFFFFu16.to_le_bytes());
            rpc_body.extend_from_slice(&10u16.to_le_bytes()); // sp_executesql
            rpc_body.extend_from_slice(&0u16.to_le_bytes());
            rpc_body.push(0); // empty param name
            rpc_body.push(0); // status
            rpc_body.extend_from_slice(&wire);
            let req = crate::rpc::parse_rpc(&rpc_body).unwrap();
            assert_eq!(req.params[0].value, v, "sql_variant roundtrip");
        }
        // NULL variant
        let mut n = Vec::new();
        encode_typed_value(&mut n, &SqlType::SqlVariant, &SqlValue::Null);
        assert_eq!(n, vec![0, 0, 0, 0]);
    }

    /// Revisão de código: o comprimento do token ERROR é `u16` em bytes; uma mensagem que cita um texto de 40 mil
    /// caracteres dava a volta no campo e o fluxo TDS saía malformado. A mensagem é cortada em 2047 caracteres.
    #[test]
    fn error_com_mensagem_enorme_mantem_o_token_valido() {
        let msg = format!("Conversion failed when converting the varchar value '{}' to data type int.", "y".repeat(40_000));
        let tok = encode_error_full(245, 1, 16, &msg, "casSQL", "", 1);
        assert_eq!(tok[0], 0xAA);
        let declarado = u16::from_le_bytes([tok[1], tok[2]]) as usize;
        assert_eq!(declarado, tok.len() - 3, "o comprimento do token tem de bater com os bytes que vêm depois dele");
        let n_chars = u16::from_le_bytes([tok[9], tok[10]]) as usize;
        assert_eq!(n_chars, 2047);
        // como o RAISERROR do SQL Server: as primeiras 2044 unidades e reticências
        assert_eq!(&tok[11 + 2 * 2044..11 + 2 * 2047], b".\0.\0.\0");
        // INFO (PRINT): até 8000 caracteres, como o PRINT do SQL Server; abaixo disso nada muda
        let info = encode_info(&"p".repeat(40_000));
        assert_eq!(u16::from_le_bytes([info[1], info[2]]) as usize, info.len() - 3);
        assert_eq!(u16::from_le_bytes([info[9], info[10]]), 8000);
        let curta = encode_info(&"p".repeat(5000));
        assert_eq!(u16::from_le_bytes([curta[9], curta[10]]), 5000);
        // Neo r14: o teto conta unidades UTF-16 (3000 emojis = 6000 unidades); cortar por `char` mandava 4094 unidades
        let emoji = encode_error_full(50000, 1, 16, &"😀".repeat(3000), "casSQL", "", 1);
        assert_eq!(u16::from_le_bytes([emoji[1], emoji[2]]) as usize, emoji.len() - 3);
        assert_eq!(u16::from_le_bytes([emoji[9], emoji[10]]), 2047, "1022 emojis inteiros (2044 unidades) e reticências");
        assert_eq!(&emoji[11 + 2 * 2044..11 + 2 * 2047], b".\0.\0.\0", "o par substituto não é partido antes das reticências");
        // mensagem dentro do teto passa inteira, sem reticências
        let curto = encode_error_full(50000, 1, 16, &"z".repeat(2047), "casSQL", "", 1);
        assert_eq!(u16::from_le_bytes([curto[9], curto[10]]), 2047);
        assert_eq!(&curto[11 + 2 * 2044..11 + 2 * 2047], b"z\0z\0z\0");
    }

    // -------------------------------------------------------------------------
    // 1. PreLogin & Packet Framing Tests
    // -------------------------------------------------------------------------

    #[test]
    fn test_prelogin_response_exact_5byte_option_headers() {
        let raw = prelogin_response();

        // 5 options * 5 bytes each + 1 terminator (0xFF) = 26 bytes header.
        // Payloads: VERSION(6) + ENCRYPTION(1) + INSTOPT(1) + THREADID(4) + MARS(1) = 13 bytes.
        // Total = 39 bytes.
        assert_eq!(raw.len(), 39);

        // Option 0: VERSION (0x00), offset = 26 (0x001A), len = 6 (0x0006)
        assert_eq!(&raw[0..5], &[0x00, 0x00, 26, 0x00, 6]);
        // Option 1: ENCRYPTION (0x01), offset = 32 (0x0020), len = 1 (0x0001)
        assert_eq!(&raw[5..10], &[0x01, 0x00, 32, 0x00, 1]);
        // Option 2: INSTOPT (0x02), offset = 33 (0x0021), len = 1 (0x0001)
        assert_eq!(&raw[10..15], &[0x02, 0x00, 33, 0x00, 1]);
        // Option 3: THREADID (0x03), offset = 34 (0x0022), len = 4 (0x0004)
        assert_eq!(&raw[15..20], &[0x03, 0x00, 34, 0x00, 4]);
        // Option 4: MARS (0x04), offset = 38 (0x0026), len = 1 (0x0001)
        assert_eq!(&raw[20..25], &[0x04, 0x00, 38, 0x00, 1]);
        // Terminator
        assert_eq!(raw[25], 0xFF);

        // Payloads
        // VERSION: 17.0.1000.7 => [17, 0, 0x03, 0xE8, 0x00, 0x07]
        assert_eq!(&raw[26..32], &[17, 0, 0x03, 0xE8, 0x00, 0x07]);
        // ENCRYPTION: ENCRYPT_NOT_SUP (0x02)
        assert_eq!(raw[32], 0x02);
        // INSTOPT: 0x00
        assert_eq!(raw[33], 0x00);
        // THREADID: 0
        assert_eq!(&raw[34..38], &[0, 0, 0, 0]);
        // MARS: 0x00
        assert_eq!(raw[38], 0x00);

        // Round-trip through parse_prelogin
        let parsed = parse_prelogin(&raw).expect("parse_prelogin failed");
        assert_eq!(parsed.version, Some(PreLoginVersion::SQL_SERVER_2025));
        assert_eq!(PreLoginVersion::default(), PreLoginVersion::SQL_SERVER_2025);
        // A constante histórica continua serializando os bytes do 2022.
        assert_eq!(PreLoginVersion::SQL_SERVER_2022.to_bytes(), [16, 0, 0x03, 0xE8, 0x00, 0x06]);
        assert_eq!(parsed.encryption, EncryptionMode::NotSup);
        assert_eq!(parsed.instance, Some(String::new()));
        assert_eq!(parsed.thread_id, Some(0));
        assert!(!parsed.mars);
    }

    #[test]
    fn test_prelogin_parse_client_request_all_modes() {
        for mode in [
            EncryptionMode::Off,
            EncryptionMode::On,
            EncryptionMode::NotSup,
            EncryptionMode::Req,
        ] {
            let ver = PreLoginVersion {
                major: 17,
                minor: 10,
                build: 4000,
                subbuild: 1,
            };
            let raw = encode_prelogin_response_full(ver, mode, "MSSQLSERVER", 0x1234_5678, true);
            let parsed = parse_prelogin(&raw).expect("parse failed");
            assert_eq!(parsed.version, Some(ver));
            assert_eq!(parsed.encryption, mode);
            assert_eq!(parsed.instance, Some("MSSQLSERVER".to_string()));
            assert_eq!(parsed.thread_id, Some(0x1234_5678));
            assert!(parsed.mars);
        }
    }

    #[test]
    fn test_prelogin_rejects_missing_terminator() {
        let bad = vec![0x00, 0x00, 0x05, 0x00, 0x00];
        assert!(parse_prelogin(&bad).is_err());
    }

    #[tokio::test]
    async fn test_async_packet_multi_chunk_and_packet_id_wrapping() {
        // Use small packet_size = 16 (8-byte header + 8-byte payload)
        // Send 260 * 8 = 2080 bytes => 260 packets so packet_id wraps 1..=255 -> 1..=5!
        let payload: Vec<u8> = (0..2080u32).map(|i| (i % 251) as u8).collect();
        let (mut writer, mut reader) = duplex(64 * 1024);

        let spid = 0x0037u16;
        let ptype = PacketType::TabularResult as u8;

        let payload_clone = payload.clone();
        let write_task = tokio::spawn(async move {
            write_packet_with_options_async(&mut writer, ptype, &payload_clone, spid, 16)
                .await
                .unwrap();
        });

        // Also capture raw bytes via a separate buffer test to verify exact packet_id progression
        let mut raw_wire = Vec::new();
        write_packet_with_options_async(&mut raw_wire, ptype, &payload, spid, 16)
            .await
            .unwrap();
        assert_eq!(raw_wire.len(), 260 * 16);
        for pkt_idx in 0..260usize {
            let hdr = &raw_wire[pkt_idx * 16..pkt_idx * 16 + 8];
            assert_eq!(hdr[0], ptype);
            let expected_status = if pkt_idx == 259 {
                STATUS_EOM
            } else {
                STATUS_NORMAL
            };
            assert_eq!(hdr[1], expected_status);
            assert_eq!(u16::from_be_bytes([hdr[2], hdr[3]]), 16);
            assert_eq!(u16::from_be_bytes([hdr[4], hdr[5]]), spid);
            let expected_id = ((pkt_idx % 255) + 1) as u8;
            assert_eq!(hdr[6], expected_id);
            assert_eq!(hdr[7], 0);
        }

        // Verify read_packet_async reassembles all 260 packets identically
        let reassembled = read_packet_async(&mut reader).await.unwrap();
        write_task.await.unwrap();
        assert_eq!(reassembled.ptype, ptype);
        assert!(reassembled.is_eom());
        assert_eq!(reassembled.data, payload);
    }

    #[tokio::test]
    async fn test_async_empty_packet_attention() {
        let mut wire = Vec::new();
        write_packet_with_options_async(
            &mut wire,
            PacketType::Attention as u8,
            &[],
            51,
            DEFAULT_PACKET_SIZE,
        )
        .await
        .unwrap();
        assert_eq!(wire, vec![0x06, 0x01, 0x00, 0x08, 0x00, 51, 0x01, 0x00]);

        let mut slice = wire.as_slice();
        let pkt = read_packet_async(&mut slice).await.unwrap();
        assert!(is_attention_packet(&pkt));
        let attn = parse_attention(&pkt).unwrap();
        assert_eq!(attn.status, STATUS_EOM);
    }

    // -------------------------------------------------------------------------
    // 2. Login7, Password Obfuscation, Version Negotiation, LOGINACK & ENVCHANGE
    // -------------------------------------------------------------------------

    #[test]
    fn test_password_obfuscation_exact_wire_bytes() {
        // Known MS-TDS wire vector for "sa":
        // 's' = 0x73, 0x00 => swap(0x73)=0x37 ^ 0xA5 = 0x92; swap(0x00)=0x00 ^ 0xA5 = 0xA5
        // 'a' = 0x61, 0x00 => swap(0x61)=0x16 ^ 0xA5 = 0xB3; swap(0x00)=0x00 ^ 0xA5 = 0xA5
        let enc = encode_password("sa");
        assert_eq!(enc, vec![0x92, 0xA5, 0xB3, 0xA5]);
        assert_eq!(decode_password(&enc), "sa");

        // Round-trip complex ASCII + Unicode + empty passwords
        for pw in ["", "P@ssw0rd!123", "Str0ng#Key_2026", "café€日本語"] {
            let obfuscated = encode_password(pw);
            assert_eq!(decode_password(&obfuscated), pw);
        }
    }

    #[test]
    fn login7_intencao_de_leitura_usa_apenas_o_bit_de_type_flags() {
        for version in [TDS_7_3B, TDS_7_4, TDS_8_0] {
            for flags in [0x00, 0x40, 0x20, 0x60] {
                let request = Login7Request { tds_version: version, type_flags: flags, option_flags2: 0x20, ..Default::default() };
                let parsed = parse_login7(&encode_login7(&request)).unwrap();
                assert_eq!(parsed.type_flags, flags);
                assert_eq!(parsed.read_only_intent(), version != TDS_7_3B && flags & 0x20 != 0);
            }
        }
    }

    #[test]
    fn test_login7_full_roundtrip() {
        let req = Login7Request {
            length: 0,
            tds_version: TDS_7_4,
            packet_size: 4096,
            client_prog_ver: 0x0700_0001,
            client_pid: 12345,
            connection_id: 99,
            option_flags1: 0xE0,
            option_flags2: 0x03,
            type_flags: 0x00,
            option_flags3: 0x00,
            client_time_zone: -180,
            client_lcid: 0x0000_0409,
            host_name: "WORKSTATION-01".into(),
            username: "sa".into(),
            password: "MySuperSecret!Password99".into(),
            app_name: "sqlcmd".into(),
            server_name: "localhost,1433".into(),
            clt_int_name: "ODBC".into(),
            language: "us_english".into(),
            database: "AdventureWorks".into(),
            client_id: [0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02],
            sspi: vec![0x4E, 0x54, 0x4C, 0x4D],
            attach_db_file: "C:\\data\\mydb.mdf".into(),
            change_password: "NewPassword#2026".into(),
            extension: vec![0x01, 0x02, 0x03],
        };

        let wire = encode_login7(&req);
        let parsed = parse_login7(&wire).expect("parse_login7 failed");

        assert_eq!(parsed.length as usize, wire.len());
        assert_eq!(parsed.tds_version, TDS_7_4);
        assert_eq!(parsed.packet_size, 4096);
        assert_eq!(parsed.client_prog_ver, 0x0700_0001);
        assert_eq!(parsed.client_pid, 12345);
        assert_eq!(parsed.connection_id, 99);
        assert_eq!(parsed.option_flags1, 0xE0);
        assert_eq!(parsed.option_flags2, 0x03);
        assert_eq!(parsed.client_time_zone, -180);
        assert_eq!(parsed.client_lcid, 0x0000_0409);
        assert_eq!(parsed.host_name, "WORKSTATION-01");
        assert_eq!(parsed.username, "sa");
        assert_eq!(parsed.password, "MySuperSecret!Password99");
        assert_eq!(parsed.app_name, "sqlcmd");
        assert_eq!(parsed.server_name, "localhost,1433");
        assert_eq!(parsed.clt_int_name, "ODBC");
        assert_eq!(parsed.language, "us_english");
        assert_eq!(parsed.database, "AdventureWorks");
        assert_eq!(parsed.client_id, [0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02]);
        assert_eq!(parsed.sspi, vec![0x4E, 0x54, 0x4C, 0x4D]);
        assert_eq!(parsed.attach_db_file, "C:\\data\\mydb.mdf");
        assert_eq!(parsed.change_password, "NewPassword#2026");
        assert_eq!(parsed.extension, vec![0x01, 0x02, 0x03]);

        // Backward-compatible wrapper also returns decoded credentials
        let (u, p) = parse_login7_username_password(&wire);
        assert_eq!(u, "sa");
        assert_eq!(p, "MySuperSecret!Password99");
    }

    #[test]
    fn test_login7_tds_version_negotiation_including_tds8() {
        assert_eq!(negotiate_tds_version(TDS_7_1).unwrap(), TDS_7_1);
        assert_eq!(negotiate_tds_version(TDS_7_1_REV1).unwrap(), TDS_7_1_REV1);
        assert_eq!(negotiate_tds_version(TDS_7_2).unwrap(), TDS_7_2);
        assert_eq!(negotiate_tds_version(TDS_7_3A).unwrap(), TDS_7_3A);
        assert_eq!(negotiate_tds_version(TDS_7_3B).unwrap(), TDS_7_3B);
        assert_eq!(negotiate_tds_version(TDS_7_4).unwrap(), TDS_7_4);
        assert_eq!(negotiate_tds_version(TDS_8_0).unwrap(), TDS_8_0);
        assert!(negotiate_tds_version(0x0402_0000).is_err());

        // TDS 8.0 Login7 round-trip
        let req = Login7Request {
            tds_version: TDS_8_0,
            username: "admin".into(),
            password: "secret".into(),
            database: "master".into(),
            ..Default::default()
        };
        let wire = encode_login7(&req);
        let parsed = parse_login7(&wire).unwrap();
        assert_eq!(parsed.tds_version, TDS_8_0);
        assert_eq!(parsed.username, "admin");
        assert_eq!(parsed.password, "secret");
        assert_eq!(parsed.database, "master");
    }

    /// P3: LOGIN7 FeatureExt (MS-TDS 2.2.6.4): ibFeatureExtLong aponta o bloco; ids desconhecidos sao listados
    /// sem erro; bloco truncado so encerra a lista.
    #[test]
    fn test_login7_feature_ext_parse_and_ack() {
        let mut fe = vec![0x10, 4, 0, 0, 0, b'a', 0, b'b', 0]; // USERAGENT
        fe.extend_from_slice(&[FEATURE_JSONSUPPORT, 1, 0, 0, 0, 1]);
        fe.extend_from_slice(&[FEATURE_VECTORSUPPORT, 1, 0, 0, 0, 2]);
        fe.extend_from_slice(&[0x77, 0, 0, 0, 0, 0xFF]); // id desconhecido sem dados + TERMINATOR
        let base = encode_login7(&Login7Request { username: "sa".into(), extension: vec![0; 4], ..Default::default() });
        let mut wire = base.clone();
        let off = wire.len() as u32;
        wire.extend_from_slice(&fe);
        let ib_ext = u16::from_le_bytes([wire[56], wire[57]]) as usize;
        wire[ib_ext..ib_ext + 4].copy_from_slice(&off.to_le_bytes());
        let total = wire.len() as u32;
        wire[0..4].copy_from_slice(&total.to_le_bytes());

        let req = parse_login7(&wire).unwrap();
        assert_eq!(req.username, "sa");
        let f = parse_login7_feature_ext(&wire, &req.extension);
        let ids: Vec<u8> = f.iter().map(|(i, _)| *i).collect();
        assert_eq!(ids, vec![0x10, FEATURE_JSONSUPPORT, FEATURE_VECTORSUPPORT, 0x77]);
        assert_eq!(f[2].1, vec![2]);

        let mut cut = wire.clone();
        cut.truncate(off as usize + 3);
        assert!(parse_login7_feature_ext(&cut, &req.extension).is_empty());
        assert!(parse_login7_feature_ext(&wire, &[]).is_empty());

        assert_eq!(
            encode_feature_ext_ack(&[(FEATURE_JSONSUPPORT, vec![1])]),
            vec![0xAE, 0x0D, 1, 0, 0, 0, 1, 0xFF]
        );
    }

    #[test]
    fn test_login_ack_exact_length_and_version_byte_order() {
        let ack = encode_login_ack();
        assert_eq!(ack[0], TOKEN_LOGINACK);
        let declared_len = u16::from_le_bytes([ack[1], ack[2]]) as usize;
        // Length MUST equal bytes AFTER the 2-byte length field (total - 3).
        assert_eq!(declared_len, ack.len() - 3);
        assert_eq!(ack[3], 0x01); // interface = SQL_TSQL
        // TDS 7.4 version in network byte order (big-endian)
        assert_eq!(&ack[4..8], &[0x74, 0x00, 0x00, 0x04]);
        // ProgName = "casSQL" (6 chars = 12 bytes)
        assert_eq!(ack[8], 6);
        assert_eq!(ack.len(), 1 + 2 + 1 + 4 + 1 + 12 + 4);
        assert_eq!(declared_len, 22);
        // ProgVersion: 17.0.1000
        assert_eq!(&ack[21..25], &[17, 0, 0x03, 0xE8]);

        // TDS 8.0 LOGINACK
        let ack8 = encode_login_ack_full(TDS_8_0, "Microsoft SQL Server", 17, 0, 1000);
        assert_eq!(u16::from_le_bytes([ack8[1], ack8[2]]) as usize, ack8.len() - 3);
        assert_eq!(&ack8[4..8], &[0x08, 0x00, 0x00, 0x00]);
    }

    #[test]
    fn test_envchange_routing_formato_e_limites() {
        let token = encode_envchange_routing("a😀", 0x1234).unwrap();
        assert_eq!(token, [0xe3, 16, 0, 20, 11, 0, 0, 0x34, 0x12, 3, 0,
            0x61, 0, 0x3d, 0xd8, 0, 0xde, 0, 0]);
        assert!(encode_envchange_routing("a", 0).is_err());
        let max = encode_envchange_routing(&"a".repeat(32762), u16::MAX).unwrap();
        assert_eq!(u16::from_le_bytes([max[1], max[2]]) as usize, max.len() - 3);
        assert_eq!(u16::from_le_bytes([max[4], max[5]]) as usize, max.len() - 8);
        assert_eq!(&max[max.len() - 2..], &[0, 0]);
        assert!(encode_envchange_routing(&"a".repeat(32763), 1).is_err());
        assert!(encode_envchange_routing(&"a".repeat(32766), 1).is_err());
        assert!(encode_envchange_routing(&"a".repeat(65536), 1).is_err());
    }

    #[test]
    fn test_envchange_tokens_exact_wire_format() {
        // Database
        let db = encode_envchange_database("appdb", "master");
        assert_eq!(db[0], TOKEN_ENVCHANGE);
        assert_eq!(u16::from_le_bytes([db[1], db[2]]) as usize, db.len() - 3);
        assert_eq!(db[3], ENVCHANGE_DATABASE);
        assert_eq!(db[4], 5); // "appdb" = 5 chars
        assert_eq!(db[4 + 1 + 10], 6); // "master" = 6 chars

        // Collation
        let col = encode_envchange_collation(&DEFAULT_COLLATION);
        assert_eq!(col[0], TOKEN_ENVCHANGE);
        assert_eq!(u16::from_le_bytes([col[1], col[2]]) as usize, col.len() - 3);
        assert_eq!(col[3], ENVCHANGE_SQL_COLLATION);
        assert_eq!(col[4], 5);
        assert_eq!(&col[5..10], &DEFAULT_COLLATION);
        assert_eq!(col[10], 0); // old empty

        // Packet size
        let ps = encode_envchange_packet_size(8192, 4096);
        assert_eq!(ps[0], TOKEN_ENVCHANGE);
        assert_eq!(u16::from_le_bytes([ps[1], ps[2]]) as usize, ps.len() - 3);
        assert_eq!(ps[3], ENVCHANGE_PACKET_SIZE);
        assert_eq!(ps[4], 4); // "8192"

        // Begin/Commit/Rollback transaction
        let desc = [1, 2, 3, 4, 5, 6, 7, 8];
        let beg = encode_envchange_begin_tran(desc);
        assert_eq!(beg[0], TOKEN_ENVCHANGE);
        assert_eq!(u16::from_le_bytes([beg[1], beg[2]]), 11);
        assert_eq!(beg[3], ENVCHANGE_BEGIN_TRAN);
        assert_eq!(beg[4], 8);
        assert_eq!(&beg[5..13], &desc);
        assert_eq!(beg[13], 0);

        let com = encode_envchange_commit_tran(desc);
        assert_eq!(com[0], TOKEN_ENVCHANGE);
        assert_eq!(u16::from_le_bytes([com[1], com[2]]), 11);
        assert_eq!(com[3], ENVCHANGE_COMMIT_TRAN);
        assert_eq!(com[4], 0);
        assert_eq!(com[5], 8);
        assert_eq!(&com[6..14], &desc);

        let rb = encode_envchange_rollback_tran(desc);
        assert_eq!(rb[0], TOKEN_ENVCHANGE);
        assert_eq!(u16::from_le_bytes([rb[1], rb[2]]), 11);
        assert_eq!(rb[3], ENVCHANGE_ROLLBACK_TRAN);
        assert_eq!(rb[4], 0);
        assert_eq!(rb[5], 8);
        assert_eq!(&rb[6..14], &desc);
    }

    // -------------------------------------------------------------------------
    // 3. Tokens: ERROR, INFO, DONE/DONEPROC/DONEINPROC, RETURNSTATUS/VALUE, Typed Rows
    // -------------------------------------------------------------------------

    #[test]
    fn test_error_and_info_exact_length() {
        let err = encode_error_full(2627, 1, 14, "Violation of PK", "casSQL", "usp_ins", 42);
        assert_eq!(err[0], TOKEN_ERROR);
        let len = u16::from_le_bytes([err[1], err[2]]) as usize;
        assert_eq!(len, err.len() - 3);
        assert_eq!(i32::from_le_bytes([err[3], err[4], err[5], err[6]]), 2627);
        assert_eq!(err[7], 1); // state
        assert_eq!(err[8], 14); // severity
        // Trailing 4 bytes are line number = 42
        let tail = &err[err.len() - 4..];
        assert_eq!(i32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]), 42);

        let info = encode_info("Changed database context to 'master'.");
        assert_eq!(info[0], TOKEN_INFO);
        assert_eq!(u16::from_le_bytes([info[1], info[2]]) as usize, info.len() - 3);
        assert_eq!(info[8], 0); // severity 0 for INFO!
    }

    #[test]
    fn test_done_8byte_rowcount_and_variants() {
        let d = encode_done(0x1_0000_0005usize);
        assert_eq!(d.len(), 13);
        assert_eq!(d[0], TOKEN_DONE);
        assert_eq!(u16::from_le_bytes([d[1], d[2]]), DONE_COUNT);
        assert_eq!(u16::from_le_bytes([d[3], d[4]]), 0);
        assert_eq!(
            u64::from_le_bytes(d[5..13].try_into().unwrap()),
            0x1_0000_0005u64
        );

        let dp = encode_doneproc(DONE_MORE | DONE_COUNT, 0x00C1, 17);
        assert_eq!(dp.len(), 13);
        assert_eq!(dp[0], TOKEN_DONEPROC);
        assert_eq!(u16::from_le_bytes([dp[1], dp[2]]), DONE_MORE | DONE_COUNT);
        assert_eq!(u16::from_le_bytes([dp[3], dp[4]]), 0x00C1);
        assert_eq!(u64::from_le_bytes(dp[5..13].try_into().unwrap()), 17);

        let dip = encode_doneinproc(DONE_ERROR, 0x00E0, 0);
        assert_eq!(dip.len(), 13);
        assert_eq!(dip[0], TOKEN_DONEINPROC);
        assert_eq!(u16::from_le_bytes([dip[1], dip[2]]), DONE_ERROR);

        let attn = encode_attention_ack();
        assert_eq!(attn.len(), 13);
        assert_eq!(attn[0], TOKEN_DONE);
        assert_eq!(u16::from_le_bytes([attn[1], attn[2]]), DONE_ATTN);
        assert_eq!(u64::from_le_bytes(attn[5..13].try_into().unwrap()), 0);
    }

    #[test]
    fn test_returnstatus_and_returnvalue() {
        let rs = encode_returnstatus(-42);
        assert_eq!(rs.len(), 5);
        assert_eq!(rs[0], TOKEN_RETURNSTATUS);
        assert_eq!(i32::from_le_bytes([rs[1], rs[2], rs[3], rs[4]]), -42);

        let rv = encode_returnvalue("@out_id", &SqlValue::I32(999));
        assert_eq!(rv[0], TOKEN_RETURNVALUE);
        assert_eq!(u16::from_le_bytes([rv[1], rv[2]]), 0); // ordinal
        assert_eq!(rv[3], 7); // "@out_id" = 7 chars
        // After ordinal(2) + B_VARCHAR(1 + 14) = offset 18: status=0x01, UserType(4), Flags(2), TYPE_INFO([0x26, 4]), Val([4, 999 LE])
        assert_eq!(rv[18], 0x01);
        assert_eq!(&rv[25..27], &[TYPE_INTN, 4]);
        assert_eq!(rv[27], 4);
        assert_eq!(i32::from_le_bytes(rv[28..32].try_into().unwrap()), 999);
    }

    #[test]
    fn test_typed_colmetadata_and_row_all_types_and_nulls() {
        let tiny = [ColumnSpec::new("cluster_type", SqlType::TinyInt, true)];
        assert_eq!(&encode_typed_colmetadata(&tiny)[9..11], &[TYPE_INTN, 1]);
        assert_eq!(encode_typed_row(&tiny, &[SqlValue::I8(2)]), [TOKEN_ROW, 1, 2]);
        assert_eq!(encode_typed_row(&tiny, &[SqlValue::I8(u8::MAX as i8)]), [TOKEN_ROW, 1, u8::MAX]);
        let numeric = [ColumnSpec::new("last_hardened_lsn", SqlType::Numeric { precision: 25, scale: 0 }, true)];
        assert_eq!(&encode_typed_colmetadata(&numeric)[9..13], &[TYPE_NUMERICN, 13, 25, 0]);
        assert_eq!(encode_typed_row(&numeric, &[SqlValue::Null]), [TOKEN_ROW, 0]);
        let lsn = encode_typed_row(&numeric, &[SqlValue::Decimal { value: i128::from(u64::MAX), scale: 0 }]);
        assert_eq!(lsn, [TOKEN_ROW, 13, 1, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 0]);

        let guid = [
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E,
            0x0F, 0x10,
        ];
        let cols = vec![
            ColumnSpec::new("c_bit", SqlType::Bit, true),
            ColumnSpec::new("c_tiny", SqlType::TinyInt, true),
            ColumnSpec::new("c_small", SqlType::SmallInt, true),
            ColumnSpec::new("c_int", SqlType::Int, false),
            ColumnSpec::new("c_big", SqlType::BigInt, true),
            ColumnSpec::new("c_real", SqlType::Real, true),
            ColumnSpec::new("c_flt", SqlType::Float { n: 53 }, true),
            ColumnSpec::new("c_dec", SqlType::Decimal { precision: 10, scale: 2 }, true),
            ColumnSpec::new("c_money", SqlType::Money, true),
            ColumnSpec::new("c_vc", SqlType::VarChar { max: Some(50) }, true),
            ColumnSpec::new("c_nvc", SqlType::NVarChar { max: Some(50) }, true),
            ColumnSpec::new("c_nvc_max", SqlType::NVarChar { max: None }, true),
            ColumnSpec::new("c_bin", SqlType::VarBinary { max: Some(16) }, true),
            ColumnSpec::new("c_date", SqlType::Date, true),
            ColumnSpec::new("c_time", SqlType::Time { scale: 6 }, true),
            ColumnSpec::new("c_dt2", SqlType::DateTime2 { scale: 6 }, true),
            ColumnSpec::new("c_dto", SqlType::DateTimeOffset { scale: 6 }, true),
            ColumnSpec::new("c_dt", SqlType::DateTime, true),
            ColumnSpec::new("c_guid", SqlType::UniqueIdentifier, true),
        ];

        let meta = encode_typed_colmetadata(&cols);
        assert_eq!(meta[0], TOKEN_COLMETADATA);
        assert_eq!(u16::from_le_bytes([meta[1], meta[2]]) as usize, cols.len());

        // Non-null values row
        let dt_2025_01_01_noon_us: i64 = 20089 * TICKS_PER_DAY + 12 * 3600 * 10_000_000;
        let vals = vec![
            SqlValue::Bool(true),
            SqlValue::I8(7),
            SqlValue::I16(-300),
            SqlValue::I32(123_456),
            SqlValue::I64(-9_876_543_210),
            SqlValue::F32(1.5),
            SqlValue::F64(123.456_789),
            SqlValue::Decimal {
                value: -12345,
                scale: 2,
            },
            SqlValue::Decimal {
                value: 12_345_678_901_234, // > 32-bit to verify hi/lo word order!
                scale: 4,
            },
            SqlValue::String("hello".into()),
            SqlValue::String("olá".into()),
            SqlValue::String("plp_text".into()),
            SqlValue::Bytes(vec![0xCA, 0xFE, 0xBA, 0xBE]),
            SqlValue::Date(20089), // 2025-01-01
            SqlValue::Time(432_001_234_560), // 12:00:00.123456
            SqlValue::DateTime(dt_2025_01_01_noon_us),
            SqlValue::DateTimeOffset(dt_2025_01_01_noon_us, -3 * 3600), // UTC-03:00
            SqlValue::DateTime(dt_2025_01_01_noon_us),
            SqlValue::Guid(guid),
        ];

        let row = encode_typed_row(&cols, &vals);
        assert_eq!(row[0], TOKEN_ROW);

        // Verify byte-exact parsing of each column's value by checking key fields
        let mut p = 1usize;
        // c_bit: [1, 1]
        assert_eq!(&row[p..p + 2], &[1, 1]);
        p += 2;
        // c_tiny: [1, 7]
        assert_eq!(&row[p..p + 2], &[1, 7]);
        p += 2;
        // c_small: [2, -300 LE]
        assert_eq!(row[p], 2);
        assert_eq!(i16::from_le_bytes([row[p + 1], row[p + 2]]), -300);
        p += 3;
        // c_int: [4, 123456 LE]
        assert_eq!(row[p], 4);
        assert_eq!(
            i32::from_le_bytes(row[p + 1..p + 5].try_into().unwrap()),
            123_456
        );
        p += 5;
        // c_big: [8, -9876543210 LE]
        assert_eq!(row[p], 8);
        assert_eq!(
            i64::from_le_bytes(row[p + 1..p + 9].try_into().unwrap()),
            -9_876_543_210
        );
        p += 9;
        // c_real: [4, 1.5 LE]
        assert_eq!(row[p], 4);
        assert_eq!(
            f32::from_le_bytes(row[p + 1..p + 5].try_into().unwrap()),
            1.5
        );
        p += 5;
        // c_flt: [8, 123.456_789 LE]
        assert_eq!(row[p], 8);
        assert_eq!(
            f64::from_le_bytes(row[p + 1..p + 9].try_into().unwrap()),
            123.456_789
        );
        p += 9;
        // c_dec (prec=10 => len 9: sign=0 negative + 8-byte magnitude 12345)
        assert_eq!(row[p], 9);
        assert_eq!(row[p + 1], 0); // negative!
        assert_eq!(
            u64::from_le_bytes(row[p + 2..p + 10].try_into().unwrap()),
            12345
        );
        p += 10;
        // c_money: [8, hi i32 LE, lo u32 LE]
        assert_eq!(row[p], 8);
        let m_hi = i32::from_le_bytes(row[p + 1..p + 5].try_into().unwrap()) as i64;
        let m_lo = u32::from_le_bytes(row[p + 5..p + 9].try_into().unwrap()) as i64;
        assert_eq!((m_hi << 32) | m_lo, 12_345_678_901_234_i64);
        p += 9;
        // c_vc: [5, 0, b"hello"]
        assert_eq!(u16::from_le_bytes([row[p], row[p + 1]]), 5);
        assert_eq!(&row[p + 2..p + 7], b"hello");
        p += 7;
        // c_nvc: [6, 0, UTF-16LE("olá")]
        assert_eq!(u16::from_le_bytes([row[p], row[p + 1]]), 6);
        p += 8;
        // c_nvc_max (PLP): total_len(8) + chunk_len(4) + 16 bytes + terminator(4)
        assert_eq!(u64::from_le_bytes(row[p..p + 8].try_into().unwrap()), 16);
        assert_eq!(u32::from_le_bytes(row[p + 8..p + 12].try_into().unwrap()), 16);
        assert_eq!(u32::from_le_bytes(row[p + 28..p + 32].try_into().unwrap()), 0);
        p += 32;
        // c_bin: [4, 0, CA FE BA BE]
        assert_eq!(u16::from_le_bytes([row[p], row[p + 1]]), 4);
        assert_eq!(&row[p + 2..p + 6], &[0xCA, 0xFE, 0xBA, 0xBE]);
        p += 6;
        // c_date: [3, (20089 + 719162) u24 LE]
        assert_eq!(row[p], 3);
        let d0001 = u32::from_le_bytes([row[p + 1], row[p + 2], row[p + 3], 0]);
        assert_eq!(d0001, (20089 + DAYS_0001_TO_1970) as u32);
        p += 4;
        // c_time (scale=6 => 5 bytes)
        assert_eq!(row[p], 5);
        p += 6;
        // c_dt2 (scale=6 => 5 + 3 = 8 bytes)
        assert_eq!(row[p], 8);
        p += 9;
        // c_dto (scale=6 => 5 + 3 + 2 = 10 bytes, tz = -180 min)
        assert_eq!(row[p], 10);
        assert_eq!(i16::from_le_bytes([row[p + 9], row[p + 10]]), -180);
        p += 11;
        // c_dt (8 bytes: days_since_1900 + ticks_300hz)
        assert_eq!(row[p], 8);
        assert_eq!(
            i32::from_le_bytes(row[p + 1..p + 5].try_into().unwrap()),
            (20089 + DAYS_1900_TO_1970) as i32
        );
        assert_eq!(
            u32::from_le_bytes(row[p + 5..p + 9].try_into().unwrap()),
            12 * 3600 * 300
        );
        p += 9;
        // c_guid: [16, guid]
        assert_eq!(row[p], 16);
        assert_eq!(&row[p + 1..p + 17], &cassql_types::guid_swap(guid));
        p += 17;
        assert_eq!(p, row.len());

        // All-NULLs row
        let nulls = vec![SqlValue::Null; cols.len()];
        let null_row = encode_typed_row(&cols, &nulls);
        assert_eq!(null_row[0], TOKEN_ROW);
        // 15 byte-prefixed NULLs (1 byte each = 15) + 3 u16-prefixed NULLs (2 bytes each = 6) + 1 PLP NULL (8 bytes) = 29 + 1 token = 30 bytes!
        assert_eq!(null_row.len(), 30);
    }

    // -------------------------------------------------------------------------
    // 4. ALL_HEADERS, SQL Batch, RPC (sp_executesql), TransactionManager
    // -------------------------------------------------------------------------

    #[test]
    fn test_all_headers_and_sql_batch() {
        let txn_desc = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        let mut payload = encode_all_headers(txn_desc, 1);
        for u in "SELECT 1 AS a".encode_utf16() {
            payload.extend_from_slice(&u.to_le_bytes());
        }

        let batch = parse_sql_batch_full(&payload).unwrap();
        assert_eq!(batch.headers.transaction_descriptor, txn_desc);
        assert_eq!(batch.headers.outstanding_request_count, 1);
        assert_eq!(batch.headers.total_length, 22);
        assert_eq!(batch.sql, "SELECT 1 AS a");
        assert_eq!(parse_sql_batch(&payload), "SELECT 1 AS a");
    }

    #[test]
    fn test_rpc_sp_executesql_roundtrip() {
        let txn_desc = [0xAA, 0xBB, 0xCC, 0xDD, 0x01, 0x02, 0x03, 0x04];
        let guid = [7u8; 16];
        let req = RpcRequest {
            headers: AllHeaders {
                transaction_descriptor: txn_desc,
                outstanding_request_count: 1,
                total_length: 22,
            },
            proc: RpcProc::Special(SpecialProcId::SpExecuteSql),
            option_flags: RPC_OPT_WITH_RECOMP,
            params: vec![
                RpcParam {
                    name: String::new(),
                    status_flags: 0,
                    sql_type: SqlType::NVarChar { max: Some(4000) },
                    value: SqlValue::String(
                        "SELECT * FROM users WHERE id = @id AND balance > @bal".into(),
                    ),
                },
                RpcParam {
                    name: String::new(),
                    status_flags: 0,
                    sql_type: SqlType::NVarChar { max: Some(4000) },
                    value: SqlValue::String("@id int, @bal decimal(10,2), @out int OUTPUT".into()),
                },
                RpcParam {
                    name: "@id".into(),
                    status_flags: 0,
                    sql_type: SqlType::Int,
                    value: SqlValue::I32(42),
                },
                RpcParam {
                    name: "@bal".into(),
                    status_flags: 0,
                    sql_type: SqlType::Decimal {
                        precision: 10,
                        scale: 2,
                    },
                    value: SqlValue::Decimal {
                        value: -9950,
                        scale: 2,
                    },
                },
                RpcParam {
                    name: "@out".into(),
                    status_flags: PARAM_STATUS_BY_REF,
                    sql_type: SqlType::Int,
                    value: SqlValue::Null,
                },
                RpcParam {
                    name: "@note".into(),
                    status_flags: 0,
                    sql_type: SqlType::NVarChar { max: None },
                    value: SqlValue::String("PLP Unicode 🎉".into()),
                },
                RpcParam {
                    name: "@gid".into(),
                    status_flags: 0,
                    sql_type: SqlType::UniqueIdentifier,
                    value: SqlValue::Guid(guid),
                },
                RpcParam {
                    name: "@when".into(),
                    status_flags: 0,
                    sql_type: SqlType::DateTimeOffset { scale: 6 },
                    value: SqlValue::DateTimeOffset(
                        20089 * TICKS_PER_DAY + 36_000_000_000,
                        -180 * 60,
                    ),
                },
            ],
        };

        let wire = encode_rpc_request(&req);
        let parsed = parse_rpc(&wire).expect("parse_rpc failed");

        assert_eq!(parsed.headers.transaction_descriptor, txn_desc);
        assert_eq!(parsed.headers.outstanding_request_count, 1);
        assert_eq!(parsed.proc, RpcProc::Special(SpecialProcId::SpExecuteSql));
        assert_eq!(parsed.option_flags, RPC_OPT_WITH_RECOMP);
        assert_eq!(parsed.params.len(), 8);
        assert_eq!(parsed.params[2].name, "@id");
        assert_eq!(parsed.params[2].value, SqlValue::I32(42));
        assert_eq!(
            parsed.params[3].value,
            SqlValue::Decimal {
                value: -9950,
                scale: 2
            }
        );
        assert!(parsed.params[4].is_output());
        assert_eq!(parsed.params[4].value, SqlValue::Null);
        assert_eq!(
            parsed.params[5].value,
            SqlValue::String("PLP Unicode 🎉".into())
        );
        assert_eq!(parsed.params[6].value, SqlValue::Guid(guid));
        assert_eq!(
            parsed.params[7].value,
            SqlValue::DateTimeOffset(20089 * TICKS_PER_DAY + 36_000_000_000, -180 * 60)
        );
    }

    #[test]
    fn test_rpc_named_proc_and_special_proc_ids() {
        for id in 1u16..=15 {
            let sp = SpecialProcId::from_u16(id).unwrap();
            assert!(!sp.name().is_empty());
        }

        let req = RpcRequest {
            headers: AllHeaders {
                transaction_descriptor: [0; 8],
                outstanding_request_count: 1,
                total_length: 22,
            },
            proc: RpcProc::Named("dbo.usp_get_orders".into()),
            option_flags: RPC_OPT_NO_METADATA,
            params: vec![RpcParam {
                name: "@cust_id".into(),
                status_flags: 0,
                sql_type: SqlType::BigInt,
                value: SqlValue::I64(777),
            }],
        };
        let wire = encode_rpc_request(&req);
        let parsed = parse_rpc(&wire).unwrap();
        assert_eq!(parsed.proc, RpcProc::Named("dbo.usp_get_orders".into()));
        assert_eq!(parsed.option_flags, RPC_OPT_NO_METADATA);
        assert_eq!(parsed.params[0].value, SqlValue::I64(777));
    }

    #[test]
    fn test_transaction_manager_all_request_types() {
        let txn_desc = [9, 8, 7, 6, 5, 4, 3, 2];
        let hdr = AllHeaders {
            transaction_descriptor: txn_desc,
            outstanding_request_count: 1,
            total_length: 22,
        };

        // BEGIN XACT with Serializable isolation and name
        let begin_req = TransactionManagerRequest {
            headers: hdr.clone(),
            request_type: TmRequestType::BeginXact,
            isolation_level: Some(IsolationLevel::Serializable),
            name: Some("tx_orders".into()),
            flags: 0,
            chained_begin_isolation: None,
            chained_begin_name: None,
            payload: Vec::new(),
        };
        let wire = encode_transaction_manager(&begin_req);
        let parsed = parse_transaction_manager(&wire).unwrap();
        assert_eq!(parsed, begin_req);

        // SAVE XACT with savepoint name
        let save_req = TransactionManagerRequest {
            headers: hdr.clone(),
            request_type: TmRequestType::SaveXact,
            isolation_level: None,
            name: Some("sp_before_delete".into()),
            flags: 0,
            chained_begin_isolation: None,
            chained_begin_name: None,
            payload: Vec::new(),
        };
        let parsed_save = parse_transaction_manager(&encode_transaction_manager(&save_req)).unwrap();
        assert_eq!(parsed_save, save_req);

        // COMMIT XACT with chained BeginXact (flags = 0x01)
        let commit_req = TransactionManagerRequest {
            headers: hdr.clone(),
            request_type: TmRequestType::CommitXact,
            isolation_level: None,
            name: None,
            flags: 0x01,
            chained_begin_isolation: Some(IsolationLevel::Snapshot),
            chained_begin_name: Some("tx_next".into()),
            payload: Vec::new(),
        };
        let parsed_commit =
            parse_transaction_manager(&encode_transaction_manager(&commit_req)).unwrap();
        assert_eq!(parsed_commit, commit_req);

        // ROLLBACK XACT to savepoint
        let rb_req = TransactionManagerRequest {
            headers: hdr.clone(),
            request_type: TmRequestType::RollbackXact,
            isolation_level: None,
            name: Some("sp_before_delete".into()),
            flags: 0,
            chained_begin_isolation: None,
            chained_begin_name: None,
            payload: Vec::new(),
        };
        let parsed_rb = parse_transaction_manager(&encode_transaction_manager(&rb_req)).unwrap();
        assert_eq!(parsed_rb, rb_req);

        // PROPAGATE XACT with payload
        let prop_req = TransactionManagerRequest {
            headers: hdr,
            request_type: TmRequestType::PropagateXact,
            isolation_level: None,
            name: None,
            flags: 0,
            chained_begin_isolation: None,
            chained_begin_name: None,
            payload: vec![0xDE, 0xAD, 0xBE, 0xEF],
        };
        let parsed_prop =
            parse_transaction_manager(&encode_transaction_manager(&prop_req)).unwrap();
        assert_eq!(parsed_prop, prop_req);

        // GET_DTC_ADDRESS (0) & PROMOTE_XACT (6)
        let dtc_req = TransactionManagerRequest {
            headers: parsed_prop.headers.clone(),
            request_type: TmRequestType::GetDtcAddress,
            isolation_level: None,
            name: None,
            flags: 0,
            chained_begin_isolation: None,
            chained_begin_name: None,
            payload: Vec::new(),
        };
        assert_eq!(
            parse_transaction_manager(&encode_transaction_manager(&dtc_req)).unwrap(),
            dtc_req
        );

        let promote_req = TransactionManagerRequest {
            headers: parsed_prop.headers,
            request_type: TmRequestType::PromoteXact,
            isolation_level: None,
            name: None,
            flags: 0,
            chained_begin_isolation: None,
            chained_begin_name: None,
            payload: Vec::new(),
        };
        assert_eq!(
            parse_transaction_manager(&encode_transaction_manager(&promote_req)).unwrap(),
            promote_req
        );
    }

    #[test]
    fn test_login7_tds71_86byte_header() {
        // Construct a minimal TDS 7.1 LOGIN7 packet whose variable data begins at byte 86.
        let user_utf16: Vec<u8> = "sa"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        let pass_obf = encode_password("pwd");
        let mut buf = vec![0u8; 86];
        let total_len = (86 + user_utf16.len() + pass_obf.len()) as u32;
        buf[0..4].copy_from_slice(&total_len.to_le_bytes());
        buf[4..8].copy_from_slice(&TDS_7_1.to_le_bytes());
        buf[8..12].copy_from_slice(&4096u32.to_le_bytes());
        // ibUserName = 86, cchUserName = 2
        buf[40..42].copy_from_slice(&86u16.to_le_bytes());
        buf[42..44].copy_from_slice(&2u16.to_le_bytes());
        // ibPassword = 90, cchPassword = 3
        buf[44..46].copy_from_slice(&90u16.to_le_bytes());
        buf[46..48].copy_from_slice(&3u16.to_le_bytes());
        buf.extend_from_slice(&user_utf16);
        buf.extend_from_slice(&pass_obf);

        let parsed = parse_login7(&buf).expect("TDS 7.1 parse failed");
        assert_eq!(parsed.tds_version, TDS_7_1);
        assert_eq!(parsed.username, "sa");
        assert_eq!(parsed.password, "pwd");
        assert_eq!(parsed.change_password, "");
    }

    #[test]
    fn test_backward_compat_string_colmetadata_and_row() {
        let cols = vec!["id".to_string(), "name".to_string()];
        let meta = encode_colmetadata(&cols);
        assert_eq!(meta[0], TOKEN_COLMETADATA);
        assert_eq!(u16::from_le_bytes([meta[1], meta[2]]), 2);

        let row = encode_row(&["1".to_string(), "NULL".to_string()]);
        assert_eq!(row[0], TOKEN_ROW);
        // "1" => len 2 bytes + UTF-16LE '1' (0x31, 0x00); "NULL" => 0xFFFF
        assert_eq!(&row[1..], &[2, 0, b'1', 0, 0xFF, 0xFF]);
    }

    #[test]
    fn test_rpc_all_scalar_types_roundtrip() {
        let req = RpcRequest {
            headers: AllHeaders {
                transaction_descriptor: [0; 8],
                outstanding_request_count: 1,
                total_length: 22,
            },
            proc: RpcProc::Special(SpecialProcId::SpExecute),
            option_flags: 0,
            params: vec![
                RpcParam {
                    name: "@b".into(),
                    status_flags: 0,
                    sql_type: SqlType::Bit,
                    value: SqlValue::Bool(true),
                },
                RpcParam {
                    name: "@t".into(),
                    status_flags: 0,
                    sql_type: SqlType::TinyInt,
                    value: SqlValue::I8(5),
                },
                RpcParam {
                    name: "@s".into(),
                    status_flags: 0,
                    sql_type: SqlType::SmallInt,
                    value: SqlValue::I16(-12),
                },
                RpcParam {
                    name: "@r".into(),
                    status_flags: 0,
                    sql_type: SqlType::Real,
                    value: SqlValue::F32(2.25),
                },
                RpcParam {
                    name: "@f".into(),
                    status_flags: 0,
                    sql_type: SqlType::Float { n: 53 },
                    value: SqlValue::F64(-99.5),
                },
                RpcParam {
                    name: "@m".into(),
                    status_flags: 0,
                    sql_type: SqlType::Money,
                    value: SqlValue::Decimal {
                        value: 50_000_000_001_234,
                        scale: 4,
                    },
                },
                RpcParam {
                    name: "@sm".into(),
                    status_flags: 0,
                    sql_type: SqlType::SmallMoney,
                    value: SqlValue::Decimal {
                        value: -25000,
                        scale: 4,
                    },
                },
                RpcParam {
                    name: "@vc".into(),
                    status_flags: 0,
                    sql_type: SqlType::VarChar { max: Some(20) },
                    value: SqlValue::String("ascii".into()),
                },
                RpcParam {
                    name: "@vb".into(),
                    status_flags: 0,
                    sql_type: SqlType::VarBinary { max: Some(20) },
                    value: SqlValue::Bytes(vec![1, 2, 3]),
                },
                RpcParam {
                    name: "@d".into(),
                    status_flags: 0,
                    sql_type: SqlType::Date,
                    value: SqlValue::Date(20089),
                },
                RpcParam {
                    name: "@tm".into(),
                    status_flags: 0,
                    sql_type: SqlType::Time { scale: 7 },
                    value: SqlValue::Time(12_345_678),
                },
                RpcParam {
                    name: "@dt2".into(),
                    status_flags: 0,
                    sql_type: SqlType::DateTime2 { scale: 7 },
                    value: SqlValue::DateTime(20089 * TICKS_PER_DAY + 12_345_678),
                },
                RpcParam {
                    name: "@dt".into(),
                    status_flags: 0,
                    sql_type: SqlType::DateTime,
                    value: SqlValue::DateTime(20089 * TICKS_PER_DAY + 30_000_000),
                },
                RpcParam {
                    name: "@sdt".into(),
                    status_flags: 0,
                    sql_type: SqlType::SmallDateTime,
                    value: SqlValue::DateTime(20089 * TICKS_PER_DAY + 1_200_000_000),
                },
            ],
        };

        let wire = encode_rpc_request(&req);
        let parsed = parse_rpc(&wire).expect("parse_rpc scalar roundtrip failed");
        assert_eq!(parsed.params, req.params);
    }

    /// json (0xF4) e vector (0xF5) nativos: os bytes esperados aqui foram capturados de um SQL Server 2025
    /// (17.0.4025.3) real falando com o Microsoft.Data.SqlClient 8.0.0.
    #[test]
    fn test_json_vector_native_wire_matches_sql_server_2025() {
        let ti = |t: &SqlType| {
            let mut b = Vec::new();
            encode_type_info(&mut b, t);
            b
        };
        let val = |t: &SqlType, v: &SqlValue| {
            let mut b = Vec::new();
            encode_typed_value(&mut b, t, v);
            b
        };
        let json = SqlType::Json;
        let vec3 = SqlType::Vector { dims: 3 };

        // TYPE_INFO
        assert_eq!(ti(&json), vec![0xF4]);
        assert_eq!(ti(&vec3), vec![0xF5, 0x14, 0x00, 0x00]);

        // valores
        let doc = r#"{"a":1,"b":[true,null,"x"]}"#;
        let mut want = vec![0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x1B, 0, 0, 0];
        want.extend_from_slice(doc.as_bytes());
        want.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(val(&json, &SqlValue::String(doc.into())), want);
        // UTF-8 sem BOM
        assert_eq!(
            &val(&json, &SqlValue::String("{\"k\":\"é😀\"}".into()))[12..26],
            &[0x7B, 0x22, 0x6B, 0x22, 0x3A, 0x22, 0xC3, 0xA9, 0xF0, 0x9F, 0x98, 0x80, 0x22, 0x7D]
        );
        assert_eq!(val(&json, &SqlValue::Null), vec![0xFF; 8]);

        let v_bytes = [
            0x14, 0x00, 0xA9, 0x01, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x3F, 0x00, 0x00, 0x20, 0x40,
            0x00, 0x00, 0x50, 0xC0,
        ];
        assert_eq!(val(&vec3, &SqlValue::Vector(vec![1.0, 2.5, -3.25])), v_bytes);
        // linha gravada antes do tipo nativo (texto) sai com os mesmos bytes
        assert_eq!(
            val(&vec3, &SqlValue::String("[1.0000000e+000,2.5000000e+000,-3.2500000e+000]".into())),
            v_bytes
        );
        assert_eq!(val(&vec3, &SqlValue::Null), vec![0xFF, 0xFF]);

        // COLMETADATA: UserType 0 para json, 255 para vector; sem a contagem de CekTable (so vai com o recurso 0x04)
        let meta = encode_typed_colmetadata(&[ColumnSpec::new("j", json.clone(), true), ColumnSpec::new("v", vec3.clone(), true)]);
        assert_eq!(
            meta,
            vec![
                0x81, 0x02, 0x00, // token, 2 colunas
                0, 0, 0, 0, 0x01, 0x00, 0xF4, 0x01, 0x6A, 0x00, // j
                0xFF, 0, 0, 0, 0x01, 0x00, 0xF5, 0x14, 0x00, 0x00, 0x01, 0x76, 0x00, // v
            ]
        );

        // parametros RPC como o SqlClient os envia
        let mut wire = encode_all_headers([0u8; 8], 1);
        wire.extend_from_slice(&[0xFF, 0xFF, 0x0A, 0x00, 0x00, 0x00]); // sp_executesql, sem opcoes
        wire.extend_from_slice(&[0x02, 0x40, 0x00, 0x6A, 0x00, 0x00, 0xF4]); // @j json
        wire.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x07, 0, 0, 0]);
        wire.extend_from_slice(br#"{"p":1}"#);
        wire.extend_from_slice(&[0, 0, 0, 0]);
        wire.extend_from_slice(&[0x02, 0x40, 0x00, 0x76, 0x00, 0x00, 0xF5, 0x14, 0x00, 0x00, 0x14, 0x00]); // @v vector(3)
        wire.extend_from_slice(&[
            0xA9, 0x01, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x3F, 0x00, 0x00, 0x10, 0xC0, 0xCD, 0xCC,
            0xCC, 0x3D,
        ]);
        wire.extend_from_slice(&[0x02, 0x40, 0x00, 0x6E, 0x00, 0x00, 0xF4]); // @n json NULL
        wire.extend_from_slice(&[0xFF; 8]);
        wire.extend_from_slice(&[0x02, 0x40, 0x00, 0x6F, 0x00, 0x01, 0xF5, 0x14, 0x00, 0x00, 0xFF, 0xFF]); // @o vector(3) OUTPUT NULL
        let rpc = parse_rpc(&wire).expect("parse_rpc");
        assert_eq!(rpc.params.len(), 4);
        assert_eq!((&rpc.params[0].sql_type, &rpc.params[0].value), (&json, &SqlValue::String(r#"{"p":1}"#.into())));
        assert_eq!((&rpc.params[1].sql_type, &rpc.params[1].value), (&vec3, &SqlValue::Vector(vec![1.5, -2.25, 0.1])));
        assert_eq!((&rpc.params[2].sql_type, &rpc.params[2].value), (&json, &SqlValue::Null));
        assert_eq!((&rpc.params[3].sql_type, &rpc.params[3].value), (&vec3, &SqlValue::Null));
        assert!(rpc.params[3].is_output());
        // ida e volta pelo proprio codificador
        assert_eq!(parse_rpc(&encode_rpc_request(&rpc)).unwrap().params, rpc.params);

        // float16 (tipo de elemento 1) nao e suportado: erro de protocolo em vez de ler lixo
        let mut f16 = encode_all_headers([0u8; 8], 1);
        f16.extend_from_slice(&[0xFF, 0xFF, 0x0A, 0x00, 0x00, 0x00, 0x02, 0x40, 0x00, 0x76, 0x00, 0x00, 0xF5, 0x0E, 0x00, 0x01, 0xFF, 0xFF]);
        assert!(parse_rpc(&f16).is_err());

        // RETURNVALUE: UserType 255 para vector, mesmo TYPE_INFO e mesmo valor
        let rv = encode_returnvalue_typed(3, "@o", 0x01, &vec3, &SqlValue::Vector(vec![1.5, -2.25, 0.1]));
        assert_eq!(&rv[..9], &[0xAC, 0x03, 0x00, 0x02, 0x40, 0x00, 0x6F, 0x00, 0x01]);
        assert_eq!(&rv[9..13], &[0xFF, 0x00, 0x00, 0x00]);
        assert_eq!(
            &rv[15..],
            &[
                0xF5, 0x14, 0x00, 0x00, 0x14, 0x00, 0xA9, 0x01, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x3F,
                0x00, 0x00, 0x10, 0xC0, 0xCD, 0xCC, 0xCC, 0x3D
            ]
        );
        let rj = encode_returnvalue_typed(3, "@o", 0x01, &json, &SqlValue::String(r#"{"p":1}"#.into()));
        assert_eq!(&rj[9..13], &[0, 0, 0, 0]);
        assert_eq!(&rj[15..28], &[0xF4, 0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x07, 0, 0, 0]);
    }
    #[test]
    fn udt_rpc_e_colmetadata_usam_cabecalhos_diferentes() {
        use cassql_types::{ClrUdtType, SqlType, SqlValue};
        let mut wire = encode_all_headers([0; 8], 1);
        wire.extend_from_slice(&[0xff, 0xff, 10, 0, 0, 0]);
        wire.extend_from_slice(&[0, 1, 0xf0, 1, b'D', 0, 1, b'S', 0, 1, b'T', 0]);
        let size = wire.len();
        wire.extend_from_slice(&2u64.to_le_bytes());
        wire.extend_from_slice(&[2, 0, 0, 0, 0x80, 0x35, 0, 0, 0, 0]);
        let req = parse_rpc(&wire).unwrap();
        assert_eq!(encode_rpc_request(&req), wire);
        assert_eq!(req.params[0].value, SqlValue::Bytes(vec![0x80, 0x35]));
        assert!(req.params[0].is_output());
        wire[size] = 3;
        assert!(parse_rpc(&wire).is_err());

        let ty = SqlType::ClrUdt(Box::new(ClrUdtType { database: "D".into(), schema: "S".into(), name: "T".into(),
            assembly_qualified_name: "C, A".into(), maximum: 2, byte_ordered: true }));
        let mut type_info = Vec::new();
        encode_type_info(&mut type_info, &ty);
        assert_eq!(type_info, [0xf0, 2, 0, 1, b'D', 0, 1, b'S', 0, 1, b'T', 0, 4, 0, b'C', 0, b',', 0, b' ', 0, b'A', 0]);
        let mut null = Vec::new();
        encode_typed_value(&mut null, &ty, &SqlValue::Null);
        assert_eq!(null, [0xff; 8]);
    }

    #[tokio::test]
    async fn test_read_packet_rejects_oversized_reassembled_message() {
        // 1. Multi-packet message exceeding limit (no EOM on first chunks)
        let payload = vec![0xABu8; 64];
        let mut wire = Vec::new();
        write_packet_with_options_async(&mut wire, PacketType::SqlBatch as u8, &payload, 1, 24)
            .await
            .unwrap();

        // Limit 32 < 64 => must fail with CasError::Protocol
        let mut slice = wire.as_slice();
        let err = read_packet_with_limit_async(&mut slice, 32).await.unwrap_err();
        assert!(matches!(err, cassql_core::CasError::Protocol(_)));

        // Limit 64 == 64 => must succeed
        let mut slice_ok = wire.as_slice();
        let pkt = read_packet_with_limit_async(&mut slice_ok, 64).await.unwrap();
        assert_eq!(pkt.data, payload);

        // 2. Single packet exceeding limit rejected before allocation
        let mut single = Vec::new();
        write_packet_with_options_async(&mut single, PacketType::SqlBatch as u8, &[1u8; 20], 1, 64)
            .await
            .unwrap();
        let mut single_slice = single.as_slice();
        let err = read_packet_with_limit_async(&mut single_slice, 10)
            .await
            .unwrap_err();
        assert!(matches!(err, cassql_core::CasError::Protocol(_)));

        // 3. Endless empty non-EOM continuation packets rejected
        let mut empty_loop = Vec::new();
        for id in 1u8..=20 {
            let hdr = PacketHeader {
                ptype: PacketType::SqlBatch as u8,
                status: STATUS_NORMAL,
                length: PACKET_HEADER_SIZE as u16,
                spid: 1,
                packet_id: id,
                window: 0,
            };
            empty_loop.extend_from_slice(&hdr.encode());
        }
        let mut empty_slice = empty_loop.as_slice();
        let err = read_packet_with_limit_async(&mut empty_slice, 1024)
            .await
            .unwrap_err();
        assert!(matches!(err, cassql_core::CasError::Protocol(_)));
    }

    #[test]
    fn test_rpc_decimal_overflow_17byte_high_bit_rejected() {
        let build_rpc_with_decimal = |sign: u8, mag_le: [u8; 16]| -> Vec<u8> {
            let mut buf = encode_all_headers([0; 8], 1);
            // Special proc sp_executesql
            buf.extend_from_slice(&0xFFFFu16.to_le_bytes());
            buf.extend_from_slice(&(SpecialProcId::SpExecuteSql as u16).to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes()); // option flags
            // Param "@d"
            buf.push(2);
            for u in "@d".encode_utf16() {
                buf.extend_from_slice(&u.to_le_bytes());
            }
            buf.push(0); // status_flags
            // TYPE_INFO: DECIMALN (0x6A), max_len=17, prec=38, scale=0
            buf.extend_from_slice(&[TYPE_DECIMALN, 17, 38, 0]);
            // Value: actual_len=17, sign, 16-byte LE magnitude
            buf.push(17);
            buf.push(sign);
            buf.extend_from_slice(&mag_le);
            buf
        };

        // Crafted 17-byte negative decimal with magnitude = 2^127 (i128::MAX + 1):
        // previously cast to i128::MIN and panicked on `-mag`!
        let mut high_bit_only = [0u8; 16];
        high_bit_only[15] = 0x80;
        let err = parse_rpc(&build_rpc_with_decimal(0x00, high_bit_only)).unwrap_err();
        assert!(matches!(err, cassql_core::CasError::Protocol(_)));

        // Positive magnitude = u128::MAX (> i128::MAX) must also error cleanly
        let err_pos = parse_rpc(&build_rpc_with_decimal(0x01, [0xFF; 16])).unwrap_err();
        assert!(matches!(err_pos, cassql_core::CasError::Protocol(_)));

        // Invalid sign byte (0x02) must error cleanly
        let err_sign = parse_rpc(&build_rpc_with_decimal(0x02, [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])).unwrap_err();
        assert!(matches!(err_sign, cassql_core::CasError::Protocol(_)));

        // Boundary valid: +/- i128::MAX must succeed
        let max_mag = (i128::MAX as u128).to_le_bytes();
        let ok_neg = parse_rpc(&build_rpc_with_decimal(0x00, max_mag)).unwrap();
        assert_eq!(
            ok_neg.params[0].value,
            SqlValue::Decimal {
                value: -i128::MAX,
                scale: 0
            }
        );
        let ok_pos = parse_rpc(&build_rpc_with_decimal(0x01, max_mag)).unwrap();
        assert_eq!(
            ok_pos.params[0].value,
            SqlValue::Decimal {
                value: i128::MAX,
                scale: 0
            }
        );
    }
}
