pub mod date_funcs;
pub mod json_xml_funcs;
pub mod math_funcs;
pub mod regex;
pub mod regexp_funcs;
pub mod sql2025_funcs;
pub mod string_funcs;
pub mod system_funcs;

use cassql_core::{CasError, CasResult};
use cassql_types::{Collation, SqlValue};
use std::collections::HashMap;

pub use json_xml_funcs::{openjson, xml_exist, xml_is_well_formed, xml_value, OpenJsonRow};
pub use string_funcs::string_split;
pub use regexp_funcs::{regexp_matches, regexp_split_to_table};

/// Execution context supplied to built-in SQL Server functions.
#[derive(Debug, Clone)]
pub struct FuncContext {
    pub current_db: String,
    pub db_id: i32,
    pub spid: i16,
    pub rowcount: i64,
    pub error_num: i32,
    pub trancount: i32,
    pub scope_identity: Option<i64>,
    pub last_identity: Option<i64>,
    pub login_name: String,
    pub user_name: String,
    pub host_name: String,
    pub app_name: String,
    pub server_name: String,
    /// Versão informada a esta sessão.
    pub version: &'static cassql_core::version::ServerVersion,
    pub collation: Collation,
    pub ident_current: HashMap<String, i64>,
    /// TYP: SET DATEFIRST (1..7) e SET DATEFORMAT ("mdy"/"dmy"/"ymd"...; vazio = mdy) da sessao.
    pub date_first: u8,
    pub date_format: String,
    /// Pasta de dados real do servidor (SERVERPROPERTY('InstanceDefaultDataPath'/'LogPath'/'BackupPath')).
    pub data_dir: String,
    /// Nível de compatibilidade do banco corrente (`sys.databases.compatibility_level`); `REGEXP_LIKE` exige 170.
    pub compat_level: u8,
    /// O motor roda dentro do cluster Raft (SERVERPROPERTY('IsHadrEnabled')).
    pub hadr_enabled: bool,
}

impl Default for FuncContext {
    fn default() -> Self {
        Self {
            current_db: "master".to_string(),
            db_id: 1,
            spid: 51,
            rowcount: 0,
            error_num: 0,
            trancount: 0,
            scope_identity: None,
            last_identity: None,
            login_name: "sa".to_string(),
            user_name: "dbo".to_string(),
            host_name: "localhost".to_string(),
            app_name: "casSQL".to_string(),
            server_name: "CASSQL".to_string(),
            version: &cassql_core::version::SQL_SERVER_2025,
            collation: Collation::default(),
            ident_current: HashMap::new(),
            date_first: 7,
            date_format: String::new(),
            data_dir: "./casdata".to_string(),
            compat_level: cassql_core::version::DEFAULT_COMPATIBILITY_LEVEL,
            hadr_enabled: false,
        }
    }
}

/// Evaluates any SQL Server built-in scalar function by name (case-insensitive).
pub fn eval_function(name: &str, args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    let upper = name.trim().to_ascii_uppercase();
    if let Some(res) = string_funcs::eval_string_func(&upper, args, ctx) {
        return res;
    }
    if let Some(res) = math_funcs::eval_math_func(&upper, args) {
        return res;
    }
    if let Some(res) = date_funcs::eval_date_func_ctx(&upper, args, ctx.date_first) {
        return res;
    }
    if let Some(res) = json_xml_funcs::eval_json_xml_func(&upper, args, ctx) {
        return res;
    }
    if let Some(res) = regexp_funcs::eval_regexp_func(&upper, args, ctx) {
        return res;
    }
    if let Some(res) = sql2025_funcs::eval_sql2025_func(&upper, args, ctx) {
        return res;
    }
    if let Some(res) = system_funcs::eval_system_func(&upper, args, ctx) {
        return res;
    }
    Err(CasError::Sql {
        number: 195,
        message: format!("'{}' is not a recognized built-in function name.", name),
    })
}

pub(crate) fn expect_args(name: &str, args: &[SqlValue], expected: usize) -> CasResult<()> {
    if args.len() != expected {
        return Err(CasError::Sql {
            number: 174,
            message: format!(
                "The {} function requires {} argument(s), got {}.",
                name,
                expected,
                args.len()
            ),
        });
    }
    Ok(())
}

pub(crate) fn expect_args_range(
    name: &str,
    args: &[SqlValue],
    min: usize,
    max: usize,
) -> CasResult<()> {
    if args.len() < min || args.len() > max {
        return Err(CasError::Sql {
            number: 174,
            message: format!(
                "The {} function requires between {} and {} argument(s), got {}.",
                name,
                min,
                max,
                args.len()
            ),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cassql_types::Collation;

    fn ctx() -> FuncContext {
        let mut ident_current = HashMap::new();
        ident_current.insert("dbo.Orders".to_string(), 999);
        FuncContext {
            current_db: "AppDb".to_string(),
            db_id: 5,
            spid: 55,
            rowcount: 42,
            error_num: 0,
            trancount: 2,
            scope_identity: Some(101),
            last_identity: Some(102),
            ident_current,
            ..Default::default()
        }
    }

    #[test]
    fn test_string_len_datalength_and_substring_edge_cases() {
        let c = ctx();
        // LEN ignores trailing spaces, preserves leading spaces!
        assert_eq!(
            eval_function("LEN", &[SqlValue::String("abc   ".into())], &c).unwrap(),
            SqlValue::I64(3)
        );
        assert_eq!(
            eval_function("LEN", &[SqlValue::String("  abc   ".into())], &c).unwrap(),
            SqlValue::I64(5)
        );
        assert_eq!(
            eval_function("LEN", &[SqlValue::String("    ".into())], &c).unwrap(),
            SqlValue::I64(0)
        );
        // DATALENGTH includes trailing spaces!
        assert_eq!(
            eval_function("DATALENGTH", &[SqlValue::String("abc   ".into())], &c).unwrap(),
            SqlValue::I64(6)
        );

        // 1-based SUBSTRING including start <= 0 edge case
        assert_eq!(
            eval_function(
                "SUBSTRING",
                &[
                    SqlValue::String("abcdef".into()),
                    SqlValue::I32(2),
                    SqlValue::I32(3)
                ],
                &c
            )
            .unwrap(),
            SqlValue::String("bcd".into())
        );
        assert_eq!(
            eval_function(
                "SUBSTRING",
                &[
                    SqlValue::String("abcdef".into()),
                    SqlValue::I32(0),
                    SqlValue::I32(3)
                ],
                &c
            )
            .unwrap(),
            SqlValue::String("ab".into())
        );
        assert!(eval_function(
            "SUBSTRING",
            &[
                SqlValue::String("abcdef".into()),
                SqlValue::I32(1),
                SqlValue::I32(-1)
            ],
            &c
        )
        .is_err());

        // LEFT / RIGHT / CHARINDEX / PATINDEX / REPLACE / TRANSLATE / STUFF / QUOTENAME
        assert_eq!(
            eval_function("LEFT", &[SqlValue::String("Hello".into()), SqlValue::I32(2)], &c)
                .unwrap(),
            SqlValue::String("He".into())
        );
        assert_eq!(
            eval_function("RIGHT", &[SqlValue::String("Hello".into()), SqlValue::I32(2)], &c)
                .unwrap(),
            SqlValue::String("lo".into())
        );
        assert_eq!(
            eval_function(
                "CHARINDEX",
                &[
                    SqlValue::String("WORLD".into()),
                    SqlValue::String("Hello world".into())
                ],
                &c
            )
            .unwrap(),
            SqlValue::I64(7)
        );
        assert_eq!(
            eval_function(
                "PATINDEX",
                &[
                    SqlValue::String("%[0-9][0-9]%".into()),
                    SqlValue::String("Order #42 ready".into())
                ],
                &c
            )
            .unwrap(),
            SqlValue::I64(8)
        );
        assert_eq!(
            eval_function(
                "REPLACE",
                &[
                    SqlValue::String("Foo foo FOO".into()),
                    SqlValue::String("foo".into()),
                    SqlValue::String("bar".into())
                ],
                &c
            )
            .unwrap(),
            SqlValue::String("bar bar bar".into())
        );
        assert_eq!(
            eval_function(
                "TRANSLATE",
                &[
                    SqlValue::String("2*[3+4]/{7-2}".into()),
                    SqlValue::String("[]{}".into()),
                    SqlValue::String("()()".into())
                ],
                &c
            )
            .unwrap(),
            SqlValue::String("2*(3+4)/(7-2)".into())
        );
        assert_eq!(
            eval_function(
                "STUFF",
                &[
                    SqlValue::String("abcdef".into()),
                    SqlValue::I32(2),
                    SqlValue::I32(3),
                    SqlValue::String("ijklmn".into())
                ],
                &c
            )
            .unwrap(),
            SqlValue::String("aijklmnef".into())
        );
        assert_eq!(
            eval_function("QUOTENAME", &[SqlValue::String("abc]def".into())], &c).unwrap(),
            SqlValue::String("[abc]]def]".into())
        );

        // CONCAT / CONCAT_WS NULL handling
        assert_eq!(
            eval_function(
                "CONCAT",
                &[
                    SqlValue::String("Hello".into()),
                    SqlValue::Null,
                    SqlValue::String("!".into())
                ],
                &c
            )
            .unwrap(),
            SqlValue::String("Hello!".into())
        );
        assert_eq!(
            eval_function(
                "CONCAT_WS",
                &[
                    SqlValue::String(",".into()),
                    SqlValue::String("a".into()),
                    SqlValue::Null,
                    SqlValue::String("b".into())
                ],
                &c
            )
            .unwrap(),
            SqlValue::String("a,b".into())
        );

        // STRING_SPLIT
        let parts = string_split(&SqlValue::String("a,b,c".into()), &SqlValue::String(",".into()))
            .unwrap();
        assert_eq!(
            parts,
            vec![
                SqlValue::String("a".into()),
                SqlValue::String("b".into()),
                SqlValue::String("c".into()),
            ]
        );

        // FORMAT
        assert_eq!(
            eval_function(
                "FORMAT",
                &[SqlValue::F64(1234.5), SqlValue::String("N2".into())],
                &c
            )
            .unwrap(),
            SqlValue::String("1,234.50".into())
        );
    }

    #[test]
    fn test_string_collation_case_sensitive() {
        let mut c = ctx();
        c.collation = Collation::SqlLatin1GeneralCp1CsAs;
        assert_eq!(
            eval_function(
                "CHARINDEX",
                &[
                    SqlValue::String("WORLD".into()),
                    SqlValue::String("Hello world".into())
                ],
                &c
            )
            .unwrap(),
            SqlValue::I64(0)
        );
    }

    #[test]
    fn test_math_funcs_and_null_propagation() {
        let c = ctx();
        assert_eq!(eval_function("ABS", &[SqlValue::Null], &c).unwrap(), SqlValue::Null);
        assert_eq!(eval_function("ABS", &[SqlValue::I32(-42)], &c).unwrap(), SqlValue::I32(42));
        assert_eq!(
            eval_function("CEILING", &[SqlValue::F64(1.2)], &c).unwrap(),
            SqlValue::F64(2.0)
        );
        assert_eq!(
            eval_function("FLOOR", &[SqlValue::F64(-1.2)], &c).unwrap(),
            SqlValue::F64(-2.0)
        );
        // ROUND vs ROUND truncate
        assert_eq!(
            eval_function(
                "ROUND",
                &[
                    SqlValue::Decimal { value: 123456, scale: 3 },
                    SqlValue::I32(2)
                ],
                &c
            )
            .unwrap()
            .to_string_repr(),
            "123.460"
        );
        assert_eq!(
            eval_function(
                "ROUND",
                &[
                    SqlValue::Decimal { value: 123456, scale: 3 },
                    SqlValue::I32(2),
                    SqlValue::I32(1)
                ],
                &c
            )
            .unwrap()
            .to_string_repr(),
            "123.450"
        );
        assert_eq!(
            eval_function("POWER", &[SqlValue::I32(2), SqlValue::I32(10)], &c).unwrap(),
            SqlValue::I32(1024)
        );
        assert_eq!(
            eval_function("SQRT", &[SqlValue::I32(9)], &c).unwrap(),
            SqlValue::F64(3.0)
        );
        assert!(eval_function("SQRT", &[SqlValue::I32(-1)], &c).is_err());
        assert_eq!(
            eval_function("SIGN", &[SqlValue::I32(-5)], &c).unwrap(),
            SqlValue::I32(-1)
        );
        assert_eq!(
            eval_function("LOG10", &[SqlValue::F64(100.0)], &c).unwrap(),
            SqlValue::F64(2.0)
        );
        // Seeded RAND is deterministic
        let r1 = eval_function("RAND", &[SqlValue::I32(42)], &c).unwrap();
        let r2 = eval_function("RAND", &[SqlValue::I32(42)], &c).unwrap();
        assert_eq!(r1, r2);
    }

    #[test]
    fn test_date_funcs() {
        let c = ctx();
        let d = eval_function(
            "DATEFROMPARTS",
            &[SqlValue::I32(2024), SqlValue::I32(2), SqlValue::I32(15)],
            &c,
        )
        .unwrap();
        assert_eq!(d.to_string_repr(), "2024-02-15");
        assert_eq!(eval_function("YEAR", std::slice::from_ref(&d), &c).unwrap(), SqlValue::I32(2024));
        assert_eq!(eval_function("MONTH", std::slice::from_ref(&d), &c).unwrap(), SqlValue::I32(2));
        assert_eq!(eval_function("DAY", std::slice::from_ref(&d), &c).unwrap(), SqlValue::I32(15));

        // DATEDIFF boundary crossing
        assert_eq!(
            eval_function(
                "DATEDIFF",
                &[
                    SqlValue::String("year".into()),
                    SqlValue::String("2023-12-31".into()),
                    SqlValue::String("2024-01-01".into())
                ],
                &c
            )
            .unwrap(),
            SqlValue::I32(1)
        );

        // EOMONTH
        let eom = eval_function("EOMONTH", &[d], &c).unwrap();
        assert_eq!(eom.to_string_repr(), "2024-02-29");

        // TODATETIMEOFFSET + SWITCHOFFSET
        let dto = eval_function(
            "TODATETIMEOFFSET",
            &[
                SqlValue::String("2024-06-15 12:00:00".into()),
                SqlValue::String("+02:00".into()),
            ],
            &c,
        )
        .unwrap();
        assert_eq!(dto.to_string_repr(), "2024-06-15 12:00:00 +02:00");

        let switched = eval_function(
            "SWITCHOFFSET",
            &[dto, SqlValue::String("-05:00".into())],
            &c,
        )
        .unwrap();
        assert_eq!(switched.to_string_repr(), "2024-06-15 05:00:00 -05:00");

        // ISDATE
        assert_eq!(
            eval_function("ISDATE", &[SqlValue::String("2024-02-29".into())], &c).unwrap(),
            SqlValue::I32(1)
        );
        assert_eq!(
            eval_function("ISDATE", &[SqlValue::String("2023-02-29".into())], &c).unwrap(),
            SqlValue::I32(0)
        );
        assert_eq!(
            eval_function("ISDATE", &[SqlValue::Null], &c).unwrap(),
            SqlValue::I32(0)
        );
    }

    #[test]
    fn test_json_xml_and_conditional_funcs() {
        let c = ctx();
        let doc = SqlValue::String(r#"{"user":{"name":"Alice","age":30},"tags":["db","sql"]}"#.into());

        assert_eq!(eval_function("ISJSON", std::slice::from_ref(&doc), &c).unwrap(), SqlValue::I32(1));
        assert_eq!(
            eval_function("ISJSON", &[SqlValue::String("{bad".into())], &c).unwrap(),
            SqlValue::I32(0)
        );
        assert_eq!(
            eval_function("JSON_VALUE", &[doc.clone(), SqlValue::String("$.user.name".into())], &c)
                .unwrap(),
            SqlValue::String("Alice".into())
        );
        assert_eq!(
            eval_function("JSON_VALUE", &[doc.clone(), SqlValue::String("$.tags[1]".into())], &c)
                .unwrap(),
            SqlValue::String("sql".into())
        );
        // Non-scalar returns Null in lax mode, error in strict mode
        assert_eq!(
            eval_function("JSON_VALUE", &[doc.clone(), SqlValue::String("$.user".into())], &c)
                .unwrap(),
            SqlValue::Null
        );
        assert!(eval_function(
            "JSON_VALUE",
            &[doc.clone(), SqlValue::String("strict $.user".into())],
            &c
        )
        .is_err());

        // JSON_QUERY
        assert_eq!(
            eval_function("JSON_QUERY", &[doc.clone(), SqlValue::String("$.tags".into())], &c)
                .unwrap(),
            SqlValue::String(r#"["db","sql"]"#.into())
        );

        // JSON_MODIFY update, append, delete (null in lax mode)
        let mod1 = eval_function(
            "JSON_MODIFY",
            &[
                doc.clone(),
                SqlValue::String("$.user.name".into()),
                SqlValue::String("Bob".into()),
            ],
            &c,
        )
        .unwrap();
        assert_eq!(
            eval_function("JSON_VALUE", &[mod1.clone(), SqlValue::String("$.user.name".into())], &c)
                .unwrap(),
            SqlValue::String("Bob".into())
        );

        let mod2 = eval_function(
            "JSON_MODIFY",
            &[
                mod1,
                SqlValue::String("append $.tags".into()),
                SqlValue::String("rust".into()),
            ],
            &c,
        )
        .unwrap();
        assert_eq!(
            eval_function("JSON_VALUE", &[mod2.clone(), SqlValue::String("$.tags[2]".into())], &c)
                .unwrap(),
            SqlValue::String("rust".into())
        );

        let mod3 = eval_function(
            "JSON_MODIFY",
            &[mod2, SqlValue::String("$.user.age".into()), SqlValue::Null],
            &c,
        )
        .unwrap();
        assert_eq!(
            eval_function("JSON_VALUE", &[mod3, SqlValue::String("$.user.age".into())], &c).unwrap(),
            SqlValue::Null
        );

        // OPENJSON
        let rows = openjson(&doc, Some("$.tags")).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].key, SqlValue::String("0".into()));
        assert_eq!(rows[0].value, SqlValue::String("db".into()));
        assert_eq!(rows[0].json_type, 1);

        // IIF / CHOOSE / ISNULL / COALESCE / NULLIF / ISNUMERIC
        assert_eq!(
            eval_function(
                "IIF",
                &[
                    SqlValue::Bool(true),
                    SqlValue::String("yes".into()),
                    SqlValue::String("no".into())
                ],
                &c
            )
            .unwrap(),
            SqlValue::String("yes".into())
        );
        assert_eq!(
            eval_function(
                "CHOOSE",
                &[
                    SqlValue::I32(2),
                    SqlValue::String("a".into()),
                    SqlValue::String("b".into()),
                    SqlValue::String("c".into())
                ],
                &c
            )
            .unwrap(),
            SqlValue::String("b".into())
        );
        assert_eq!(
            eval_function("ISNULL", &[SqlValue::Null, SqlValue::I32(7)], &c).unwrap(),
            SqlValue::I32(7)
        );
        assert_eq!(
            eval_function(
                "COALESCE",
                &[SqlValue::Null, SqlValue::Null, SqlValue::I32(9)],
                &c
            )
            .unwrap(),
            SqlValue::I32(9)
        );
        assert_eq!(
            eval_function("NULLIF", &[SqlValue::I32(5), SqlValue::I32(5)], &c).unwrap(),
            SqlValue::Null
        );
        assert_eq!(
            eval_function("NULLIF", &[SqlValue::I32(5), SqlValue::I32(6)], &c).unwrap(),
            SqlValue::I32(5)
        );
        assert_eq!(
            eval_function("ISNUMERIC", &[SqlValue::String("$1,234.56".into())], &c).unwrap(),
            SqlValue::I32(1)
        );
        assert_eq!(
            eval_function("ISNUMERIC", &[SqlValue::String("abc".into())], &c).unwrap(),
            SqlValue::I32(0)
        );

        // XML helpers
        let xml = r#"<root><item id="42">hello</item><item id="99">world</item></root>"#;
        assert!(xml_is_well_formed(xml));
        assert!(!xml_is_well_formed("<root><item></root>"));
        assert_eq!(xml_value(xml, "/root/item[2]").unwrap(), SqlValue::String("world".into()));
        assert_eq!(xml_value(xml, "/root/item[1]/@id").unwrap(), SqlValue::String("42".into()));
        assert!(xml_exist(xml, "//item").unwrap());
    }

    #[test]
    fn test_system_funcs() {
        let c = ctx();
        assert_eq!(eval_function("@@SPID", &[], &c).unwrap(), SqlValue::I16(55));
        assert_eq!(eval_function("@@ROWCOUNT", &[], &c).unwrap(), SqlValue::I64(42));
        assert_eq!(eval_function("@@ERROR", &[], &c).unwrap(), SqlValue::I32(0));
        assert_eq!(eval_function("@@TRANCOUNT", &[], &c).unwrap(), SqlValue::I32(2));
        assert_eq!(eval_function("@@IDENTITY", &[], &c).unwrap(), SqlValue::I64(102));
        assert_eq!(eval_function("SCOPE_IDENTITY", &[], &c).unwrap(), SqlValue::I64(101));
        assert_eq!(
            eval_function("IDENT_CURRENT", &[SqlValue::String("[dbo].[Orders]".into())], &c)
                .unwrap(),
            SqlValue::I64(999)
        );
        assert_eq!(eval_function("DB_NAME", &[], &c).unwrap(), SqlValue::String("AppDb".into()));
        assert_eq!(eval_function("DB_ID", &[], &c).unwrap(), SqlValue::I32(5));
        assert_eq!(
            eval_function("DB_NAME", &[SqlValue::I32(1)], &c).unwrap(),
            SqlValue::String("master".into())
        );
        assert_eq!(
            eval_function("DB_ID", &[SqlValue::String("tempdb".into())], &c).unwrap(),
            SqlValue::I32(2)
        );
        assert_eq!(eval_function("SYSTEM_USER", &[], &c).unwrap(), SqlValue::String("sa".into()));
        assert_eq!(eval_function("CURRENT_USER", &[], &c).unwrap(), SqlValue::String("dbo".into()));
        assert_eq!(eval_function("@@SERVERNAME", &[], &c).unwrap(), SqlValue::String("CASSQL".into()));
        assert_eq!(
            eval_function("SERVERPROPERTY", &[SqlValue::String("Collation".into())], &c).unwrap(),
            SqlValue::String("SQL_Latin1_General_CP1_CI_AS".into())
        );
        assert_eq!(
            eval_function(
                "DATABASEPROPERTYEX",
                &[
                    SqlValue::String("AppDb".into()),
                    SqlValue::String("Status".into())
                ],
                &c
            )
            .unwrap(),
            SqlValue::String("ONLINE".into())
        );
        let id1 = eval_function("NEWID", &[], &c).unwrap();
        let id2 = eval_function("NEWID", &[], &c).unwrap();
        assert!(matches!(id1, SqlValue::Guid(_)));
        assert_ne!(id1, id2);
        assert!(eval_function("@@VERSION", &[], &c)
            .unwrap()
            .to_string_repr()
            .starts_with("Microsoft SQL Server 2025 (RTM) - 17.0.1000.7"));
        assert_eq!(eval_function("@@MICROSOFTVERSION", &[], &c).unwrap(), SqlValue::I32(285_213_672));
        assert_eq!(eval_function("HOST_NAME", &[], &c).unwrap(), SqlValue::String("localhost".into()));
        assert_eq!(eval_function("APP_NAME", &[], &c).unwrap(), SqlValue::String("casSQL".into()));
        assert_eq!(eval_function("SUSER_SNAME", &[], &c).unwrap(), SqlValue::String("sa".into()));
        assert_eq!(eval_function("USER_NAME", &[], &c).unwrap(), SqlValue::String("dbo".into()));
    }

    #[test]
    fn test_w5_hash_json_date_funcs() {
        let c = ctx();
        let s = |x: &str| SqlValue::String(x.into());
        let hex = |v: SqlValue| match v {
            SqlValue::Bytes(b) => b.iter().map(|x| format!("{:02x}", x)).collect::<String>(),
            other => panic!("{:?}", other),
        };
        assert_eq!(hex(eval_function("HASHBYTES", &[s("MD5"), s("abc")], &c).unwrap()), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(hex(eval_function("HASHBYTES", &[s("SHA1"), s("abc")], &c).unwrap()), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            hex(eval_function("HASHBYTES", &[s("SHA2_256"), s("abc")], &c).unwrap()),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(eval_function("JSON_ARRAY", &[SqlValue::I32(1), s("a"), SqlValue::Null], &c).unwrap(), s("[1,\"a\",null]"));
        assert_eq!(eval_function("JSON_PATH_EXISTS", &[s("{\"a\":{\"b\":1}}"), s("$.a.b")], &c).unwrap(), SqlValue::I32(1));
        assert_eq!(eval_function("JSON_PATH_EXISTS", &[s("{\"a\":1}"), s("$.z")], &c).unwrap(), SqlValue::I32(0));
        let dt = cassql_types::cast(&s("2024-03-15 14:30:45"), &cassql_types::SqlType::DateTime).unwrap();
        assert_eq!(eval_function("DATETRUNC", &[s("month"), dt.clone()], &c).unwrap().to_string_repr(), "2024-03-01 00:00:00");
        assert_eq!(eval_function("DATETRUNC", &[s("hour"), dt.clone()], &c).unwrap().to_string_repr(), "2024-03-15 14:00:00");
        assert_eq!(eval_function("DATE_BUCKET", &[s("day"), SqlValue::I32(7), dt], &c).unwrap().to_string_repr(), "2024-03-11 00:00:00");
        assert_eq!(eval_function("SQL_VARIANT_PROPERTY", &[SqlValue::I32(1), s("BaseType")], &c).unwrap(), s("int"));
    }

    #[test]
    fn test_typ_hash_vectors_and_new_funcs() {
        let c = ctx();
        let s = |x: &str| SqlValue::String(x.into());
        let hex = |v: SqlValue| match v {
            SqlValue::Bytes(b) => b.iter().map(|x| format!("{:02x}", x)).collect::<String>(),
            other => panic!("{:?}", other),
        };
        let h = |algo: &str, input: &str| hex(eval_function("HASHBYTES", &[s(algo), s(input)], &c).unwrap());
        // RFC 1321 / FIPS 180 known vectors
        assert_eq!(h("MD5", ""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(h("MD5", "The quick brown fox jumps over the lazy dog"), "9e107d9d372bb6826bd81d3542a419d6");
        assert_eq!(h("SHA1", ""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(h("SHA2_256", ""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(
            h("SHA2_512", "abc"),
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );
        // multi-block MD5/SHA1 input (> 64 bytes)
        let long = "a".repeat(200);
        assert_eq!(h("MD5", &long).len(), 32);
        assert_eq!(h("SHA1", &long).len(), 40);
        assert!(eval_function("HASHBYTES", &[s("NOPE"), s("x")], &c).is_err());

        assert_eq!(eval_function("FN_VARBINTOHEXSTR", &[SqlValue::Bytes(vec![1, 2, 0xab])], &c).unwrap(), s("0x0102ab"));
        assert_eq!(
            eval_function("FN_VARBINTOHEXSUBSTRING", &[SqlValue::I32(0), SqlValue::Bytes(vec![1, 2, 0xab]), SqlValue::I32(2), SqlValue::I32(2)], &c).unwrap(),
            s("02ab")
        );
        let z = eval_function("COMPRESS", &[s("hello hello hello hello")], &c).unwrap();
        assert_eq!(eval_function("DECOMPRESS", &[z], &c).unwrap(), SqlValue::Bytes(b"hello hello hello hello".to_vec()));
        match eval_function("CRYPT_GEN_RANDOM", &[SqlValue::I32(16)], &c).unwrap() {
            SqlValue::Bytes(b) => assert_eq!(b.len(), 16),
            other => panic!("{:?}", other),
        }
        assert_eq!(eval_function("STRING_ESCAPE", &[s("a\"b/\n"), s("json")], &c).unwrap(), s("a\\\"b\\/\\n"));
        assert_eq!(
            string_funcs::generate_series(&[SqlValue::I32(10), SqlValue::I32(1), SqlValue::I32(-3)]).unwrap(),
            vec![SqlValue::I32(10), SqlValue::I32(7), SqlValue::I32(4), SqlValue::I32(1)]
        );
        assert!(string_funcs::generate_series(&[SqlValue::I32(1), SqlValue::I32(2), SqlValue::I32(0)]).is_err());
        // JSON_OBJECT keeps argument order; trailing text selects ABSENT ON NULL
        assert_eq!(
            eval_function("JSON_OBJECT", &[s("b"), SqlValue::I32(1), s("a"), s("x")], &c).unwrap(),
            s("{\"b\":1,\"a\":\"x\"}")
        );
        assert_eq!(
            eval_function("JSON_OBJECT", &[s("a"), SqlValue::Null, s("b"), SqlValue::I32(2), s("ABSENT ON NULL")], &c).unwrap(),
            s("{\"b\":2}")
        );
        assert_eq!(eval_function("ROWCOUNT_BIG", &[], &c).unwrap(), SqlValue::I64(42));
    }

    #[test]
    fn test_additional_string_math_date_and_openjson_coverage() {
        let c = ctx();

        // Additional string funcs
        assert_eq!(
            eval_function("TRIM", &[SqlValue::String("  hi  ".into())], &c).unwrap(),
            SqlValue::String("hi".into())
        );
        assert_eq!(
            eval_function(
                "TRIM",
                &[SqlValue::String("!.".into()), SqlValue::String("..hi!!".into())],
                &c
            )
            .unwrap(),
            SqlValue::String("hi".into())
        );
        assert_eq!(
            eval_function("LTRIM", &[SqlValue::String("  hi  ".into())], &c).unwrap(),
            SqlValue::String("hi  ".into())
        );
        assert_eq!(
            eval_function("RTRIM", &[SqlValue::String("  hi  ".into())], &c).unwrap(),
            SqlValue::String("  hi".into())
        );
        assert_eq!(
            eval_function("UPPER", &[SqlValue::String("Abc".into())], &c).unwrap(),
            SqlValue::String("ABC".into())
        );
        assert_eq!(
            eval_function("LOWER", &[SqlValue::String("Abc".into())], &c).unwrap(),
            SqlValue::String("abc".into())
        );
        assert_eq!(
            eval_function("REPLICATE", &[SqlValue::String("ab".into()), SqlValue::I32(3)], &c)
                .unwrap(),
            SqlValue::String("ababab".into())
        );
        assert_eq!(
            eval_function("SPACE", &[SqlValue::I32(4)], &c).unwrap(),
            SqlValue::String("    ".into())
        );
        assert_eq!(
            eval_function("REVERSE", &[SqlValue::String("casSQL".into())], &c).unwrap(),
            SqlValue::String("LQSsac".into())
        );
        assert_eq!(
            eval_function("ASCII", &[SqlValue::String("A".into())], &c).unwrap(),
            SqlValue::I32(65)
        );
        assert_eq!(
            eval_function("CHAR", &[SqlValue::I32(65)], &c).unwrap(),
            SqlValue::String("A".into())
        );
        assert_eq!(
            eval_function("UNICODE", &[SqlValue::String("é".into())], &c).unwrap(),
            SqlValue::I32(233)
        );
        assert_eq!(
            eval_function("NCHAR", &[SqlValue::I32(233)], &c).unwrap(),
            SqlValue::String("é".into())
        );

        // Additional math funcs
        let pi = eval_function("PI", &[], &c).unwrap().to_f64().unwrap();
        assert!((pi - std::f64::consts::PI).abs() < 1e-12);
        assert!(
            (eval_function("LOG", &[SqlValue::F64(8.0), SqlValue::F64(2.0)], &c)
                .unwrap()
                .to_f64()
                .unwrap()
                - 3.0)
                .abs()
                < 1e-12
        );
        assert!(
            (eval_function("EXP", &[SqlValue::F64(0.0)], &c)
                .unwrap()
                .to_f64()
                .unwrap()
                - 1.0)
                .abs()
                < 1e-12
        );
        assert!(
            (eval_function("SQUARE", &[SqlValue::I32(7)], &c)
                .unwrap()
                .to_f64()
                .unwrap()
                - 49.0)
                .abs()
                < 1e-12
        );
        assert!(
            (eval_function("DEGREES", &[SqlValue::F64(std::f64::consts::PI)], &c)
                .unwrap()
                .to_f64()
                .unwrap()
                - 180.0)
                .abs()
                < 1e-9
        );
        assert!(
            (eval_function("RADIANS", &[SqlValue::F64(180.0)], &c)
                .unwrap()
                .to_f64()
                .unwrap()
                - std::f64::consts::PI)
                .abs()
                < 1e-9
        );
        assert!(
            (eval_function("SIN", &[SqlValue::F64(0.0)], &c).unwrap().to_f64().unwrap()).abs()
                < 1e-12
        );
        assert!(
            (eval_function("COS", &[SqlValue::F64(0.0)], &c).unwrap().to_f64().unwrap() - 1.0)
                .abs()
                < 1e-12
        );
        assert!(
            (eval_function("TAN", &[SqlValue::F64(0.0)], &c).unwrap().to_f64().unwrap()).abs()
                < 1e-12
        );
        assert!(
            (eval_function("ASIN", &[SqlValue::F64(0.0)], &c).unwrap().to_f64().unwrap()).abs()
                < 1e-12
        );
        assert!(
            (eval_function("ACOS", &[SqlValue::F64(1.0)], &c).unwrap().to_f64().unwrap()).abs()
                < 1e-12
        );
        assert!(
            (eval_function("ATAN", &[SqlValue::F64(0.0)], &c).unwrap().to_f64().unwrap()).abs()
                < 1e-12
        );
        assert!(
            (eval_function("ATN2", &[SqlValue::F64(0.0), SqlValue::F64(1.0)], &c)
                .unwrap()
                .to_f64()
                .unwrap())
            .abs()
                < 1e-12
        );

        // Additional date funcs
        assert!(matches!(eval_function("GETDATE", &[], &c).unwrap(), SqlValue::DateTime(_)));
        assert!(matches!(eval_function("GETUTCDATE", &[], &c).unwrap(), SqlValue::DateTime(_)));
        assert!(matches!(eval_function("SYSDATETIME", &[], &c).unwrap(), SqlValue::DateTime(_)));
        assert!(matches!(eval_function("SYSUTCDATETIME", &[], &c).unwrap(), SqlValue::DateTime(_)));
        assert!(matches!(eval_function("CURRENT_TIMESTAMP", &[], &c).unwrap(), SqlValue::DateTime(_)));
        assert!(matches!(
            eval_function("SYSDATETIMEOFFSET", &[], &c).unwrap(),
            SqlValue::DateTimeOffset(_, _)
        ));
        let dt = eval_function(
            "DATETIMEFROMPARTS",
            &[
                SqlValue::I32(2024),
                SqlValue::I32(6),
                SqlValue::I32(1),
                SqlValue::I32(10),
                SqlValue::I32(20),
                SqlValue::I32(30),
                SqlValue::I32(500),
            ],
            &c,
        )
        .unwrap();
        assert_eq!(dt.to_string_repr(), "2024-06-01 10:20:30.5");

        let dt2 = eval_function(
            "DATETIME2FROMPARTS",
            &[
                SqlValue::I32(2024),
                SqlValue::I32(6),
                SqlValue::I32(1),
                SqlValue::I32(10),
                SqlValue::I32(20),
                SqlValue::I32(30),
                SqlValue::I32(123456),
                SqlValue::I32(6),
            ],
            &c,
        )
        .unwrap();
        assert_eq!(dt2.to_string_repr(), "2024-06-01 10:20:30.123456");

        let t = eval_function(
            "TIMEFROMPARTS",
            &[
                SqlValue::I32(8),
                SqlValue::I32(15),
                SqlValue::I32(0),
                SqlValue::I32(5),
                SqlValue::I32(1),
            ],
            &c,
        )
        .unwrap();
        assert_eq!(t.to_string_repr(), "08:15:00.5");

        let big_diff = eval_function(
            "DATEDIFF_BIG",
            &[
                SqlValue::String("microsecond".into()),
                SqlValue::String("2020-01-01".into()),
                SqlValue::String("2024-01-01".into()),
            ],
            &c,
        )
        .unwrap();
        assert!(matches!(big_diff, SqlValue::I64(v) if v > i32::MAX as i64));

        // OPENJSON all 6 JSON type codes (0..=5)
        let all_types = SqlValue::String(
            r#"{"n":null,"s":"hi","num":42,"b":true,"a":[1],"o":{"x":1}}"#.into(),
        );
        let rows = openjson(&all_types, None).unwrap();
        assert_eq!(rows.len(), 6);
        let find_type = |k: &str| {
            rows.iter()
                .find(|r| r.key == SqlValue::String(k.into()))
                .unwrap()
                .json_type
        };
        assert_eq!(find_type("n"), 0);
        assert_eq!(find_type("s"), 1);
        assert_eq!(find_type("num"), 2);
        assert_eq!(find_type("b"), 3);
        assert_eq!(find_type("a"), 4);
        assert_eq!(find_type("o"), 5);
    }

    #[test]
    fn test_regression_review_findings_3_4_5_8() {
        let c = ctx();

        // Finding #3: multi-byte UTF-8 JSON path crossing prefix.len() must not panic
        let doc = SqlValue::String(r#"{"a":1}"#.into());
        assert!(eval_function(
            "JSON_VALUE",
            &[doc.clone(), SqlValue::String("🚀🚀🚀".into())],
            &c
        )
        .is_err());
        assert!(eval_function(
            "JSON_VALUE",
            &[doc, SqlValue::String("áéíóú".into())],
            &c
        )
        .is_err());

        // Finding #4: malformed XPath with ']' before '[' must not panic
        let xml = "<root><item>ok</item></root>";
        assert_eq!(xml_value(xml, "/root/a]b[1]").unwrap(), SqlValue::Null);
        assert_eq!(xml_value(xml, "/root/][").unwrap(), SqlValue::Null);
        assert_eq!(xml_value(xml, "/root/item[1]").unwrap(), SqlValue::String("ok".into()));

        // Finding #5a: huge REPLICATE / SPACE rejected safely without OOM
        assert!(eval_function(
            "REPLICATE",
            &[SqlValue::String("x".into()), SqlValue::I64(1_000_000_000)],
            &c
        )
        .is_err());
        assert!(eval_function(
            "REPLICATE",
            &[SqlValue::String("abcdef".into()), SqlValue::I64(i64::MAX)],
            &c
        )
        .is_err());
        assert!(eval_function("SPACE", &[SqlValue::I64(1_000_000_000)], &c).is_err());
        assert!(eval_function("SPACE", &[SqlValue::I64(i64::MAX)], &c).is_err());
        // Empty string replicate with huge count stays safe
        assert_eq!(
            eval_function(
                "REPLICATE",
                &[SqlValue::String("".into()), SqlValue::I64(i64::MAX)],
                &c
            )
            .unwrap(),
            SqlValue::String("".into())
        );

        // Finding #5b: SUBSTRING with start == i64::MIN must not overflow/panic
        assert_eq!(
            eval_function(
                "SUBSTRING",
                &[
                    SqlValue::String("abcdef".into()),
                    SqlValue::I64(i64::MIN),
                    SqlValue::I64(5)
                ],
                &c
            )
            .unwrap(),
            SqlValue::String("".into())
        );

        // Finding #8: CEILING / FLOOR on Decimal with scale > 38 must return Err(8115), not panic
        let bad_dec = SqlValue::Decimal {
            value: 123,
            scale: 50,
        };
        assert!(eval_function("CEILING", std::slice::from_ref(&bad_dec), &c).is_err());
        assert!(eval_function("FLOOR", &[bad_dec], &c).is_err());
    }

    #[test]
    fn test_parse_and_try_parse_funcs() {
        let c = ctx();
        let br_dec = eval_function(
            "PARSE",
            &[
                SqlValue::String("1.234,56".into()),
                SqlValue::String("decimal(10,2)".into()),
                SqlValue::String("pt-BR".into()),
            ],
            &c,
        )
        .unwrap();
        assert_eq!(br_dec.to_string_repr(), "1234.56");

        let br_date = eval_function(
            "PARSE",
            &[
                SqlValue::String("15/03/2024".into()),
                SqlValue::String("date".into()),
                SqlValue::String("pt-BR".into()),
            ],
            &c,
        )
        .unwrap();
        assert_eq!(br_date.to_string_repr(), "2024-03-15");

        let us_date = eval_function(
            "PARSE",
            &[
                SqlValue::String("03/15/2024".into()),
                SqlValue::String("date".into()),
                SqlValue::String("en-US".into()),
            ],
            &c,
        )
        .unwrap();
        assert_eq!(us_date.to_string_repr(), "2024-03-15");

        assert_eq!(
            eval_function(
                "TRY_PARSE",
                &[
                    SqlValue::String("12/25/2024".into()),
                    SqlValue::String("date".into()),
                    SqlValue::String("pt-BR".into()),
                ],
                &c,
            )
            .unwrap(),
            SqlValue::Null
        );
    }
}
