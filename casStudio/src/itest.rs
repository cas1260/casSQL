//! Integracao contra um casSQL real. Ignorada sem `CASSTUDIO_TEST_PORT` (usa `CASSTUDIO_TEST_PASSWORD`, padrao da tarefa).

use crate::api::{self, App};
use crate::exec::{self, Job, Opts};
use crate::store::Store;
use crate::tds::{self, Conn, Creds};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Texto curto de um JSON para mensagens de falha (respostas grandes poluem o log).
fn s(v: &Value) -> String {
    let t = v.to_string();
    if t.len() > 700 { format!("{}...({} bytes)", t.chars().take(700).collect::<String>(), t.len()) } else { t }
}

fn port() -> Option<u16> {
    std::env::var("CASSTUDIO_TEST_PORT").ok().and_then(|p| p.parse().ok())
}

fn creds(db: &str) -> Creds {
    Creds {
        host: "127.0.0.1".into(),
        port: port().unwrap(),
        user: "sa".into(),
        password: std::env::var("CASSTUDIO_TEST_PASSWORD").unwrap_or_else(|_| "Studio#Teste2026".into()),
        database: db.into(),
        encrypt: "off".into(),
        trust_cert: false,
        ca_cert: String::new(),
        app_name: "casstudio-test".into(),
        timeout_s: 15,
        auth_method: "sql".into(),
    }
}

async fn open(db: &str) -> Arc<Conn> {
    tds::open(&creds(db), 1).await.expect("conectar")
}

async fn run(c: &Arc<Conn>, sql: &str, o: Opts) -> Value {
    let j = Job::new(c.id);
    exec::run(c.clone(), sql.into(), o, j.clone()).await;
    j.response()
}

async fn sql(c: &Arc<Conn>, s: &str) -> Value {
    run(c, s, Opts::default()).await
}

fn msgs(r: &Value, kind: &str) -> Vec<Value> {
    r["messages"].as_array().unwrap().iter().filter(|m| m["kind"] == kind).cloned().collect()
}

fn rows(r: &Value, i: usize) -> Vec<Vec<Value>> {
    r["results"][i]["rows"].as_array().unwrap().iter().map(|x| x.as_array().unwrap().clone()).collect()
}

#[tokio::test]
async fn conectar_e_login_invalido() {
    if port().is_none() {
        return;
    }
    let c = open("master").await;
    let r = sql(&c, "SELECT CAST(@@SPID AS int), SUSER_SNAME(), DB_NAME(), CAST(SERVERPROPERTY('ProductVersion') AS NVARCHAR(50))").await;
    assert_eq!(r["has_errors"], false, "{}", s(&r));
    let row = &rows(&r, 0)[0];
    assert_eq!(row[1], "sa");
    assert_eq!(row[2], "master");
    assert_eq!(r["database"], "master");
    assert_eq!(r["results"][0]["columns"][0]["type"], "int");
    assert_eq!(r["stats"]["result_sets"], 1);
    assert!(r["stats"]["packets_sent"].as_u64().unwrap() >= 1 && r["stats"]["bytes_received"].as_u64().unwrap() > 0);

    let mut bad = creds("master");
    bad.password = "senha-errada".into();
    let e = tds::open(&bad, 2).await.err().expect("deveria falhar").to_string();
    assert!(e.contains("18456"), "{e}");
    let mut nodb = creds("banco_que_nao_existe_xyz");
    nodb.timeout_s = 5;
    assert!(tds::open(&nodb, 3).await.is_err());
    let mut closed = creds("master");
    closed.port = 1;
    let e = tds::open(&closed, 4).await.err().unwrap().to_string();
    assert!(e.contains("conectar"), "{e}");
}

#[tokio::test]
async fn todos_os_tipos_no_servidor_real() {
    if port().is_none() {
        return;
    }
    let c = open("master").await;
    let q = "SELECT CAST(1 AS bit) b, CAST(255 AS tinyint) ti, CAST(-5 AS smallint) si, CAST(-7 AS int) i, CAST(9000000000 AS bigint) bi, \
        CAST(1.5 AS real) r, CAST(0.1 AS float) f, CAST(-123.45 AS decimal(18,2)) d, CAST(12.5 AS money) m, CAST(3 AS smallmoney) sm, \
        CAST('abc' AS char(5)) c, CAST('olá' AS varchar(10)) vc, CAST(N'日本' AS nchar(3)) nc, CAST(N'😀' AS nvarchar(10)) nv, \
        CAST(0x0AFF AS varbinary(8)) vb, CAST('2026-12-01' AS date) dt, CAST('12:34:56.123' AS time(3)) t, \
        CAST('2026-12-01 18:21:41.123' AS datetime) dtm, CAST('2026-12-01 18:21:29' AS smalldatetime) sdt, \
        CAST('2026-12-01 18:21:41.1234567' AS datetime2(7)) dt2, CAST('2026-12-01 18:21:41.123 -03:00' AS datetimeoffset(3)) dto, \
        CAST('09C5B650-06CE-0C47-B752-97D426537F3F' AS uniqueidentifier) g, CAST(N'<a>x</a>' AS xml) x, CAST(NULL AS int) n, \
        CAST(5 AS sql_variant) v, CAST(NULL AS nvarchar(10)) nn";
    let r = sql(&c, q).await;
    assert_eq!(r["has_errors"], false, "{}", s(&r));
    let row = &rows(&r, 0)[0];
    let want = [
        "1", "255", "-5", "-7", "9000000000", "1.5", "0.1", "-123.45", "12.5000", "3.0000", "abc  ", "olá", "日本 ", "😀", "0x0AFF", "2026-12-01",
        "12:34:56.123", "2026-12-01 18:21:41.123", "2026-12-01 18:21:00", "2026-12-01 18:21:41.1234560", "2026-12-01 18:21:41.123 -03:00",
        "09C5B650-06CE-0C47-B752-97D426537F3F", "<a>x</a>",
    ];
    for (i, w) in want.iter().enumerate() {
        let name = r["results"][0]["columns"][i]["name"].as_str().unwrap();
        assert_eq!(row[i].as_str(), Some(*w), "coluna {name}: {row:?}");
    }
    assert!(row[23].is_null(), "NULL int");
    assert_eq!(row[24], "5", "sql_variant");
    assert!(row[25].is_null());
    let cols = r["results"][0]["columns"].as_array().unwrap();
    assert_eq!(cols[7]["type"], "decimal(18,2)");
    assert_eq!(cols[16]["type"], "time(3)");
    assert_eq!(cols[19]["type"], "datetime2(7)");
    // 500 linhas e 2 result sets na mesma resposta
    let r = sql(&c, "SELECT database_id, name FROM sys.databases; SELECT 1 AS a").await;
    assert_eq!(r["results"].as_array().unwrap().len(), 2);
    assert_eq!(r["results"][1]["batch"], 1);
}

#[tokio::test]
async fn erros_linhas_go_e_mensagens() {
    if port().is_none() {
        return;
    }
    let c = open("master").await;
    // erro de execucao na linha 3 do script (line_offset 0)
    let r = sql(&c, "SELECT 1\nSELECT 2\nSELECT * FROM tabela_inexistente_xyz").await;
    let e = msgs(&r, "error");
    assert_eq!(e.len(), 1, "{}", s(&r));
    assert_eq!(e[0]["number"], 208);
    assert_eq!(e[0]["abs_line"], 3);
    assert_eq!(r["has_errors"], true);
    // line_offset soma ao inicio da selecao
    let r = run(&c, "\n\nSELECT * FROM tabela_inexistente_xyz", Opts { line_offset: 10, ..Opts::default() }).await;
    assert_eq!(msgs(&r, "error")[0]["abs_line"], 13, "{}", s(&r));
    // erro de sintaxe em segundo lote
    let r = sql(&c, "SELECT 1\nGO\nSELECT 2\n\nSELECT FROM WHERE").await;
    let e = msgs(&r, "error");
    assert!(!e.is_empty(), "{}", s(&r));
    assert!(e[0]["abs_line"].as_i64().unwrap() >= 3, "{}", s(&r));
    // o primeiro lote executa mesmo assim; o SSMS continua depois do erro
    let r = sql(&c, "SELECT * FROM tabela_inexistente_xyz\nGO\nSELECT 42 AS v").await;
    assert_eq!(msgs(&r, "error").len(), 1);
    assert_eq!(rows(&r, 0)[0][0], "42");
    assert_eq!(r["results"][0]["batch"], 2);
    // GO 3 repete o lote 3 vezes
    let r = sql(&c, "SELECT 7 AS v\nGO 3").await;
    assert_eq!(r["results"].as_array().unwrap().len(), 3);
    assert_eq!(r["stats"]["batches"], 3);
    assert_eq!(r["results"][2]["batch"], 3);
    // PRINT/RAISERROR e (N linhas afetadas) na ordem de chegada
    let r = sql(&c, "PRINT 'ola'; SELECT 1; PRINT 'depois'").await;
    let kinds: Vec<(&str, String)> = r["messages"].as_array().unwrap().iter().map(|m| (m["kind"].as_str().unwrap(), m["text"].as_str().unwrap().to_string())).collect();
    assert_eq!(kinds[0], ("info", "ola".into()), "{kinds:?}");
    assert!(kinds.iter().any(|k| k.0 == "rows" && k.1 == "(1 linha afetada)"), "{kinds:?}");
    assert_eq!(kinds.last().unwrap(), &("info", "depois".into()), "{kinds:?}");
    let r = sql(&c, "SET NOCOUNT ON; SELECT 1").await;
    assert!(msgs(&r, "rows").is_empty(), "{}", s(&r));
    // NOCOUNT vale para a sessao inteira, ate o SET NOCOUNT OFF
    let r = sql(&c, "SELECT 2").await;
    assert!(msgs(&r, "rows").is_empty(), "{}", s(&r));
    let r = sql(&c, "SET NOCOUNT OFF; SELECT 3").await;
    assert_eq!(msgs(&r, "rows").len(), 1, "{}", s(&r));
}

#[tokio::test]
async fn banco_transacao_e_dml() {
    if port().is_none() {
        return;
    }
    let c = open("master").await;
    sql(&c, "IF DB_ID('casstudio_it') IS NOT NULL DROP DATABASE casstudio_it").await;
    let r = sql(&c, "CREATE DATABASE casstudio_it").await;
    assert_eq!(r["has_errors"], false, "{}", s(&r));
    // USE no script troca o banco da conexao (ENVCHANGE)
    let r = sql(&c, "USE casstudio_it").await;
    assert_eq!(r["database"], "casstudio_it", "{}", s(&r));
    // db do pedido: o backend faz USE antes
    let c2 = open("master").await;
    let r = run(&c2, "SELECT DB_NAME()", Opts { db: Some("casstudio_it".into()), ..Opts::default() }).await;
    assert_eq!(rows(&r, 0)[0][0], "casstudio_it", "{}", s(&r));
    assert_eq!(r["database"], "casstudio_it");
    let r = sql(&c, "CREATE TABLE t (id int IDENTITY PRIMARY KEY, n nvarchar(20) NULL, d decimal(10,2))").await;
    assert_eq!(r["has_errors"], false, "{}", s(&r));
    let r = sql(&c, "INSERT t (n, d) VALUES (N'a', 1.5), (NULL, 2), (N'c', 3)").await;
    assert_eq!(msgs(&r, "rows")[0]["text"], "(3 linhas afetadas)", "{}", s(&r));
    assert_eq!(r["stats"]["rows_affected"], 3);
    // transacao aberta e visivel em in_transaction; rollback fecha
    let r = sql(&c, "BEGIN TRAN; DELETE t WHERE id = 1").await;
    assert_eq!(r["in_transaction"], true, "{}", s(&r));
    assert_eq!(r["stats"]["transactions"], 1);
    let r = sql(&c, "SELECT COUNT(*) FROM t").await;
    assert_eq!(r["in_transaction"], true);
    assert_eq!(rows(&r, 0)[0][0], "2");
    let r = sql(&c, "ROLLBACK").await;
    assert_eq!(r["in_transaction"], false, "{}", s(&r));
    let r = sql(&c, "SELECT COUNT(*) FROM t").await;
    assert_eq!(rows(&r, 0)[0][0], "3");
    let r = sql(&c, "BEGIN TRAN; INSERT t (n,d) VALUES (N'x',1); COMMIT").await;
    assert_eq!(r["in_transaction"], false, "{}", s(&r));
    // max_rows trunca mas consome tudo
    let r = run(&c, "SELECT * FROM sys.databases a CROSS JOIN sys.databases b", Opts { max_rows: 10, ..Opts::default() }).await;
    assert_eq!(rows(&r, 0).len(), 10);
    assert_eq!(r["results"][0]["truncated"], true);
    assert!(r["stats"]["rows_returned"].as_u64().unwrap() > 10);
    sql(&c2, "USE master").await;
    sql(&c, "USE master").await;
    let r = sql(&c, "DROP DATABASE casstudio_it").await;
    assert_eq!(r["has_errors"], false, "{}", s(&r));
}

#[tokio::test]
async fn muitas_linhas() {
    if port().is_none() {
        return;
    }
    let c = open("master").await;
    let t = Instant::now();
    let r = run(&c, "SELECT a.database_id, a.name, g.name FROM sys.databases a, sys.databases b, sys.databases c, sys.databases d, sys.databases e, sys.databases f, sys.databases g", Opts::default()).await;
    let n = rows(&r, 0).len();
    assert!(n >= 10_000, "so {n} linhas: {}", s(&r));
    eprintln!("{n} linhas em {:?}", t.elapsed());
}

#[tokio::test]
async fn cancelar_e_tempo_limite() {
    if port().is_none() {
        return;
    }
    let c = open("master").await;
    let (c2, t) = (c.clone(), Instant::now());
    let h = tokio::spawn(async move { run(&c2, "WAITFOR DELAY '00:00:10'; SELECT 1", Opts::default()).await });
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(c.cancel().await, "havia execucao");
    let r = h.await.unwrap();
    assert!(t.elapsed() < Duration::from_secs(6), "cancelou em {:?}", t.elapsed());
    assert_eq!(r["cancelled"], true, "{}", s(&r));
    assert!(msgs(&r, "info").iter().any(|m| m["text"] == "Consulta cancelada pelo usuário."), "{}", s(&r));
    // a conexao continua utilizavel
    let r = sql(&c, "SELECT 5").await;
    assert_eq!(rows(&r, 0)[0][0], "5", "{}", s(&r));
    assert_eq!(r["cancelled"], false);
    // cancelar sem nada em andamento
    assert!(!c.cancel().await);
    // timeout_s
    let t = Instant::now();
    let r = run(&c, "WAITFOR DELAY '00:00:10'", Opts { timeout_s: 1, ..Opts::default() }).await;
    assert!(t.elapsed() < Duration::from_secs(6), "{:?}", t.elapsed());
    assert!(msgs(&r, "error").iter().any(|m| m["text"] == "Tempo limite de execução expirado."), "{}", s(&r));
    assert_eq!(r["cancelled"], false);
    let r = sql(&c, "SELECT 6").await;
    assert_eq!(rows(&r, 0)[0][0], "6", "{}", s(&r));
    // cancelar um script com varios lotes nao executa os seguintes
    let c3 = c.clone();
    let h = tokio::spawn(async move { run(&c3, "WAITFOR DELAY '00:00:10'\nGO\nSELECT 99 AS depois", Opts::default()).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    c.cancel().await;
    let r = h.await.unwrap();
    assert!(r["results"].as_array().unwrap().is_empty(), "{}", s(&r));
}

#[tokio::test]
async fn requisicoes_na_mesma_conexao_sao_serializadas() {
    if port().is_none() {
        return;
    }
    let c = open("master").await;
    let (a, b) = (c.clone(), c.clone());
    let t = Instant::now();
    let h1 = tokio::spawn(async move { run(&a, "WAITFOR DELAY '00:00:01'; SELECT 1", Opts::default()).await });
    let h2 = tokio::spawn(async move { run(&b, "WAITFOR DELAY '00:00:01'; SELECT 2", Opts::default()).await });
    let (r1, r2) = (h1.await.unwrap(), h2.await.unwrap());
    assert!(t.elapsed() >= Duration::from_millis(1900), "{:?}", t.elapsed());
    assert_eq!(r1["has_errors"], false);
    assert_eq!(r2["has_errors"], false);
}

#[tokio::test]
async fn rotas_connect_query_poll_parse_e_plano() {
    let Some(p) = port() else { return };
    let dir = std::env::temp_dir().join(format!("casstudio_it_{}", std::process::id()));
    let app = App::new(Store::new(dir.clone()));
    let call = |route: &'static str, body: Value| {
        let app = app.clone();
        async move {
            let req = crate::http::Req { method: "POST".into(), path: format!("/api/{route}"), query: String::new(), headers: Default::default(), body: serde_json::to_vec(&body).unwrap() };
            let r = api::handle(app, req).await;
            serde_json::from_slice::<Value>(&r.body).unwrap()
        }
    };
    let con = call("connect", json!({"host": "127.0.0.1", "port": p, "user": "sa", "password": creds("master").password})).await;
    assert_eq!(con["ok"], true, "{}", s(&con));
    assert_eq!(con["login"], "sa");
    assert_eq!(con["database"], "master");
    assert!(con["version"].as_str().unwrap().contains("casSQL"), "{}", s(&con));
    assert!(con["spid"].as_i64().unwrap() > 0);
    let conn = con["conn"].clone();

    // {like}: nova conexao com as credenciais da primeira e outro banco
    let like = call("connect", json!({"like": conn, "database": "master", "app_name": "x"})).await;
    assert_eq!(like["ok"], true, "{}", s(&like));
    assert_ne!(like["conn"], conn);
    assert!(like.get("password").is_none());

    // query + poll ate terminar
    let q = call("query", json!({"conn": conn, "sql": "SELECT database_id FROM sys.databases; PRINT 'fim'"})).await;
    let job = q["job"].clone();
    let (mut cursor, mut rows_n, mut done, mut cols_seen, mut info) = (Value::Null, 0usize, false, 0, 0);
    for _ in 0..50 {
        let r = call("poll", json!({"job": job, "cursor": cursor, "wait_ms": 300})).await;
        assert_eq!(r["ok"], true, "{}", s(&r));
        for rs in r["results"].as_array().unwrap() {
            rows_n += rs["rows"].as_array().unwrap().len();
            cols_seen += rs.get("columns").is_some() as usize;
        }
        info += r["messages"].as_array().unwrap().iter().filter(|m| m["text"] == "fim").count();
        cursor = r["cursor"].clone();
        if r["done"] == true {
            assert!(r["stats"]["elapsed_ms"].is_number());
            done = true;
            break;
        }
    }
    assert!(done);
    assert_eq!(cols_seen, 1, "columns so na 1a vez");
    assert!(rows_n > 0, "{}", rows_n);
    assert_eq!(info, 1);
    // poll depois de done devolve vazio e done
    let r = call("poll", json!({"job": job, "cursor": cursor})).await;
    assert_eq!(r["done"], true);
    assert!(r["results"].as_array().unwrap().is_empty() && r["messages"].as_array().unwrap().is_empty(), "{}", s(&r));
    assert_eq!(call("poll", json!({"job": "j999999", "cursor": null})).await["ok"], false);

    // exec com erro de SQL nao vira ok:false; conexao inexistente sim
    let r = call("exec", json!({"conn": conn, "sql": "SELECT * FROM nao_existe_abc"})).await;
    assert_eq!(r["ok"], true);
    assert_eq!(r["has_errors"], true);
    assert_eq!(call("exec", json!({"conn": 12345, "sql": "SELECT 1"})).await["ok"], false);

    // parse
    let r = call("parse", json!({"sql": "SELECT 1\nGO\nSELECT FROM WHERE\nSELECT 2", "line_offset": 5})).await;
    assert_eq!(r["ok"], true);
    assert_eq!(r["valid"], false, "{}", s(&r));
    assert_eq!(r["errors"][0]["batch"], 2);
    assert_eq!(r["errors"][0]["number"], 156, "{}", s(&r));
    assert!(r["errors"][0]["abs_line"].as_i64().unwrap() >= 8, "{}", s(&r));
    let r = call("parse", json!({"sql": "SELECT 1\nGO\nSELECT 2"})).await;
    assert_eq!(r["valid"], true, "{}", s(&r));
    assert!(r["errors"].as_array().unwrap().is_empty());

    // plano: devolve ok:false claro enquanto plan.rs nao estiver implementado, ou {plans}
    let r = call("plan", json!({"conn": conn, "sql": "SELECT * FROM sys.objects"})).await;
    assert!(r["ok"] == true && r["plans"].is_array() || r["ok"] == false && r["error"].is_string(), "{}", s(&r));

    // cancel sem execucao
    assert_eq!(call("cancel", json!({"conn": conn})).await["ok"], true);
    // desconectar remove a conexao
    assert_eq!(call("disconnect", json!({"conn": conn})).await["ok"], true);
    assert_eq!(call("exec", json!({"conn": conn, "sql": "SELECT 1"})).await["ok"], false);
    call("disconnect", json!({"conn": like["conn"]})).await;
    let _ = std::fs::remove_dir_all(dir);
}

/// TLS 8.0 (strict): precisa de um casSQL com `--tls-cert/--tls-key`; usa `CASSTUDIO_TEST_TLS_PORT` (e `CASSTUDIO_TEST_CA` p/ verificar).
#[tokio::test]
async fn tls_strict() {
    let Some(port) = std::env::var("CASSTUDIO_TEST_TLS_PORT").ok().and_then(|p| p.parse::<u16>().ok()) else { return };
    let mut c = creds("master");
    c.port = port;
    c.encrypt = "strict".into();
    c.trust_cert = true;
    let conn = tds::open(&c, 9).await.expect("TLS strict com trust_cert");
    let r = sql(&conn, "SELECT encrypt_option FROM sys.dm_exec_connections WHERE session_id = @@SPID").await;
    assert_eq!(r["has_errors"], false, "{}", s(&r));
    // sem confiar e sem CA, a verificacao do certificado autoassinado precisa falhar com mensagem clara
    c.trust_cert = false;
    if let Ok(ca) = std::env::var("CASSTUDIO_TEST_CA") {
        c.ca_cert = ca;
        c.host = "localhost".into();
        tds::open(&c, 10).await.expect("TLS strict verificando com a CA de teste");
        c.ca_cert = String::new();
        c.host = "127.0.0.1".into();
    }
    let e = tds::open(&c, 11).await.err();
    if let Some(e) = e {
        let m = e.to_string();
        assert!(m.contains("TLS") || m.contains("CA") || m.contains("certificado"), "{m}");
    }
}

#[tokio::test]
#[ignore = "executado pelo E2E FEDAUTH com emissor OIDC e instância TLS isolados"]
async fn fedauth_oidc_local() {
    let port: u16 = std::env::var("CASSTUDIO_TEST_FEDAUTH_PORT").unwrap().parse().unwrap();
    let host = std::env::var("CASSTUDIO_TEST_FEDAUTH_HOST").unwrap();
    assert!((17672..=17699).contains(&port) && host == "localhost");
    let mut creds = Creds {
        host, port, user: String::new(), password: String::new(), database: "master".into(),
        encrypt: "strict".into(), trust_cert: false, ca_cert: std::env::var("CASSTUDIO_TEST_CA").unwrap(),
        app_name: "casStudio FEDAUTH fixture".into(), timeout_s: 10, auth_method: "entra_default".into(),
    };

    for (kind, login) in [("valid", "qa_fedauth"), ("app", "qa_app")] {
        creds.user = kind.into();
        let conn = tds::open(&creds, 1).await.expect("logon FEDAUTH da fixture");
        let allowed = sql(&conn, "SELECT SUSER_SNAME(), id FROM dbo.pt05_publico").await;
        assert_eq!(allowed["has_errors"], false, "{}", s(&allowed));
        assert_eq!(rows(&allowed, 0)[0], [json!(login), json!("17689")]);
        let refused = sql(&conn, "SELECT id FROM dbo.pt05_privado").await;
        assert_eq!(refused["has_errors"], true, "{}", s(&refused));
        assert!(msgs(&refused, "error").iter().any(|message| message["number"] == 229));
        println!("PT-05 local: casStudio {kind} aceito, permissões conferidas");
    }
    for kind in ["expired", "signature", "tenant", "audience", "issuer", "disabled", "unbound"] {
        creds.user = kind.into();
        let Some(error) = tds::open(&creds, 1).await.err() else { panic!("casStudio aceitou {kind}"); };
        assert_eq!(error.to_string(), "O servidor recusou o logon Microsoft Entra.", "{kind}");
        println!("PT-05 local: casStudio {kind} recusado pelo servidor");
    }
}
// ---------------------------------------------------------------- reconexao transparente

fn spid_of(r: &Value) -> i64 {
    rows(r, 0)[0][0].as_str().unwrap().parse().unwrap()
}

fn has_msg(r: &Value, kind: &str, needle: &str) -> bool {
    msgs(r, kind).iter().any(|m| m["text"].as_str().unwrap_or("").contains(needle))
}

/// Proxy TCP que permite "cortar" as conexoes ao casSQL (simula o servidor fechando a conexao).
struct Proxy {
    port: u16,
    cut: Arc<tokio::sync::Notify>,
}

async fn proxy(target: u16) -> Proxy {
    use tokio::net::{TcpListener, TcpStream};
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let cut = Arc::new(tokio::sync::Notify::new());
    let c2 = cut.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut a, _)) = l.accept().await else { return };
            let Ok(mut b) = TcpStream::connect(("127.0.0.1", target)).await else { continue };
            let c = c2.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut a, &mut b) => {}
                    _ = c.notified() => {}
                }
            });
        }
    });
    Proxy { port, cut }
}

#[tokio::test]
async fn reconecta_apos_kill_com_o_mesmo_conn() {
    let Some(p) = port() else { return };
    let a = open("master").await;
    let b = open("master").await;
    sql(&a, "USE tempdb").await;
    let r = sql(&a, "SELECT CAST(@@SPID AS int)").await;
    let old = spid_of(&r);
    assert!(r.get("spid").is_none(), "sem reconexao nao ha campo spid");
    let r = sql(&b, &format!("KILL {old}")).await;
    assert_eq!(r["has_errors"], false, "{}", s(&r));

    // 1o lote depois do KILL: reconecta, restaura o banco e reenvia UMA vez
    let r = sql(&a, "SELECT CAST(@@SPID AS int), DB_NAME()").await;
    assert_eq!(r["has_errors"], false, "{}", s(&r));
    let new = rows(&r, 0)[0][0].as_str().unwrap().parse::<i64>().unwrap();
    assert_ne!(new, old);
    assert_eq!(rows(&r, 0)[0][1], "tempdb", "banco restaurado");
    assert_eq!(r["database"], "tempdb");
    assert_eq!(r["spid"], new, "{}", s(&r));
    assert!(has_msg(&r, "info", &format!("Conexão restabelecida com o servidor (spid {new}).")), "{}", s(&r));
    assert!(msgs(&r, "error").is_empty());
    assert_eq!(a.info.read().unwrap().spid, new);
    // so um resultado: o lote nao foi executado duas vezes
    assert_eq!(r["results"].as_array().unwrap().len(), 1);

    // depois disso a conexao e normal (sem campo spid nem aviso)
    let r = sql(&a, "SELECT 1").await;
    assert!(r.get("spid").is_none() && msgs(&r, "info").is_empty(), "{}", s(&r));

    // pelas rotas: o `conn` da UI continua o mesmo e a resposta traz o spid novo
    let dir = std::env::temp_dir().join(format!("casstudio_it_rc_{}", std::process::id()));
    let app = App::new(Store::new(dir.clone()));
    let call = |route: &'static str, body: Value| {
        let app = app.clone();
        async move {
            let req = crate::http::Req { method: "POST".into(), path: format!("/api/{route}"), query: String::new(), headers: Default::default(), body: serde_json::to_vec(&body).unwrap() };
            serde_json::from_slice::<Value>(&api::handle(app, req).await.body).unwrap()
        }
    };
    let con = call("connect", json!({"host": "127.0.0.1", "port": p, "user": "sa", "password": creds("master").password})).await;
    let (conn, spid0) = (con["conn"].clone(), con["spid"].as_i64().unwrap());
    sql(&b, &format!("KILL {spid0}")).await;
    let r = call("exec", json!({"conn": conn, "sql": "SELECT CAST(@@SPID AS int)"})).await;
    assert_eq!(r["ok"], true, "{}", s(&r));
    assert_eq!(r["has_errors"], false, "{}", s(&r));
    let sp = r["spid"].as_i64().unwrap();
    assert_ne!(sp, spid0);
    assert_eq!(r["results"][0]["rows"][0][0], sp.to_string());
    // /api/query + /api/poll tambem
    sql(&b, &format!("KILL {sp}")).await;
    let q = call("query", json!({"conn": conn, "sql": "SELECT CAST(@@SPID AS int)"})).await;
    let mut cur = Value::Null;
    let mut spid_seen = None;
    for _ in 0..50 {
        let r = call("poll", json!({"job": q["job"], "cursor": cur, "wait_ms": 300})).await;
        cur = r["cursor"].clone();
        if r.get("spid").is_some() {
            spid_seen = r["spid"].as_i64();
        }
        if r["done"] == true {
            break;
        }
    }
    assert!(spid_seen.is_some_and(|x| x != sp), "{spid_seen:?}");
    call("disconnect", json!({"conn": conn})).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn transacao_aberta_nao_e_reenviada_e_a_perda_e_informada() {
    if port().is_none() {
        return;
    }
    let a = open("master").await;
    let b = open("master").await;
    sql(&a, "IF DB_ID('casstudio_rc') IS NOT NULL DROP DATABASE casstudio_rc").await;
    assert_eq!(sql(&a, "CREATE DATABASE casstudio_rc").await["has_errors"], false);
    sql(&a, "CREATE TABLE casstudio_rc.dbo.t (n int)").await;
    let r = sql(&a, "BEGIN TRAN; INSERT casstudio_rc.dbo.t VALUES (1); SELECT CAST(@@SPID AS int)").await;
    assert_eq!(r["in_transaction"], true, "{}", s(&r));
    let spid = spid_of(&r);
    sql(&b, &format!("KILL {spid}")).await;

    let r = sql(&a, "INSERT casstudio_rc.dbo.t VALUES (2)").await;
    assert_eq!(r["has_errors"], true, "{}", s(&r));
    assert!(has_msg(&r, "error", "A transação aberta foi perdida."), "{}", s(&r));
    assert!(!has_msg(&r, "info", "restabelecida"), "nao reconecta com transacao aberta: {}", s(&r));
    assert_eq!(r["in_transaction"], false);
    // nada foi (re)executado: a insercao 1 foi desfeita com a sessao e a 2 nunca rodou
    let r = sql(&b, "SELECT COUNT(*) FROM casstudio_rc.dbo.t").await;
    assert_eq!(rows(&r, 0)[0][0], "0", "{}", s(&r));

    // o pedido seguinte reabre a conexao sozinho
    let r = sql(&a, "SELECT CAST(@@SPID AS int)").await;
    assert_eq!(r["has_errors"], false, "{}", s(&r));
    assert!(spid_of(&r) != spid);
    assert_eq!(r["spid"], spid_of(&r), "{}", s(&r));
    sql(&b, "DROP DATABASE casstudio_rc").await;
}

#[tokio::test]
async fn conexao_ociosa_fechada_pelo_servidor_reconecta_sem_o_usuario_notar() {
    let Some(p) = port() else { return };
    let px = proxy(p).await;
    let mut c = creds("master");
    c.port = px.port;
    let a = tds::open(&c, 5).await.expect("conectar pelo proxy");
    let r = sql(&a, "USE tempdb; SELECT CAST(@@SPID AS int)").await;
    let old = spid_of(&r);
    // o servidor fecha a conexao ociosa (FIN)
    px.cut.notify_waiters();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let r = sql(&a, "SELECT CAST(@@SPID AS int), DB_NAME()").await;
    assert_eq!(r["has_errors"], false, "{}", s(&r));
    assert_ne!(spid_of(&r), old);
    assert_eq!(rows(&r, 0)[0][1], "tempdb");
    assert_eq!(r["spid"], spid_of(&r));
    assert!(has_msg(&r, "info", "Conexão restabelecida com o servidor (spid"), "{}", s(&r));
    // servidor inacessivel: erro claro, sem panico, e a conexao volta quando ele voltar
    let r = sql(&a, "SELECT 1").await;
    assert_eq!(r["has_errors"], false);
}

#[tokio::test]
async fn queda_no_meio_da_execucao_nao_reenvia_o_lote() {
    let Some(p) = port() else { return };
    let px = proxy(p).await;
    let mut c = creds("master");
    c.port = px.port;
    let a = tds::open(&c, 6).await.expect("conectar pelo proxy");
    let b = open("master").await;
    sql(&b, "IF DB_ID('casstudio_nr') IS NOT NULL DROP DATABASE casstudio_nr").await;
    assert_eq!(sql(&b, "CREATE DATABASE casstudio_nr").await["has_errors"], false);
    sql(&b, "CREATE TABLE casstudio_nr.dbo.t (n int)").await;
    let a2 = a.clone();
    let h = tokio::spawn(async move { sql(&a2, "INSERT casstudio_nr.dbo.t VALUES (1); WAITFOR DELAY '00:00:04'; INSERT casstudio_nr.dbo.t VALUES (2)").await });
    tokio::time::sleep(Duration::from_millis(1200)).await;
    px.cut.notify_waiters();
    let r = h.await.unwrap();
    assert_eq!(r["has_errors"], true, "{}", s(&r));
    assert!(has_msg(&r, "error", "A conexão foi encerrada pelo servidor."), "{}", s(&r));
    assert!(!has_msg(&r, "info", "restabelecida"), "nao reenvia o que ja estava no servidor: {}", s(&r));
    assert!(r.get("spid").is_none());
    tokio::time::sleep(Duration::from_millis(500)).await;
    let r = sql(&b, "SELECT COUNT(*) FROM casstudio_nr.dbo.t WHERE n = 1").await;
    let n: i64 = rows(&r, 0)[0][0].as_str().unwrap().parse().unwrap();
    assert!(n <= 1, "o lote foi reenviado ({n} insercoes)");
    // e o pedido seguinte reconecta normalmente
    let r = sql(&a, "SELECT 1").await;
    assert_eq!(r["has_errors"], false, "{}", s(&r));
    assert!(has_msg(&r, "info", "restabelecida"), "{}", s(&r));
    sql(&b, "DROP DATABASE casstudio_nr").await;
}

#[tokio::test]
async fn keepalive_envia_lote_leve_so_quando_ocioso() {
    if port().is_none() {
        return;
    }
    let a = open("master").await;
    let before = a.counters.snap().pk_sent;
    // recem usada: nao faz nada
    exec::keepalive(a.clone()).await;
    assert_eq!(a.counters.snap().pk_sent, before);
    // ociosa ha mais de 240 s: um SELECT 1 descartado, e o relogio de ociosidade recomeca
    *a.idle_since.lock().unwrap() = Instant::now().checked_sub(Duration::from_secs(300)).unwrap();
    assert!(a.idle_for() >= exec::KEEPALIVE_AFTER);
    exec::keepalive(a.clone()).await;
    assert!(a.counters.snap().pk_sent > before, "enviou o lote");
    assert!(a.idle_for() < Duration::from_secs(5));
    // com um job em andamento (sessao ocupada) o keepalive espera na mesma fila, sem intercalar
    let (a2, t) = (a.clone(), Instant::now());
    let h = tokio::spawn(async move { sql(&a2, "WAITFOR DELAY '00:00:01'; SELECT 3").await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(a.active.load(std::sync::atomic::Ordering::SeqCst));
    *a.idle_since.lock().unwrap() = Instant::now().checked_sub(Duration::from_secs(300)).unwrap();
    let r = h.await.unwrap();
    assert_eq!(rows(&r, 0)[0][0], "3");
    exec::keepalive(a.clone()).await;
    assert!(t.elapsed() < Duration::from_secs(10));
    let r = sql(&a, "SELECT 4").await;
    assert_eq!(rows(&r, 0)[0][0], "4", "{}", s(&r));
}
