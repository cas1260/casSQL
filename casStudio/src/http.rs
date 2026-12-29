//! Servidor HTTP/1.1 minimo para a UI local: so loopback, Host/Origin conferidos (anti DNS-rebinding), token de sessao.

use crate::assets;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub const MAX_BODY: usize = 64 * 1024 * 1024;
const MAX_HEAD: usize = 64 * 1024;

pub struct Req {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

pub struct Resp {
    pub status: u16,
    pub ctype: &'static str,
    pub body: Vec<u8>,
}

impl Resp {
    pub fn text(status: u16, t: &str) -> Resp {
        Resp { status, ctype: "text/plain; charset=utf-8", body: crate::i18n::tr(t).into_bytes() }
    }
    pub fn json(v: &serde_json::Value) -> Resp {
        Resp { status: 200, ctype: "application/json; charset=utf-8", body: serde_json::to_vec(v).unwrap_or_else(|_| b"{\"ok\":false,\"error\":\"erro interno\"}".to_vec()) }
    }
}

pub type BoxFut = Pin<Box<dyn Future<Output = Resp> + Send>>;
pub type Handler = Arc<dyn Fn(Req) -> BoxFut + Send + Sync>;

pub fn query_param(q: &str, key: &str) -> Option<String> {
    q.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == key).map(|(_, v)| pct_decode(v))
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() && s.is_char_boundary(i + 1) && s.is_char_boundary(i + 3) {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Comparacao em tempo constante.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let mut d = (a.len() != b.len()) as u32;
    for i in 0..a.len().max(b.len()) {
        d |= (a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0)) as u32;
    }
    d == 0
}

pub struct Server {
    pub port: u16,
    pub token: String,
}

fn reason(s: u16) -> &'static str {
    match s {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        _ => "Internal Server Error",
    }
}

async fn write_resp(s: &mut TcpStream, r: &Resp, head_only: bool, close: bool) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
         Content-Security-Policy: default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self'; object-src 'none'; frame-ancestors 'none'\r\n\
         Referrer-Policy: no-referrer\r\nConnection: {}\r\n\r\n",
        r.status,
        reason(r.status),
        r.ctype,
        r.body.len(),
        if close { "close" } else { "keep-alive" }
    );
    s.write_all(head.as_bytes()).await?;
    if !head_only {
        s.write_all(&r.body).await?;
    }
    s.flush().await
}

/// Le uma requisicao; `Ok(None)` = conexao fechada sem dados; `Err(resp)` = resposta de erro e fechar.
async fn read_req(s: &mut TcpStream, buf: &mut Vec<u8>) -> Result<Option<Req>, Resp> {
    let end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        if buf.len() > MAX_HEAD {
            return Err(Resp::text(431, "cabeçalhos grandes demais"));
        }
        let mut tmp = [0u8; 8192];
        let n = match tokio::time::timeout(Duration::from_secs(120), s.read(&mut tmp)).await {
            Ok(Ok(n)) => n,
            Ok(Err(_)) => return Ok(None),
            Err(_) => return if buf.is_empty() { Ok(None) } else { Err(Resp::text(408, "tempo esgotado")) },
        };
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let (method, target) = match (parts.next(), parts.next(), parts.next()) {
        (Some(m), Some(t), Some(v)) if v.starts_with("HTTP/1.") => (m.to_string(), t.to_string()),
        _ => return Err(Resp::text(400, "requisição inválida")),
    };
    let mut headers = HashMap::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    if headers.contains_key("transfer-encoding") {
        return Err(Resp::text(501, "Transfer-Encoding não suportado"));
    }
    let len = match headers.get("content-length") {
        None => 0,
        Some(v) => v.parse::<usize>().map_err(|_| Resp::text(400, "Content-Length inválido"))?,
    };
    if len > MAX_BODY {
        return Err(Resp::text(413, "corpo grande demais (máximo 64 MiB)"));
    }
    let body_start = end + 4;
    while buf.len() < body_start + len {
        let mut tmp = vec![0u8; (body_start + len - buf.len()).min(1 << 20)];
        match tokio::time::timeout(Duration::from_secs(120), s.read(&mut tmp)).await {
            Ok(Ok(n)) if n > 0 => buf.extend_from_slice(&tmp[..n]),
            _ => return Err(Resp::text(408, "corpo incompleto")),
        }
    }
    let body = buf[body_start..body_start + len].to_vec();
    buf.drain(..body_start + len);
    let (path, query) = target.split_once('?').map(|(a, b)| (a.to_string(), b.to_string())).unwrap_or((target, String::new()));
    Ok(Some(Req { method, path, query, headers, body }))
}

impl Server {
    fn host_ok(&self, h: &str) -> bool {
        h == format!("127.0.0.1:{}", self.port) || h == format!("localhost:{}", self.port)
    }

    fn origin_ok(&self, o: &str) -> bool {
        o == format!("http://127.0.0.1:{}", self.port) || o == format!("http://localhost:{}", self.port)
    }

    /// Verificacoes de seguranca + arquivos estaticos; as rotas `/api/*` seguem para o handler.
    pub async fn dispatch(&self, req: Req, h: &Handler) -> Resp {
        match req.headers.get("host") {
            Some(v) if self.host_ok(v) => {}
            _ => return Resp::text(403, "Host inválido"),
        }
        if let Some(o) = req.headers.get("origin") {
            if !self.origin_ok(o) {
                return Resp::text(403, "Origin inválido");
            }
        }
        let tok_ok = |t: Option<&str>| t.is_some_and(|t| ct_eq(t.as_bytes(), self.token.as_bytes()));
        if let Some(rest) = req.path.strip_prefix("/api/") {
            if req.method != "POST" {
                return Resp::text(405, "use POST");
            }
            let ok = if rest == "bye" { tok_ok(query_param(&req.query, "t").as_deref()) } else { tok_ok(req.headers.get("x-studio-token").map(String::as_str)) };
            if !ok {
                return Resp::json(&serde_json::json!({"ok": false, "error": crate::i18n::tr("Token de sessão inválido.")})).with_status(403);
            }
            return h(req).await;
        }
        if req.method != "GET" && req.method != "HEAD" {
            return Resp::text(405, "método não permitido");
        }
        if req.path == "/" && !tok_ok(query_param(&req.query, "t").as_deref()) {
            return Resp::text(403, "Token de sessão inválido. Abra o casStudio pelo atalho ou pela URL impressa.");
        }
        let p = if req.path == "/" { "/index.html" } else { req.path.as_str() };
        match assets::get(p) {
            Some(b) => Resp { status: 200, ctype: assets::mime(p), body: b },
            None => Resp::text(404, "não encontrado"),
        }
    }
}

impl Resp {
    pub fn with_status(mut self, s: u16) -> Resp {
        self.status = s;
        self
    }
}

async fn conn_loop(mut s: TcpStream, srv: Arc<Server>, h: Handler) {
    match s.peer_addr() {
        Ok(a) if a.ip().is_loopback() => {}
        _ => {
            let _ = write_resp(&mut s, &Resp::text(403, "somente loopback"), false, true).await;
            return;
        }
    }
    let mut buf = Vec::new();
    loop {
        match read_req(&mut s, &mut buf).await {
            Ok(None) => return,
            Err(r) => {
                let _ = write_resp(&mut s, &r, false, true).await;
                return;
            }
            Ok(Some(req)) => {
                let close = req.headers.get("connection").is_some_and(|v| v.eq_ignore_ascii_case("close"));
                let head_only = req.method == "HEAD";
                let r = srv.dispatch(req, &h).await;
                if write_resp(&mut s, &r, head_only, close).await.is_err() || close {
                    return;
                }
            }
        }
    }
}

pub async fn serve(listener: TcpListener, srv: Arc<Server>, h: Handler) {
    loop {
        let Ok((s, _)) = listener.accept().await else { continue };
        let _ = s.set_nodelay(true);
        tokio::spawn(conn_loop(s, srv.clone(), h.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn start() -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let srv = Arc::new(Server { port, token: "tok123".into() });
        let h: Handler = Arc::new(|r: Req| Box::pin(async move { Resp::json(&serde_json::json!({"ok": true, "len": r.body.len(), "path": r.path})) }));
        tokio::spawn(serve(l, srv, h));
        port
    }

    async fn raw(port: u16, req: String) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut out)).await;
        String::from_utf8_lossy(&out).into_owned()
    }

    fn post(port: u16, path: &str, extra: &str, body: &str) -> String {
        format!("POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Length: {}\r\n{extra}\r\n{body}", body.len())
    }

    #[test]
    fn token_e_tempo_constante() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"abcd"));
        assert!(!ct_eq(b"", b"a"));
        assert_eq!(query_param("a=1&t=x%20y&b=2", "t").as_deref(), Some("x y"));
        assert_eq!(query_param("t=abc", "t").as_deref(), Some("abc"));
        assert_eq!(query_param("t", "t"), None);
        assert_eq!(pct_decode("%"), "%");
        assert_eq!(pct_decode("%zz"), "%zz");
    }

    #[tokio::test]
    async fn api_exige_token_host_e_origin() {
        let port = start().await;
        let ok = raw(port, post(port, "/api/ping", "X-Studio-Token: tok123\r\n", "{}")).await;
        assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
        assert!(ok.contains("Content-Security-Policy: default-src 'self'"));
        assert!(ok.contains("X-Content-Type-Options: nosniff") && ok.contains("Cache-Control: no-store") && ok.contains("Referrer-Policy: no-referrer"));
        assert!(raw(port, post(port, "/api/ping", "", "{}")).await.starts_with("HTTP/1.1 403"));
        assert!(raw(port, post(port, "/api/ping", "X-Studio-Token: errado\r\n", "{}")).await.starts_with("HTTP/1.1 403"));
        let rebind = format!("POST /api/ping HTTP/1.1\r\nHost: evil.com:{port}\r\nConnection: close\r\nX-Studio-Token: tok123\r\nContent-Length: 2\r\n\r\n{{}}");
        assert!(raw(port, rebind).await.starts_with("HTTP/1.1 403"));
        let nohost = "POST /api/ping HTTP/1.1\r\nConnection: close\r\nX-Studio-Token: tok123\r\nContent-Length: 2\r\n\r\n{}".to_string();
        assert!(raw(port, nohost).await.starts_with("HTTP/1.1 403"));
        assert!(raw(port, post(port, "/api/ping", "X-Studio-Token: tok123\r\nOrigin: http://evil.com\r\n", "{}")).await.starts_with("HTTP/1.1 403"));
        let good_origin = format!("X-Studio-Token: tok123\r\nOrigin: http://localhost:{port}\r\n");
        assert!(raw(port, post(port, "/api/ping", &good_origin, "{}")).await.starts_with("HTTP/1.1 200"));
        let get = format!("GET /api/ping HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nX-Studio-Token: tok123\r\n\r\n");
        assert!(raw(port, get).await.starts_with("HTTP/1.1 405"));
    }

    #[tokio::test]
    async fn bye_usa_token_na_url_e_raiz_exige_token() {
        let port = start().await;
        assert!(raw(port, post(port, "/api/bye?t=tok123", "", "")).await.starts_with("HTTP/1.1 200"));
        assert!(raw(port, post(port, "/api/bye?t=x", "", "")).await.starts_with("HTTP/1.1 403"));
        assert!(raw(port, post(port, "/api/bye", "", "")).await.starts_with("HTTP/1.1 403"));
        let root = |q: &str| format!("GET /{q} HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n");
        assert!(raw(port, root("")).await.starts_with("HTTP/1.1 403"));
        assert!(raw(port, root("?t=nope")).await.starts_with("HTTP/1.1 403"));
        let ok = raw(port, root("?t=tok123")).await;
        assert!(ok.starts_with("HTTP/1.1 200") || ok.starts_with("HTTP/1.1 404"), "{ok}");
    }

    #[tokio::test]
    async fn rotas_estaticas_e_inexistentes() {
        let port = start().await;
        let get = |p: &str| format!("GET {p} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        assert!(raw(port, get("/nao/existe.js")).await.starts_with("HTTP/1.1 404"));
        assert!(raw(port, get("/../Cargo.toml")).await.starts_with("HTTP/1.1 404"));
        assert!(raw(port, get("/package.json")).await.starts_with("HTTP/1.1 404"));
        assert!(raw(port, get("/tests/run.mjs")).await.starts_with("HTTP/1.1 404"));
        let del = format!("DELETE /x HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        assert!(raw(port, del).await.starts_with("HTTP/1.1 405"));
    }

    #[tokio::test]
    async fn corpo_grande_e_keepalive() {
        let port = start().await;
        let big = format!("POST /api/x HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nX-Studio-Token: tok123\r\nContent-Length: {}\r\n\r\n", MAX_BODY + 1);
        assert!(raw(port, big).await.starts_with("HTTP/1.1 413"));
        let chunked = format!("POST /api/x HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n");
        assert!(raw(port, chunked).await.starts_with("HTTP/1.1 501"));
        // duas requisicoes na mesma conexao
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let one = format!("POST /api/a HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Studio-Token: tok123\r\nContent-Length: 3\r\n\r\nabc");
        s.write_all(format!("{one}{one}").as_bytes()).await.unwrap();
        let mut got = String::new();
        let mut tmp = [0u8; 4096];
        while got.matches("HTTP/1.1 200").count() < 2 {
            let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut tmp)).await.unwrap().unwrap();
            assert!(n > 0);
            got.push_str(&String::from_utf8_lossy(&tmp[..n]));
        }
        assert!(got.contains("\"len\":3"));
    }
}
