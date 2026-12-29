//! cas Management Studio (casStudio): CLI, servidor local da UI e janela.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#![allow(linker_messages)]
mod api;
mod assets;
mod batches;
mod exec;
mod http;
mod i18n;
#[cfg(test)]
mod itest;
#[allow(dead_code)]
mod plan;
mod planapi;
mod store;
mod tds;
mod tdsdata;
mod values;
mod window;

use clap::Parser;
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Parser, Debug)]
#[command(name = "casstudio", version, about = "cas Management Studio: administração e consultas do casSQL")]
struct Cli {
    /// Arquivos .sql para abrir
    files: Vec<PathBuf>,
    /// Servidor: host[,porta]
    #[arg(short = 'S', long = "server")]
    server: Option<String>,
    /// Logon
    #[arg(short = 'U', long = "user")]
    user: Option<String>,
    /// Banco de dados inicial
    #[arg(short = 'd', long = "database")]
    database: Option<String>,
    /// Porta local da interface (padrão: aleatória)
    #[arg(long)]
    port: Option<u16>,
    /// Só imprime a URL, sem abrir janela
    #[arg(long)]
    no_window: bool,
}

#[cfg(all(windows, not(debug_assertions)))]
fn attach_console() {
    use std::os::windows::io::IntoRawHandle;
    extern "system" {
        fn AttachConsole(pid: u32) -> i32;
        fn GetStdHandle(n: u32) -> isize;
        fn SetStdHandle(n: u32, h: isize) -> i32;
    }
    unsafe {
        let h = GetStdHandle(-11i32 as u32);
        if h != 0 && h != -1 {
            return; // stdout redirecionado pelo processo pai
        }
        if AttachConsole(u32::MAX) == 0 {
            return;
        }
        for (std_id, name) in [(-11i32 as u32, "CONOUT$"), (-12i32 as u32, "CONOUT$")] {
            if let Ok(f) = std::fs::OpenOptions::new().write(true).open(name) {
                SetStdHandle(std_id, f.into_raw_handle() as isize);
            }
        }
    }
}
#[cfg(not(all(windows, not(debug_assertions))))]
fn attach_console() {}

/// `host[,porta]` -> (host, porta).
fn parse_server(s: &str) -> (String, u16) {
    match s.rsplit_once(',') {
        Some((h, p)) => match p.trim().parse::<u16>() {
            Ok(p) => (h.trim().to_string(), p),
            Err(_) => (s.trim().to_string(), 1433),
        },
        None => (s.trim().to_string(), 1433),
    }
}

fn say(s: &str) {
    let _ = writeln!(std::io::stdout(), "{}", i18n::tr(s));
}

fn fatal(dir: &std::path::Path, msg: &str) -> ! {
    let msg = &i18n::tr(msg);
    let _ = writeln!(std::io::stderr(), "casstudio: {msg}");
    let _ = store::write_atomic(&dir.join("last-error.txt"), msg.as_bytes());
    std::process::exit(1);
}

fn token() -> String {
    use rand::RngCore;
    let mut b = [0u8; 24];
    rand::rngs::OsRng.fill_bytes(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// POST minimo em loopback (instancia unica). Devolve o corpo da resposta.
async fn post_local(port: u16, tok: &str, path: &str, body: &Value) -> Option<String> {
    let work = async {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.ok()?;
        let b = serde_json::to_vec(body).ok()?;
        let head = format!("POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nX-Studio-Token: {tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", b.len());
        s.write_all(head.as_bytes()).await.ok()?;
        s.write_all(&b).await.ok()?;
        let mut out = Vec::new();
        s.read_to_end(&mut out).await.ok()?;
        Some(String::from_utf8_lossy(&out).into_owned())
    };
    tokio::time::timeout(Duration::from_secs(3), work).await.ok().flatten()
}

/// Se ha um casstudio vivo (instance.json), entrega os arquivos a ele e devolve `true`.
async fn forward(dir: &std::path::Path, files: &[PathBuf], connect: &Option<Value>) -> bool {
    let Ok(raw) = std::fs::read(dir.join("instance.json")) else { return false };
    let Ok(v) = serde_json::from_slice::<Value>(&raw) else { return false };
    let (Some(port), Some(tok)) = (v["port"].as_u64(), v["token"].as_str()) else { return false };
    let port = port as u16;
    match post_local(port, tok, "/api/ping", &json!({})).await {
        Some(r) if r.contains("\"ok\":true") => {}
        _ => return false,
    }
    let files: Vec<String> = files.iter().filter_map(|f| std::path::absolute(f).ok()).map(|f| f.to_string_lossy().into_owned()).collect();
    post_local(port, tok, "/api/open-files", &json!({"files": files, "connect": connect})).await.is_some_and(|r| r.contains("\"ok\":true"))
}

#[tokio::main]
async fn main() {
    attach_console();
    let cli = Cli::parse();
    let dir = store::config_dir();
    let connect = cli.server.as_ref().map(|s| {
        let (host, port) = parse_server(s);
        json!({"host": host, "port": port, "user": cli.user.clone().unwrap_or_default(), "database": cli.database.clone().unwrap_or_default()})
    });
    let single = !cli.no_window && cli.port.is_none();
    if single && forward(&dir, &cli.files, &connect).await {
        return;
    }

    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", cli.port.unwrap_or(0))).await {
        Ok(l) => l,
        Err(e) => fatal(&dir, &format!("não foi possível abrir a porta local {}: {e}", cli.port.unwrap_or(0))),
    };
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
    let tok = token();
    let app = api::App::new(store::Store::new(dir.clone()));
    for e in app.queue_files(&cli.files.iter().map(|f| f.to_string_lossy().into_owned()).collect::<Vec<_>>()) {
        let _ = writeln!(std::io::stderr(), "casstudio: arquivo ignorado: {e}");
    }
    app.pending.lock().unwrap_or_else(|e| e.into_inner()).connect = connect;

    let url = format!("http://127.0.0.1:{port}/?t={tok}");
    let _ = store::write_atomic(&dir.join("last-url.txt"), url.as_bytes());
    if single {
        let _ = store::write_atomic(&dir.join("instance.json"), json!({"port": port, "token": tok, "pid": std::process::id()}).to_string().as_bytes());
    }
    say(&url);

    let srv = Arc::new(http::Server { port, token: tok });
    let a2 = app.clone();
    let handler: http::Handler = Arc::new(move |req| {
        let a = a2.clone();
        Box::pin(async move { api::handle(a, req).await })
    });
    tokio::spawn(http::serve(listener, srv, handler));

    let mut browser = None;
    if !cli.no_window {
        match window::open(&url, &dir) {
            Ok(window::Opened::App(c)) => browser = Some(c),
            Ok(window::Opened::Default) => {}
            Err(e) => say(&format!("Não foi possível abrir o navegador ({e}). Abra a URL acima.")),
        }
    }

    let started = Instant::now();
    let mut seen_request = false;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut sweep = 0u32;
    let mut browser_wait = browser.take().map(|mut c| {
        tokio::spawn(async move {
            let _ = c.wait().await;
            started.elapsed()
        })
    });
    loop {
        tokio::select! {
            _ = app.quit.notified() => break,
            _ = tokio::signal::ctrl_c() => break,
            r = async { browser_wait.as_mut().unwrap().await }, if browser_wait.is_some() => {
                browser_wait = None;
                // o Chromium com perfil ja aberto entrega a janela ao processo existente e sai logo: ai vale o /api/bye
                if r.is_ok_and(|d| d > Duration::from_secs(5)) {
                    break;
                }
            }
            _ = tick.tick() => {
                let bye = *app.bye_at.lock().unwrap_or_else(|e| e.into_inner());
                if bye.is_some_and(|t| t.elapsed() >= Duration::from_secs(15)) {
                    break;
                }
                if app.touched() { seen_request = true; }
                if !cli.no_window && !seen_request && started.elapsed() > Duration::from_secs(180) {
                    break;
                }
                sweep += 1;
                if sweep.is_multiple_of(30) { app.sweep_jobs(); app.keepalive(); }
            }
        }
    }
    if single {
        let _ = std::fs::remove_file(dir.join("instance.json"));
    }
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn servidor_host_porta() {
        assert_eq!(parse_server("127.0.0.1,14341"), ("127.0.0.1".into(), 14341));
        assert_eq!(parse_server("srv"), ("srv".into(), 1433));
        assert_eq!(parse_server(" srv , 1500 "), ("srv".into(), 1500));
        assert_eq!(parse_server("srv,abc"), ("srv,abc".into(), 1433));
    }

    #[test]
    fn token_aleatorio() {
        let (a, b) = (token(), token());
        assert_ne!(a, b);
        assert_eq!(a.len(), 48);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
    }
}
