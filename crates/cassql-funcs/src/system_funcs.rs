use cassql_core::{CasError, CasResult};
use cassql_types::{SqlType, SqlValue};
use std::collections::HashMap;
use cassql_core::det;

use crate::{expect_args, expect_args_range, FuncContext};

/// Evaluates SQL Server system and metadata functions.
pub fn eval_system_func(
    name: &str,
    args: &[SqlValue],
    ctx: &FuncContext,
) -> Option<CasResult<SqlValue>> {
    match name {
        "@@VERSION" => Some(fn_version(args, ctx)),
        "@@MICROSOFTVERSION" => Some(fn_microsoftversion(args)),
        "@@DEF_SORTORDER_ID" => Some(fn_const_i32("@@DEF_SORTORDER_ID", args, 52)),
        "@@DEFAULT_LANGID" => Some(fn_const_i32("@@DEFAULT_LANGID", args, 0)),
        "@@LANGID" => Some(fn_const_i16("@@LANGID", args, 0)),
        "@@MAX_PRECISION" => Some(fn_const_i8("@@MAX_PRECISION", args, 38)),
        "@@REMSERVER" => Some(fn_const_null("@@REMSERVER", args)),
        "@@CPU_BUSY" | "@@IDLE" | "@@IO_BUSY" | "@@PACK_RECEIVED" | "@@PACK_SENT"
        | "@@PACKET_ERRORS" | "@@TOTAL_ERRORS" | "@@TOTAL_READ" | "@@TOTAL_WRITE" => {
            Some(fn_const_i32(name, args, 0))
        }
        "@@TIMETICKS" => Some(fn_const_i32("@@TIMETICKS", args, 31250)),
        "@@CONNECTIONS" => Some(fn_const_i32("@@CONNECTIONS", args, 1)),
        "@@IDENTITY" => Some(fn_identity(args, ctx)),
        "SCOPE_IDENTITY" => Some(fn_scope_identity(args, ctx)),
        "IDENT_CURRENT" => Some(fn_ident_current(args, ctx)),
        "@@ROWCOUNT" => Some(fn_rowcount(args, ctx)),
        "@@ERROR" => Some(fn_error(args, ctx)),
        "@@SPID" => Some(fn_spid(args, ctx)),
        "@@TRANCOUNT" => Some(fn_trancount(args, ctx)),
        "@@SERVERNAME" => Some(fn_servername(args, ctx)),
        "DB_NAME" => Some(fn_db_name(args, ctx)),
        "DB_ID" => Some(fn_db_id(args, ctx)),
        "SUSER_SNAME" => Some(fn_suser_sname(args, ctx)),
        "SUSER_NAME" => Some(fn_suser_sname(args, ctx)),
        "SUSER_SID" => Some(fn_suser_sid(args, ctx)),
        "SID_BINARY" => Some(fn_sid_binary(args)),
        "SUSER_ID" => Some(fn_suser_id(args, ctx)),
        "IS_OBJECTSIGNED" => Some(fn_zero_prop(args, 2)),
        "FN_SYSPOLICY_IS_AUTOMATION_ENABLED" => Some(fn_const_i32("FN_SYSPOLICY_IS_AUTOMATION_ENABLED", args, 0)),
        "CERT_ID" | "ASYMKEY_ID" | "SYMKEY_ID" | "KEY_ID" | "KEY_GUID" => {
            Some(fn_null_prop(args, 1))
        }
        "CURRENT_REQUEST_ID" => Some(fn_const_i16("CURRENT_REQUEST_ID", args, 0)),
        "CURRENT_TRANSACTION_ID" => Some(fn_const_i64("CURRENT_TRANSACTION_ID", args, 1)),
        "MIN_ACTIVE_ROWVERSION" => Some(fn_min_active_rowversion(args)),
        "OBJECT_SCHEMA_NAME" => Some(fn_object_schema_name(args)),
        "ORIGINAL_LOGIN" => Some(fn_original_login(args, ctx)),
        "SYSTEM_USER" => Some(fn_system_user(args, ctx)),
        "USER_NAME" => Some(fn_user_name(args, ctx)),
        "USER_ID" | "DATABASE_PRINCIPAL_ID" => Some(fn_user_id(args, ctx)),
        "CURRENT_USER" | "SESSION_USER" => Some(fn_current_user(args, ctx)),
        "HOST_NAME" => Some(fn_host_name(args, ctx)),
        "APP_NAME" => Some(fn_app_name(args, ctx)),
        "SERVERPROPERTY" => Some(fn_serverproperty(args, ctx)),
        "DATABASEPROPERTYEX" => Some(fn_databasepropertyex(args, ctx)),
        "DATABASEPROPERTY" => Some(fn_databaseproperty(args)),
        "FULLTEXTSERVICEPROPERTY" => Some(fn_fulltextserviceproperty(args)),
        "OBJECTPROPERTY" | "OBJECTPROPERTYEX" => Some(fn_objectproperty(args)),
        "COLUMNPROPERTY" => Some(fn_columnproperty(args)),
        "INDEXPROPERTY" => Some(fn_indexproperty(args)),
        "FILEPROPERTY" | "FILEGROUPPROPERTY" => Some(fn_zero_prop(args, 2)),
        "FILE_NAME" => Some(fn_file_name(args)),
        "FILE_ID" | "FILE_IDEX" => Some(fn_file_id(args)),
        "FILEGROUP_NAME" => Some(fn_filegroup_name(args)),
        "FILEGROUP_ID" => Some(fn_filegroup_id(args)),
        "TYPEPROPERTY" => Some(fn_zero_prop(args, 2)),
        "TYPE_NAME" => Some(fn_type_name(args)),
        "TYPE_ID" => Some(fn_type_id(args)),
        "LOGINPROPERTY" => Some(fn_loginproperty(args)),
        "SESSIONPROPERTY" => Some(fn_sessionproperty(args)),
        "ASSEMBLYPROPERTY" => Some(fn_null_prop(args, 2)),
        "PARSENAME" => Some(fn_parsename(args)),
        "HOST_ID" => Some(fn_host_id(args)),
        "PERMISSIONS" => Some(fn_permissions(args)),
        "CHECKSUM" | "BINARY_CHECKSUM" => Some(fn_checksum(args)),
        "COLLATIONPROPERTY" => Some(fn_collationproperty(args)),
        "CONNECTIONPROPERTY" => Some(fn_connectionproperty(args)),
        "CONTEXT_INFO" => Some(fn_const_null("CONTEXT_INFO", args)),
        "NEWID" => Some(fn_newid(args)),
        "NEWSEQUENTIALID" => Some(fn_newsequentialid(args)),
        "HASHBYTES" => Some(fn_hashbytes(args)),
        "SQL_VARIANT_PROPERTY" => Some(fn_sql_variant_property(args)),
        "SESSION_CONTEXT" => Some(fn_session_context(args)),
        // TYP:
        "ROWCOUNT_BIG" => Some(expect_args("ROWCOUNT_BIG", args, 0).map(|_| SqlValue::I64(ctx.rowcount))),
        "FN_VARBINTOHEXSTR" => Some(fn_varbintohexstr(args)),
        "FN_VARBINTOHEXSUBSTRING" => Some(fn_varbintohexsubstring(args)),
        "CRYPT_GEN_RANDOM" => Some(fn_crypt_gen_random(args)),
        "COMPRESS" => Some(fn_compress(args)),
        "DECOMPRESS" => Some(fn_decompress(args)),
        "PARSE" => Some(fn_parse(args, false)),
        "TRY_PARSE" => Some(fn_parse(args, true)),
        _ => None,
    }
}

/// Bytes of a value as SQL Server would hash/compress them: binary as is, text as cp1252 when every
/// char fits, else UTF-16LE. ponytail: o valor nao carrega varchar vs nvarchar; N'..' literal e tratado em exec.
pub(crate) fn value_bytes(v: &SqlValue) -> Vec<u8> {
    match v {
        SqlValue::Bytes(b) => b.clone(),
        other => {
            let s = other.to_string_repr();
            let fits = s.chars().all(|c| (c as u32) <= 0xFF);
            if fits {
                s.chars().map(|c| c as u32 as u8).collect()
            } else {
                s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
            }
        }
    }
}

/// `fn_varbintohexstr(varbinary)` -> `'0x0102ab'`.
fn fn_varbintohexstr(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("FN_VARBINTOHEXSTR", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let b = value_bytes(&args[0]);
    Ok(SqlValue::String(format!("0x{}", b.iter().map(|x| format!("{:02x}", x)).collect::<String>())))
}

/// `fn_varbintohexsubstring(add_0x, varbinary, start, length)`; start is 1-based, length 0 = to the end.
fn fn_varbintohexsubstring(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("FN_VARBINTOHEXSUBSTRING", args, 4)?;
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    let add = args[0].to_i64()? != 0;
    let b = value_bytes(&args[1]);
    let start = (args[2].to_i64()?.max(1) as usize - 1).min(b.len());
    let len = args[3].to_i64()?.max(0) as usize;
    let end = if len == 0 { b.len() } else { (start + len).min(b.len()) };
    let hex: String = b[start..end].iter().map(|x| format!("{:02x}", x)).collect();
    Ok(SqlValue::String(if add { format!("0x{}", hex) } else { hex }))
}

fn fn_crypt_gen_random(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args_range("CRYPT_GEN_RANDOM", args, 1, 2)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let n = args[0].to_i64()?;
    if !(1..=8000).contains(&n) {
        return Err(CasError::Sql { number: 8115, message: "Arithmetic overflow error converting expression to data type int.".into() });
    }
    let mut buf = vec![0u8; n as usize];
    det::fill_bytes(&mut buf);
    Ok(SqlValue::Bytes(buf))
}

/// `COMPRESS(expr)`: GZIP of the value's bytes (what SQL Server stores).
fn fn_compress(args: &[SqlValue]) -> CasResult<SqlValue> {
    use std::io::Write;
    expect_args("COMPRESS", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    // nvarchar/varchar text is compressed as UTF-16LE for nvarchar in SQL Server; here text keeps cp1252/UTF-16 by value_bytes.
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(&value_bytes(&args[0]))?;
    Ok(SqlValue::Bytes(enc.finish()?))
}

fn fn_decompress(args: &[SqlValue]) -> CasResult<SqlValue> {
    use std::io::Read;
    expect_args("DECOMPRESS", args, 1)?;
    let SqlValue::Bytes(b) = &args[0] else {
        return Ok(SqlValue::Null);
    };
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(b.as_slice()).read_to_end(&mut out).map_err(|_| CasError::Sql {
        number: 15004,
        message: "Invalid data supplied to DECOMPRESS.".into(),
    })?;
    Ok(SqlValue::Bytes(out))
}

fn fn_version(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args("@@VERSION", args, 0)?;
    Ok(SqlValue::String(ctx.version.clone()))
}

fn fn_microsoftversion(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("@@MICROSOFTVERSION", args, 0)?;
    // SQL Server 17.0.1000: (17 << 24) | (0 << 16) | 1000 = 0x110003E8 (285213672)
    Ok(SqlValue::I32(cassql_core::version::MICROSOFT_VERSION))
}

fn fn_const_i32(name: &str, args: &[SqlValue], v: i32) -> CasResult<SqlValue> {
    expect_args(name, args, 0)?;
    Ok(SqlValue::I32(v))
}

fn fn_const_i16(name: &str, args: &[SqlValue], v: i16) -> CasResult<SqlValue> {
    expect_args(name, args, 0)?;
    Ok(SqlValue::I16(v))
}

fn fn_const_i8(name: &str, args: &[SqlValue], v: i8) -> CasResult<SqlValue> {
    expect_args(name, args, 0)?;
    Ok(SqlValue::I8(v))
}

fn fn_const_i64(name: &str, args: &[SqlValue], v: i64) -> CasResult<SqlValue> {
    expect_args(name, args, 0)?;
    Ok(SqlValue::I64(v))
}

fn fn_min_active_rowversion(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("MIN_ACTIVE_ROWVERSION", args, 0)?;
    Ok(SqlValue::Bytes(vec![0, 0, 0, 0, 0, 0, 0, 1]))
}

fn fn_sid_binary(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("SID_BINARY", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::Bytes(vec![0x01]))
}

fn fn_object_schema_name(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args_range("OBJECT_SCHEMA_NAME", args, 1, 2)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::String("dbo".into()))
}

fn fn_const_null(name: &str, args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args(name, args, 0)?;
    Ok(SqlValue::Null)
}

fn fn_identity(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args("@@IDENTITY", args, 0)?;
    Ok(ctx.last_identity.map(SqlValue::I64).unwrap_or(SqlValue::Null))
}

fn fn_scope_identity(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args("SCOPE_IDENTITY", args, 0)?;
    Ok(ctx.scope_identity.map(SqlValue::I64).unwrap_or(SqlValue::Null))
}

fn fn_ident_current(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args("IDENT_CURRENT", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let table_key = args[0].to_string_repr().trim().to_ascii_lowercase();
    // Strip optional schema/brackets e.g. [dbo].[Users] -> users
    let stripped = table_key
        .rsplit('.')
        .next()
        .unwrap_or(&table_key)
        .trim_matches(|c| c == '[' || c == ']');
    for (k, v) in &ctx.ident_current {
        let k_norm = k
            .trim()
            .to_ascii_lowercase()
            .rsplit('.')
            .next()
            .unwrap_or("")
            .trim_matches(|c| c == '[' || c == ']')
            .to_string();
        if k_norm == stripped {
            return Ok(SqlValue::I64(*v));
        }
    }
    Ok(SqlValue::Null)
}

fn fn_rowcount(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args("@@ROWCOUNT", args, 0)?;
    Ok(SqlValue::I64(ctx.rowcount))
}

fn fn_error(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args("@@ERROR", args, 0)?;
    Ok(SqlValue::I32(ctx.error_num))
}

fn fn_spid(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args("@@SPID", args, 0)?;
    Ok(SqlValue::I16(ctx.spid))
}

fn fn_trancount(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args("@@TRANCOUNT", args, 0)?;
    Ok(SqlValue::I32(ctx.trancount))
}

fn fn_servername(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args("@@SERVERNAME", args, 0)?;
    Ok(SqlValue::String(ctx.server_name.clone()))
}

fn fn_db_name(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args_range("DB_NAME", args, 0, 1)?;
    if args.is_empty() {
        return Ok(SqlValue::String(ctx.current_db.clone()));
    }
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let id = args[0].to_i64()? as i32;
    if id == ctx.db_id {
        return Ok(SqlValue::String(ctx.current_db.clone()));
    }
    let name = match id {
        1 => Some("master"),
        2 => Some("tempdb"),
        3 => Some("model"),
        4 => Some("msdb"),
        _ => None,
    };
    Ok(name.map(|s| SqlValue::String(s.to_string())).unwrap_or(SqlValue::Null))
}

fn fn_db_id(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args_range("DB_ID", args, 0, 1)?;
    if args.is_empty() {
        return Ok(SqlValue::I32(ctx.db_id));
    }
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let name = args[0].to_string_repr();
    if name.eq_ignore_ascii_case(&ctx.current_db) {
        return Ok(SqlValue::I32(ctx.db_id));
    }
    let id = match name.trim().to_ascii_lowercase().as_str() {
        "master" => Some(1),
        "tempdb" => Some(2),
        "model" => Some(3),
        "msdb" => Some(4),
        _ => None,
    };
    Ok(id.map(SqlValue::I32).unwrap_or(SqlValue::Null))
}

fn fn_suser_sname(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args_range("SUSER_SNAME", args, 0, 1)?;
    Ok(SqlValue::String(ctx.login_name.clone()))
}

fn fn_system_user(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args("SYSTEM_USER", args, 0)?;
    Ok(SqlValue::String(ctx.login_name.clone()))
}

fn fn_user_name(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args_range("USER_NAME", args, 0, 1)?;
    Ok(SqlValue::String(ctx.user_name.clone()))
}

fn fn_current_user(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args("CURRENT_USER", args, 0)?;
    Ok(SqlValue::String(ctx.user_name.clone()))
}

fn fn_host_name(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args("HOST_NAME", args, 0)?;
    Ok(SqlValue::String(ctx.host_name.clone()))
}

fn fn_app_name(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args("APP_NAME", args, 0)?;
    Ok(SqlValue::String(ctx.app_name.clone()))
}

fn fn_serverproperty(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args("SERVERPROPERTY", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let prop = args[0].to_string_repr().trim().to_ascii_lowercase();
    let val = match prop.as_str() {
        "servername" => SqlValue::String(ctx.server_name.clone()),
        "machinename" | "computernamephysicalnetbios" => SqlValue::String(ctx.host_name.clone()),
        "instancename" => SqlValue::Null,
        "productversion" => SqlValue::String(cassql_core::version::PRODUCT_VERSION.to_string()),
        "productmajorversion" => SqlValue::String(cassql_core::version::PRODUCT_MAJOR.to_string()),
        "productminorversion" => SqlValue::String(cassql_core::version::PRODUCT_MINOR.to_string()),
        "productbuild" => SqlValue::String(cassql_core::version::PRODUCT_BUILD.to_string()),
        "productbuildtype" | "productupdatelevel" | "productupdatereference" => SqlValue::Null,
        "productlevel" => SqlValue::String("RTM".to_string()),
        "resourceversion" => SqlValue::String(cassql_core::version::RESOURCE_VERSION.to_string()),
        "resourcelastupdatedatetime" => SqlValue::datetime_micros(1_665_187_200_000_000),
        "pathseparator" => SqlValue::String("/".to_string()),
        "hadrmanagerstatus" => SqlValue::I32(0),
        "ishadrenabled" => SqlValue::I32(i32::from(ctx.hadr_enabled)),
        "edition" => SqlValue::String(cassql_core::version::EDITION.to_string()),
        "editionid" => SqlValue::I64(-2117995310),
        "engineedition" => SqlValue::I32(3),
        "collation" => SqlValue::String(ctx.collation.name().to_string()),
        "collationid" => SqlValue::I32(872468488),
        "comparisonstyle" => SqlValue::I32(196609),
        "lcid" => SqlValue::I32(1033),
        "sqlcharset" => SqlValue::I8(1),
        "sqlcharsetname" => SqlValue::String("iso_1".to_string()),
        "sqlsortorder" => SqlValue::I8(52),
        "sqlsortordername" => SqlValue::String("nocase_iso".to_string()),
        "buildclrversion" => SqlValue::String("v4.0.30319".to_string()),
        "isintegratedsecurityonly"
        // SQL Server 2025 (Learn: SERVERPROPERTY): 0 = autenticação SQL ligada; antes devolvia NULL (R15-E)
        | "isexternalauthenticationonly"
        | "isfulltextinstalled"
        | "isclustered"
        | "issingleuser"
        | "islocaldb"
        | "ispolybaseinstalled"
        | "isxtpsupported"
        | "isadvancedanalyticsinstalled"
        | "istempdbmetadatamemoryoptimized"
        | "isbigdatacluster"
        | "filestreameffectivelevel"
        | "filestreamconfiguredlevel" => SqlValue::I32(0),
        "filestreamsharename" => SqlValue::Null,
        // SQL Server devolve a pasta com a barra final (o SMO concatena o nome do arquivo).
        "instancedefaultdatapath" | "instancedefaultlogpath" => {
            SqlValue::String(format!("{}{}", ctx.data_dir.trim_end_matches(['\\', '/']), std::path::MAIN_SEPARATOR))
        }
        "instancedefaultbackuppath" => SqlValue::String(format!(
            "{}{}Backup{}",
            ctx.data_dir.trim_end_matches(['\\', '/']),
            std::path::MAIN_SEPARATOR,
            std::path::MAIN_SEPARATOR
        )),
        // O caminho muda de nó para nó: no Raft fica o valor fixo de antes.
        "errorlogfilename" => SqlValue::String(cassql_core::error_log::SERVER.path().filter(|_| !cassql_core::det::is_active())
            .map_or_else(|| "./logs/cassql.log".to_string(), |path| path.display().to_string())),
        "processid" => SqlValue::I32(std::process::id() as i32),
        _ => SqlValue::Null,
    };
    Ok(val)
}

fn fn_suser_sid(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args_range("SUSER_SID", args, 0, 2)?;
    let login = if args.is_empty() || args[0].is_null() {
        ctx.login_name.clone()
    } else {
        args[0].to_string_repr()
    };
    if login.eq_ignore_ascii_case("sa") {
        Ok(SqlValue::Bytes(vec![0x01]))
    } else {
        Ok(SqlValue::Bytes(login.into_bytes()))
    }
}

fn fn_suser_id(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args_range("SUSER_ID", args, 0, 1)?;
    let login = if args.is_empty() || args[0].is_null() {
        ctx.login_name.clone()
    } else {
        args[0].to_string_repr()
    };
    if login.eq_ignore_ascii_case("sa") {
        Ok(SqlValue::I32(1))
    } else {
        Ok(SqlValue::I32(256))
    }
}

fn fn_original_login(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args("ORIGINAL_LOGIN", args, 0)?;
    Ok(SqlValue::String(ctx.login_name.clone()))
}

fn fn_user_id(args: &[SqlValue], _ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args_range("USER_ID", args, 0, 1)?;
    if args.is_empty() || args[0].is_null() {
        return Ok(SqlValue::I32(1));
    }
    let name = args[0].to_string_repr();
    let id = match name.trim().to_ascii_lowercase().as_str() {
        "dbo" => 1,
        "guest" => 2,
        "information_schema" => 3,
        "sys" => 4,
        _ => 5,
    };
    Ok(SqlValue::I32(id))
}

fn fn_collationproperty(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("COLLATIONPROPERTY", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let prop = args[1].to_string_repr().trim().to_ascii_lowercase();
    let val = match prop.as_str() {
        "codepage" => SqlValue::I32(1252),
        "lcid" => SqlValue::I32(1033),
        "comparisonstyle" => SqlValue::I32(196609),
        "version" => SqlValue::I32(0),
        _ => SqlValue::Null,
    };
    Ok(val)
}

fn fn_connectionproperty(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("CONNECTIONPROPERTY", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let prop = args[0].to_string_repr().trim().to_ascii_lowercase();
    let val = match prop.as_str() {
        "net_transport" => SqlValue::String("TCP".to_string()),
        "protocol_type" => SqlValue::String("TSQL".to_string()),
        "auth_scheme" => SqlValue::String("SQL".to_string()),
        _ => SqlValue::Null,
    };
    Ok(val)
}

fn fn_databasepropertyex(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args("DATABASEPROPERTYEX", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let db = args[0].to_string_repr();
    let known_db = db.eq_ignore_ascii_case(&ctx.current_db)
        || matches!(
            db.trim().to_ascii_lowercase().as_str(),
            "master" | "tempdb" | "model" | "msdb"
        );
    if !known_db {
        return Ok(SqlValue::Null);
    }
    let prop = args[1].to_string_repr().trim().to_ascii_lowercase();
    let val = match prop.as_str() {
        "status" => SqlValue::String("ONLINE".to_string()),
        "collation" => SqlValue::String(ctx.collation.name().to_string()),
        "recovery" => SqlValue::String("SIMPLE".to_string()),
        "updateability" => SqlValue::String("READ_WRITE".to_string()),
        "useraccess" => SqlValue::String("MULTI_USER".to_string()),
        "isautoclose" | "isautoshrink" => SqlValue::I32(0),
        "isansinullsenabled" | "isquotedidentifiersenabled" => SqlValue::I32(1),
        "version" => SqlValue::I32(cassql_core::version::DATABASE_INTERNAL_VERSION as i32),
        _ => SqlValue::Null,
    };
    Ok(val)
}

fn fn_newid(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("NEWID", args, 0)?;
    Ok(SqlValue::Guid(*det::uuid_v4().as_bytes()))
}

fn md5_digest(data: &[u8]) -> Vec<u8> {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
        14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15,
        21, 6, 10, 15, 21,
    ];
    let k: Vec<u32> = (0..64).map(|i| ((i as f64 + 1.0).sin().abs() * 4294967296.0) as u32).collect();
    let (mut a0, mut b0, mut c0, mut d0) = (0x67452301u32, 0xefcdab89u32, 0x98badcfeu32, 0x10325476u32);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_le_bytes());
    for chunk in msg.chunks(64) {
        let m: Vec<u32> = chunk.chunks(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f2 = f.wrapping_add(a).wrapping_add(k[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f2.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    [a0, b0, c0, d0].iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn sha1_digest(data: &[u8]) -> Vec<u8> {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 80];
        for (i, wd) in chunk.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([wd[0], wd[1], wd[2], wd[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i / 20 {
                0 => ((b & c) | (!b & d), 0x5A827999u32),
                1 => (b ^ c ^ d, 0x6ED9EBA1),
                2 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    h.iter().flat_map(|v| v.to_be_bytes()).collect()
}

pub fn sha2_512(bytes: &[u8]) -> [u8; 64] {
    use sha2::{Digest, Sha512};
    Sha512::digest(bytes).into()
}

/// `HASHBYTES('MD5'|'SHA1'|'SHA2_256'|'SHA2_512', input)`.
/// ponytail: MD5/SHA1 implementados aqui (nao ha crate no workspace); SHA2 via crate `sha2`.
fn fn_hashbytes(args: &[SqlValue]) -> CasResult<SqlValue> {
    use sha2::{Digest, Sha256};
    expect_args("HASHBYTES", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let algo = args[0].to_string_repr().trim().to_ascii_uppercase();
    let data: Vec<u8> = value_bytes(&args[1]);
    let out = match algo.as_str() {
        "MD5" => md5_digest(&data),
        "SHA" | "SHA1" => sha1_digest(&data),
        "SHA2_256" => Sha256::digest(&data).to_vec(),
        "SHA2_512" => sha2_512(&data).to_vec(),
        _ => {
            return Err(CasError::Sql {
                number: 15404,
                message: format!("'{}' is not a valid hash algorithm.", algo),
            })
        }
    };
    Ok(SqlValue::Bytes(out))
}

/// `SQL_VARIANT_PROPERTY(expr, 'BaseType'|'Precision'|'Scale'|'MaxLength'|'TotalBytes'|'Collation')`.
/// ponytail: derivado do valor em tempo de execucao (o valor nao guarda o tipo declarado).
fn fn_sql_variant_property(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("SQL_VARIANT_PROPERTY", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let prop = args[1].to_string_repr().trim().to_ascii_lowercase();
    let v = &args[0];
    let (base, prec, scale, maxlen): (&str, i32, i32, i32) = match v {
        SqlValue::Bool(_) => ("bit", 1, 0, 1),
        SqlValue::I8(_) => ("tinyint", 3, 0, 1),
        SqlValue::I16(_) => ("smallint", 5, 0, 2),
        SqlValue::I32(_) => ("int", 10, 0, 4),
        SqlValue::I64(_) => ("bigint", 19, 0, 8),
        SqlValue::F32(_) => ("real", 24, 0, 4),
        SqlValue::F64(_) => ("float", 53, 0, 8),
        SqlValue::Decimal { value, scale } => {
            let p = cassql_types::SqlDecimal::from_value_scale(*value, *scale).map(|d| d.precision).unwrap_or(38);
            ("decimal", p as i32, *scale as i32, 17)
        }
        SqlValue::String(s) => ("nvarchar", 0, 0, (s.encode_utf16().count() * 2) as i32),
        SqlValue::Bytes(b) => ("varbinary", 0, 0, b.len() as i32),
        SqlValue::Date(_) => ("date", 10, 0, 3),
        SqlValue::Time(_) => ("time", 16, 7, 5),
        SqlValue::DateTime(_) => ("datetime2", 27, 7, 8),
        SqlValue::DateTimeOffset(_, _) => ("datetimeoffset", 34, 7, 10),
        SqlValue::Guid(_) => ("uniqueidentifier", 0, 0, 16),
        SqlValue::Vector(v) => ("vector", 0, 0, (cassql_types::vector::HEADER_LEN + 4 * v.len()) as i32),
        SqlValue::Null => return Ok(SqlValue::Null),
    };
    Ok(match prop.as_str() {
        "basetype" => SqlValue::String(base.to_string()),
        "precision" => SqlValue::I32(prec),
        "scale" => SqlValue::I32(scale),
        "maxlength" => SqlValue::I32(maxlen),
        "totalbytes" => SqlValue::I32(maxlen + 2),
        "collation" => SqlValue::String(if matches!(v, SqlValue::String(_)) { "SQL_Latin1_General_CP1_CI_AS".into() } else { return Ok(SqlValue::Null) }),
        _ => SqlValue::Null,
    })
}

/// `SESSION_CONTEXT(key)`: no sp_set_session_context storage yet, so always NULL.
fn fn_session_context(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args_range("SESSION_CONTEXT", args, 1, 2)?;
    Ok(SqlValue::Null)
}

/// `NEWSEQUENTIALID()`: GUID cuja parte alta cresce a cada chamada (big-endian, ordem canonica).
/// ponytail: sequencial dentro do processo (contador atomico semeado pelo relogio), nao entre reinicios do SO.
fn fn_newsequentialid(args: &[SqlValue]) -> CasResult<SqlValue> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    expect_args("NEWSEQUENTIALID", args, 0)?;
    let now = std::time::SystemTime::from(det::now_utc())
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    if let Some(position) = det::sequence_position() {
        let mut guid = *det::uuid_v4().as_bytes();
        guid[..8].copy_from_slice(&now.saturating_add(position).to_be_bytes());
        return Ok(SqlValue::Guid(guid));
    }
    let mut cur = SEQ.load(Ordering::Relaxed);
    let next = loop {
        let n = now.max(cur + 1);
        match SEQ.compare_exchange(cur, n, Ordering::SeqCst, Ordering::Relaxed) {
            Ok(_) => break n,
            Err(c) => cur = c,
        }
    };
    let mut g = *det::uuid_v4().as_bytes();
    g[..8].copy_from_slice(&next.to_be_bytes());
    Ok(SqlValue::Guid(g))
}

fn fn_databaseproperty(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("DATABASEPROPERTY", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let prop = args[1].to_string_repr().trim().to_ascii_lowercase();
    let v = match prop.as_str() {
        "isansinulls" | "isquotedidentifiersenabled" | "isautocreatesstatistics" | "isautoupdatestatistics" => 1,
        "version" => cassql_core::version::DATABASE_INTERNAL_VERSION as i32,
        _ => 0,
    };
    Ok(SqlValue::I32(v))
}

/// Valores gravados por `sp_fulltext_service @action, @value` (chave = acao sem '_', minuscula).
/// ponytail: so em memoria (perde-se ao reiniciar); persistir quando houver indice full-text de verdade.
pub fn fulltext_service_options() -> &'static std::sync::Mutex<HashMap<String, i32>> {
    static M: std::sync::OnceLock<std::sync::Mutex<HashMap<String, i32>>> = std::sync::OnceLock::new();
    M.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn fn_fulltextserviceproperty(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("FULLTEXTSERVICEPROPERTY", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let prop = args[0].to_string_repr().trim().to_ascii_lowercase();
    if let Some(v) = fulltext_service_options().lock().unwrap().get(&prop) {
        return Ok(SqlValue::I32(*v));
    }
    let v = match prop.as_str() {
        "isfulltextinstalled" | "verifysignature" | "loadosresources" => SqlValue::I32(0),
        "resourceusage" => SqlValue::I32(3),
        "connecttimeout" => SqlValue::I32(20),
        "datatimeout" => SqlValue::I32(60),
        "upgradeoption" => SqlValue::I32(2), // SQL Server 2022: 2 = Rebuild
        _ => SqlValue::I32(0),
    };
    Ok(v)
}

fn fn_objectproperty(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("OBJECTPROPERTY", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let prop = args[1].to_string_repr().trim().to_ascii_lowercase();
    let v = match prop.as_str() {
        "isusertable" => 1,
        "ismsshipped" => 0,
        _ => 0,
    };
    Ok(SqlValue::I32(v))
}

// TYP: IDENT_SEED/IDENT_INCR/INDEX_COL/COL_*/OBJECT_DEFINITION/SESSION_CONTEXT need the catalog and live in exec (eval.rs).
fn fn_columnproperty(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("COLUMNPROPERTY", args, 3)?;
    if args[0].is_null() || args[1].is_null() || args[2].is_null() {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::I32(0))
}

fn fn_indexproperty(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("INDEXPROPERTY", args, 3)?;
    if args[0].is_null() || args[1].is_null() || args[2].is_null() {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::I32(0))
}

fn fn_zero_prop(args: &[SqlValue], expected: usize) -> CasResult<SqlValue> {
    expect_args("PROPERTY", args, expected)?;
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::I32(0))
}

fn fn_null_prop(args: &[SqlValue], expected: usize) -> CasResult<SqlValue> {
    expect_args("PROPERTY", args, expected)?;
    Ok(SqlValue::Null)
}

fn fn_file_name(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("FILE_NAME", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    match args[0].to_i64().unwrap_or(0) {
        1 => Ok(SqlValue::String("master".into())),
        2 => Ok(SqlValue::String("mastlog".into())),
        _ => Ok(SqlValue::Null),
    }
}

fn fn_file_id(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("FILE_ID", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let name = args[0].to_string_repr().to_ascii_lowercase();
    if name.contains("log") {
        Ok(SqlValue::I32(2))
    } else {
        Ok(SqlValue::I32(1))
    }
}

fn fn_filegroup_name(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("FILEGROUP_NAME", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    match args[0].to_i64().unwrap_or(0) {
        1 => Ok(SqlValue::String("PRIMARY".into())),
        _ => Ok(SqlValue::Null),
    }
}

fn fn_filegroup_id(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("FILEGROUP_ID", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    if args[0].to_string_repr().eq_ignore_ascii_case("PRIMARY") {
        Ok(SqlValue::I32(1))
    } else {
        Ok(SqlValue::Null)
    }
}

fn fn_type_name(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("TYPE_NAME", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let name = match args[0].to_i64().unwrap_or(0) {
        34 => Some("image"),
        35 => Some("text"),
        36 => Some("uniqueidentifier"),
        40 => Some("date"),
        41 => Some("time"),
        42 => Some("datetime2"),
        43 => Some("datetimeoffset"),
        48 => Some("tinyint"),
        52 => Some("smallint"),
        56 => Some("int"),
        58 => Some("smalldatetime"),
        59 => Some("real"),
        60 => Some("money"),
        61 => Some("datetime"),
        62 => Some("float"),
        104 => Some("bit"),
        106 => Some("decimal"),
        108 => Some("numeric"),
        122 => Some("smallmoney"),
        127 => Some("bigint"),
        165 => Some("varbinary"),
        167 => Some("varchar"),
        173 => Some("binary"),
        175 => Some("char"),
        189 => Some("timestamp"),
        231 => Some("nvarchar"),
        239 => Some("nchar"),
        241 => Some("xml"),
        98 => Some("sql_variant"),
        99 => Some("ntext"),
        244 => Some("json"),
        255 => Some("vector"),
        256 => Some("sysname"),
        _ => None,
    };
    Ok(name.map(|s| SqlValue::String(s.into())).unwrap_or(SqlValue::Null))
}

fn fn_type_id(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("TYPE_ID", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let id = match args[0].to_string_repr().trim().to_ascii_lowercase().as_str() {
        "image" => Some(34),
        "text" => Some(35),
        "uniqueidentifier" => Some(36),
        "date" => Some(40),
        "time" => Some(41),
        "datetime2" => Some(42),
        "datetimeoffset" => Some(43),
        "tinyint" => Some(48),
        "smallint" => Some(52),
        "int" | "integer" => Some(56),
        "smalldatetime" => Some(58),
        "real" => Some(59),
        "money" => Some(60),
        "datetime" => Some(61),
        "float" => Some(62),
        "bit" => Some(104),
        "decimal" => Some(106),
        "numeric" => Some(108),
        "smallmoney" => Some(122),
        "bigint" => Some(127),
        "varbinary" => Some(165),
        "varchar" => Some(167),
        "binary" => Some(173),
        "char" => Some(175),
        "timestamp" | "rowversion" => Some(189),
        "nvarchar" => Some(231),
        "nchar" => Some(239),
        "xml" => Some(241),
        "sql_variant" => Some(98),
        "ntext" => Some(99),
        "json" => Some(244),
        "vector" => Some(255),
        "sysname" => Some(256),
        _ => None,
    };
    Ok(id.map(SqlValue::I32).unwrap_or(SqlValue::Null))
}

fn fn_loginproperty(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("LOGINPROPERTY", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::I32(0))
}

fn fn_sessionproperty(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("SESSIONPROPERTY", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let prop = args[0].to_string_repr().trim().to_ascii_lowercase();
    let v = match prop.as_str() {
        "ansi_nulls" | "ansi_padding" | "ansi_warnings" | "arithabort"
        | "concat_null_yields_null" | "quoted_identifier" => 1,
        "numeric_roundabort" => 0,
        _ => 0,
    };
    Ok(SqlValue::I32(v))
}

fn fn_parsename(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("PARSENAME", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let part = args[1].to_i64()?;
    if !(1..=4).contains(&part) {
        return Ok(SqlValue::Null);
    }
    let raw = args[0].to_string_repr();
    let parts: Vec<&str> = raw.split('.').collect();
    if parts.len() > 4 {
        return Ok(SqlValue::Null);
    }
    let idx_from_end = (part - 1) as usize;
    if idx_from_end >= parts.len() {
        return Ok(SqlValue::Null);
    }
    let piece = parts[parts.len() - 1 - idx_from_end]
        .trim()
        .trim_matches(|c| c == '[' || c == ']' || c == '"');
    Ok(SqlValue::String(piece.to_string()))
}

fn fn_host_id(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("HOST_ID", args, 0)?;
    Ok(SqlValue::String(std::process::id().to_string()))
}

fn fn_permissions(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args_range("PERMISSIONS", args, 0, 2)?;
    Ok(SqlValue::I32(0x7FFF_FFFF))
}

fn fn_checksum(args: &[SqlValue]) -> CasResult<SqlValue> {
    let mut hash: u32 = 2166136261;
    for a in args {
        for b in a.to_string_repr().as_bytes() {
            hash ^= *b as u32;
            hash = hash.wrapping_mul(16777619);
        }
    }
    Ok(SqlValue::I32(hash as i32))
}

fn parse_target_sql_type(spec: &str) -> CasResult<SqlType> {
    let trimmed = spec.trim().to_ascii_lowercase();
    let (base, params) = match trimmed.find('(') {
        Some(idx) => (
            trimmed[..idx].trim(),
            Some(trimmed[idx + 1..].trim_end_matches(')').trim()),
        ),
        None => (trimmed.as_str(), None),
    };
    let parse_ps = |p: Option<&str>| -> (u8, u8) {
        match p {
            Some(s) => {
                let mut it = s.split(',').map(|x| x.trim().parse::<u8>().ok());
                let prec = it.next().flatten().unwrap_or(18);
                let scale = it.next().flatten().unwrap_or(0);
                (prec, scale)
            }
            None => (18, 0),
        }
    };
    let ty = match base {
        "decimal" | "dec" => {
            let (precision, scale) = parse_ps(params);
            SqlType::Decimal { precision, scale }
        }
        "numeric" => {
            let (precision, scale) = parse_ps(params);
            SqlType::Numeric { precision, scale }
        }
        "float" => SqlType::Float {
            n: params.and_then(|p| p.parse().ok()).unwrap_or(53),
        },
        "time" => SqlType::Time {
            scale: params.and_then(|p| p.parse().ok()).unwrap_or(7),
        },
        "datetime2" => SqlType::DateTime2 {
            scale: params.and_then(|p| p.parse().ok()).unwrap_or(7),
        },
        "datetimeoffset" => SqlType::DateTimeOffset {
            scale: params.and_then(|p| p.parse().ok()).unwrap_or(7),
        },
        "char" => SqlType::Char {
            len: params.and_then(|p| p.parse().ok()).unwrap_or(1),
        },
        "nchar" => SqlType::NChar {
            len: params.and_then(|p| p.parse().ok()).unwrap_or(1),
        },
        "varchar" | "text" => SqlType::VarChar {
            max: match params {
                Some("max") | None => None,
                Some(n) => n.parse().ok(),
            },
        },
        "nvarchar" | "ntext" => SqlType::NVarChar {
            max: match params {
                Some("max") | None => None,
                Some(n) => n.parse().ok(),
            },
        },
        "binary" => SqlType::Binary {
            len: params.and_then(|p| p.parse().ok()).unwrap_or(1),
        },
        "varbinary" | "image" => SqlType::VarBinary {
            max: match params {
                Some("max") | None => None,
                Some(n) => n.parse().ok(),
            },
        },
        other => SqlType::from_name(other).ok_or_else(|| CasError::Sql {
            number: 243,
            message: format!("Type '{}' is not a defined system type.", spec),
        })?,
    };
    Ok(ty)
}

fn fn_parse(args: &[SqlValue], is_try: bool) -> CasResult<SqlValue> {
    let fname = if is_try { "TRY_PARSE" } else { "PARSE" };
    expect_args_range(fname, args, 2, 3)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let text = args[0].to_string_repr();
    let target = parse_target_sql_type(&args[1].to_string_repr())?;
    let culture = args
        .get(2)
        .filter(|v| !v.is_null())
        .map(|v| v.to_string_repr());
    if is_try {
        Ok(cassql_types::try_parse(&text, &target, culture.as_deref()))
    } else {
        cassql_types::parse(&text, &target, culture.as_deref())
    }
}
