//! UI embutida (gerada por build.rs) ou lida do disco quando `CASSTUDIO_UI_DIR` esta definido.

include!(concat!(env!("OUT_DIR"), "/assets.rs"));

/// Normaliza o caminho da URL (`/js/app.js` -> `js/app.js`); `None` se tentar sair da pasta.
pub fn clean(path: &str) -> Option<String> {
    let p = path.trim_start_matches('/');
    let p = if p.is_empty() { "index.html" } else { p };
    if p.contains('\\') || p.contains('\0') || p.contains("//") || p.split('/').any(|s| s == ".." || s == "." || s.is_empty()) {
        return None;
    }
    if p == "package.json" || p.starts_with("tests/") {
        return None;
    }
    Some(p.to_string())
}

pub fn get(path: &str) -> Option<Vec<u8>> {
    let rel = clean(path)?;
    if let Ok(dir) = std::env::var("CASSTUDIO_UI_DIR") {
        if !dir.is_empty() {
            return std::fs::read(std::path::Path::new(&dir).join(&rel)).ok();
        }
    }
    let en: &[(&str, &[u8])] = if crate::i18n::english() { ASSETS_EN } else { &[] };
    en.iter().chain(ASSETS).find(|(p, _)| *p == rel).map(|(_, b)| b.to_vec())
}

pub fn mime(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "json" => "application/json; charset=utf-8",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_bloqueia_traversal() {
        assert_eq!(clean("/").as_deref(), Some("index.html"));
        assert_eq!(clean("/js/app.js").as_deref(), Some("js/app.js"));
        assert!(clean("/../secret").is_none());
        assert!(clean("/js/../../x").is_none());
        assert!(clean("/js\\x").is_none());
        assert!(clean("/tests/run.mjs").is_none());
        assert!(clean("/package.json").is_none());
    }

    #[test]
    fn mime_por_extensao() {
        assert!(mime("a.js").starts_with("text/javascript"));
        assert_eq!(mime("a.svg"), "image/svg+xml");
    }
}
