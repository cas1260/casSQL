//! Interface gráfica do instalador: página local servida em `127.0.0.1` e aberta no navegador.
//!
//! ponytail: servidor HTTP mínimo da stdlib em vez de um toolkit nativo (GTK/Win32/Cocoa) ou de
//! um framework web. Teto: uma sessão local, um cliente por vez, sem TLS (loopback). Se a GUI
//! precisar de instalação remota, empacotamento nativo ou multiusuário, troque por um app real.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::path::PathBuf;

use anyhow::{anyhow, bail, Context, Result};
use cassql_platform::PlatformInfo;

use crate::i18n::tr;
use crate::plan::{self, InstallRequest, TargetOs};

const MAX_BODY: usize = 64 * 1024;
const HTML: &str = include_str!("ui.html");

/// Sobe a interface local, abre o navegador e processa requisições até o encerramento.
pub fn serve(open_browser: bool) -> Result<()> {
    let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .context("não foi possível abrir a porta local da interface")?;
    let addr = listener.local_addr()?;
    let token = session_token();
    let url = format!("http://127.0.0.1:{}/?t={}", addr.port(), token);

    println!("casSQL Installer — interface gráfica em:\n  {url}\n");
    println!("Pressione Ctrl+C para encerrar.");
    if open_browser {
        let _ = launch_browser(&url);
    }

    for stream in listener.incoming() {
        let mut stream = match stream {
            Ok(s) => s,
            Err(_) => continue,
        };
        match handle(&mut stream, &token) {
            Ok(Flow::Continue) => {}
            Ok(Flow::Quit) => break,
            Err(e) => {
                let _ = respond(&mut stream, 500, "application/json", &error_json(&e));
            }
        }
    }
    println!("casSQL Installer encerrado.");
    Ok(())
}

/// O que fazer depois de atender uma requisição.
enum Flow {
    Continue,
    /// O botão Sair da interface encerra o processo.
    Quit,
}

fn handle(stream: &mut TcpStream, token: &str) -> Result<Flow> {
    let peer = stream.peer_addr()?;
    if !is_loopback(&peer) {
        respond(stream, 403, "text/plain; charset=utf-8", "forbidden")?;
        return Ok(Flow::Continue);
    }

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(Flow::Continue);
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("/").to_string();

    let mut content_length = 0usize;
    let mut header = String::new();
    loop {
        header.clear();
        if reader.read_line(&mut header)? == 0 {
            break;
        }
        let trimmed = header.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some(value) = trimmed
            .split_once(':')
            .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .map(|(_, v)| v.trim())
        {
            content_length = value.parse().unwrap_or(0);
        }
    }
    if content_length > MAX_BODY {
        respond(stream, 413, "text/plain; charset=utf-8", "body too large")?;
        return Ok(Flow::Continue);
    }

    let (route, query) = path.split_once('?').unwrap_or((path.as_str(), ""));
    if query_param(query, "t").as_deref() != Some(token) && route != "/favicon.ico" {
        respond(
            stream,
            403,
            "text/plain; charset=utf-8",
            "invalid session token",
        )?;
        return Ok(Flow::Continue);
    }

    match (method.as_str(), route) {
        ("GET", "/") => respond(stream, 200, "text/html; charset=utf-8", &tr(HTML))?,
        ("GET", "/defaults") => {
            let payload = defaults_json();
            respond(stream, 200, "application/json", &payload)?
        }
        ("POST", "/install") => {
            let mut body = vec![0u8; content_length];
            reader.read_exact(&mut body)?;
            let json: serde_json::Value =
                serde_json::from_slice(&body).map_err(|e| anyhow!("JSON inválido: {}", e))?;
            match install_from_json(&json) {
                Ok(payload) => respond(stream, 200, "application/json", &payload)?,
                Err(e) => respond(stream, 400, "application/json", &error_json(&e))?,
            }
        }
        ("POST", "/quit") => {
            // O botão Sair encerra o instalador: sem isto o processo ficaria
            // esperando conexões depois de a janela ser fechada.
            respond(stream, 200, "application/json", r#"{"ok":true}"#)?;
            return Ok(Flow::Quit);
        }
        _ => respond(stream, 404, "text/plain; charset=utf-8", "not found")?,
    }
    Ok(Flow::Continue)
}

fn install_from_json(json: &serde_json::Value) -> Result<String> {
    let target = match json["target"].as_str().unwrap_or("") {
        "windows" => TargetOs::Windows,
        "macos" => TargetOs::Macos,
        "linux" => TargetOs::Linux,
        other => bail!("sistema operacional alvo inválido: '{}'", other),
    };
    let str_field = |key: &str| -> Result<String> {
        json[key]
            .as_str()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("campo obrigatório ausente: {}", key))
    };
    let port = json["port"]
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p > 0)
        .ok_or_else(|| anyhow!("porta TCP inválida"))?;

    // `generate_password` dispensa o campo de senha: o valor vem do OsRng.
    let generated = json["generate_password"].as_bool().unwrap_or(false);
    let sa_password = if generated {
        cassql_auth::AuthManager::generate_random_sa_password()
    } else {
        str_field("sa_password")?
    };

    let req = InstallRequest {
        target,
        binary: PathBuf::from(str_field("binary")?),
        data_dir: PathBuf::from(str_field("data_dir")?),
        log_dir: PathBuf::from(str_field("log_dir")?),
        port,
        listen_addr: json["listen_addr"]
            .as_str()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("127.0.0.1")
            .to_string(),
        sa_password,
        system_wide: json["system_wide"].as_bool().unwrap_or(false),
        apply: json["apply"].as_bool().unwrap_or(false),
        output_dir: PathBuf::from(str_field("output_dir")?),
    };

    let result = plan::run(&req).map_err(|e| anyhow!("{}", e))?;
    Ok(serde_json::to_string(&serde_json::json!({
        "ok": true,
        "applied": result.sa_password_applied,
        "service_name": result.service_name,
        "written_files": result.written_files,
        "install_commands": result.install_commands,
        "uninstall_commands": result.uninstall_commands,
        "notes": result.notes.iter().map(|n| tr(n)).collect::<Vec<_>>(),
        // Só é devolvida quando o próprio instalador a gerou: senha digitada
        // pelo usuário nunca volta pela resposta.
        "generated_sa_password": if generated { Some(&req.sa_password) } else { None },
    }))?)
}

fn defaults_json() -> String {
    let info = PlatformInfo::current();
    let target = TargetOs::current();
    let paths = plan::default_paths(target, false);
    let mut v = serde_json::json!({
        "detected_os": info.os,
        "arch": info.arch,
        "hostname": info.hostname,
        "target": target.as_str(),
        "binary": default_binary_path(target),
        "data_dir": paths.data_dir,
        "log_dir": paths.log_dir,
        "output_dir": paths.config_dir,
        "port": 1433,
        "listen_addr": "127.0.0.1",
    });
    // Já instalado: o instalador grava config.json ao lado do executável. Sem isso a
    // interface sugeria as pastas padrão e reconfigurar apontava o serviço para uma
    // pasta de dados vazia.
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));
    if let Some(dir) = exe_dir {
        merge_installed_config(&mut v, &dir);
    }
    serde_json::to_string(&v).unwrap_or_else(|_| "{}".to_string())
}

/// Sobrepõe aos padrões os valores do `config.json` em `dir`, se existir e for válido.
fn merge_installed_config(defaults: &mut serde_json::Value, dir: &std::path::Path) {
    let Ok(text) = std::fs::read_to_string(dir.join("config.json")) else {
        return;
    };
    let Ok(cfg) = serde_json::from_str::<serde_json::Value>(&text) else {
        return;
    };
    for key in ["data_dir", "log_dir", "port", "listen_addr"] {
        if let Some(val) = cfg.get(key).filter(|v| !v.is_null()) {
            defaults[key] = val.clone();
        }
    }
    defaults["output_dir"] = serde_json::json!(dir);
}

fn default_binary_path(target: TargetOs) -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .map(|dir| {
            dir.join(if target == TargetOs::Windows {
                "cassql.exe"
            } else {
                "cassql"
            })
        })
        .unwrap_or_else(|| PathBuf::from("cassql"))
        .to_string_lossy()
        .to_string()
}

fn error_json(e: &anyhow::Error) -> String {
    serde_json::to_string(&serde_json::json!({ "ok": false, "error": tr(&e.to_string()) }))
        .unwrap_or_else(|_| r#"{"ok":false,"error":"erro interno"}"#.to_string())
}

fn respond(stream: &mut TcpStream, status: u16, content_type: &str, body: &str) -> Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        _ => "Internal Server Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {len}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        len = body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn is_loopback(addr: &SocketAddr) -> bool {
    addr.ip().is_loopback()
}

fn query_param(query: &str, key: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.to_string())
}

/// Token de sessão aleatório (via `AuthManager::generate_random_sa_password`, que usa `OsRng`).
fn session_token() -> String {
    cassql_auth::AuthManager::generate_random_sa_password()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
}

fn launch_browser(url: &str) -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    };
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };
    cmd.stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_e_aleatorio_e_alfanumerico() {
        let a = session_token();
        let b = session_token();
        assert_ne!(a, b);
        assert!(a.len() >= 8, "token curto: {a}");
        assert!(a.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    #[test]
    fn query_param_le_token() {
        assert_eq!(query_param("t=abc&x=1", "t").as_deref(), Some("abc"));
        assert_eq!(query_param("", "t"), None);
    }

    #[test]
    fn install_json_valida_entradas() {
        // Sem campos obrigatórios → erro, não panic.
        assert!(install_from_json(&serde_json::json!({ "target": "linux" })).is_err());
        assert!(install_from_json(&serde_json::json!({ "target": "plan9" })).is_err());
        // Senha fraca é rejeitada antes de qualquer gravação.
        let dir = std::env::temp_dir().join(format!("cassql_gui_{}", std::process::id()));
        let err = install_from_json(&serde_json::json!({
            "target": "linux",
            "binary": dir.join("cassql"),
            "data_dir": dir.join("data"),
            "log_dir": dir.join("logs"),
            "output_dir": dir.join("out"),
            "sa_password": "fraca",
            "port": 1433,
            "apply": true
        }))
        .unwrap_err();
        assert!(err.to_string().to_lowercase().contains("password"));
        assert!(!dir.join("data").exists());
    }

    #[test]
    fn defaults_json_tem_campos_da_ui() {
        let v: serde_json::Value = serde_json::from_str(&defaults_json()).unwrap();
        for key in [
            "target",
            "binary",
            "data_dir",
            "log_dir",
            "output_dir",
            "port",
        ] {
            assert!(!v[key].is_null(), "campo ausente em /defaults: {key}");
        }
    }

    #[test]
    fn config_instalado_prevalece_sobre_os_padroes() {
        let dir = std::env::temp_dir().join(format!("cassql_gui_cfg_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut v = serde_json::json!({ "data_dir": "padrao", "port": 1433, "listen_addr": "x" });

        // Sem config.json: nada muda.
        merge_installed_config(&mut v, &dir);
        assert_eq!(v["data_dir"], "padrao");

        std::fs::write(
            dir.join("config.json"),
            r#"{ "data_dir": "D:\\casSQL\\data", "log_dir": "D:\\casSQL\\logs", "port": 1500 }"#,
        )
        .unwrap();
        merge_installed_config(&mut v, &dir);
        assert_eq!(v["data_dir"], "D:\\casSQL\\data");
        assert_eq!(v["log_dir"], "D:\\casSQL\\logs");
        assert_eq!(v["port"], 1500);
        assert_eq!(v["listen_addr"], "x", "chave ausente no config mantém o padrão");
        assert_eq!(v["output_dir"], serde_json::json!(dir));

        // JSON inválido é ignorado, não derruba a interface.
        std::fs::write(dir.join("config.json"), "{ quebrado").unwrap();
        merge_installed_config(&mut v, &dir);
        assert_eq!(v["port"], 1500);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn html_embarcado_tem_os_campos_e_rotas_que_o_backend_serve() {
        // A interface não usa <form>: os botões chamam /install e /quit por fetch.
        for id in [
            "f-target", "f-pw", "f-pw2", "f-gen", "f-port", "f-listen", "f-data", "f-log", "f-out",
        ] {
            assert!(HTML.contains(id), "ui.html sem o campo '{id}'");
        }
        assert!(HTML.contains("/defaults?t="), "ui.html não busca /defaults");
        assert!(HTML.contains("/install?t="), "ui.html não chama /install");
        assert!(HTML.contains("/quit?t="), "ui.html não chama /quit");
        assert!(
            HTML.contains("generate_password"),
            "ui.html não envia generate_password"
        );
    }
}
