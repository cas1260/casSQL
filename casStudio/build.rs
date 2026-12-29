// Embute casStudio/ui (exceto tests/ e package.json) no binario: gera $OUT_DIR/assets.rs.
#[path = "i18n_build.rs"]
mod i18n_build;

use std::fmt::Write;
use std::path::Path;

fn walk(dir: &Path, base: &Path, out: &mut Vec<(String, String)>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let p = e.path();
        let rel = p.strip_prefix(base).unwrap().to_string_lossy().replace('\\', "/");
        if p.is_dir() {
            if rel == "tests" || rel == "node_modules" {
                continue;
            }
            walk(&p, base, out);
        } else if rel != "package.json" {
            out.push((rel, p.canonicalize().unwrap_or(p).to_string_lossy().replace('\\', "/")));
        }
    }
}

fn main() {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let ui = Path::new(&manifest).join("ui");
    println!("cargo:rerun-if-changed=ui");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=i18n_build.rs");
    println!("cargo:rerun-if-changed=en.tsv");
    let mut files = Vec::new();
    walk(&ui, &ui, &mut files);
    let mut src = String::from("pub static ASSETS: &[(&str, &[u8])] = &[\n");
    for (rel, abs) in &files {
        // canonicalize() no Windows devolve \\?\C:\... ; include_bytes! aceita.
        let abs = abs.trim_start_matches("//?/");
        writeln!(src, "    ({:?}, include_bytes!({:?})),", rel, abs).unwrap();
    }
    src.push_str("];\n");

    // Interface em inglês: só os arquivos com texto; os demais são os mesmos.
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let dict = i18n_build::dict(&std::fs::read_to_string(Path::new(&manifest).join("en.tsv")).unwrap());
    src.push_str("pub static ASSETS_EN: &[(&str, &[u8])] = &[\n");
    for (rel, abs) in files.iter().filter(|(rel, _)| rel.ends_with(".js") || rel == "index.html") {
        let text = std::fs::read_to_string(abs).unwrap();
        let text = if rel == "index.html" {
            text.replace("lang=\"pt-BR\"", "lang=\"en\"").replace("O cas Management Studio precisa de JavaScript.", "cas Management Studio requires JavaScript.")
        } else {
            i18n_build::translate(&text, &dict)
        };
        let file = out.join("en").join(rel);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, text).unwrap();
        writeln!(src, "    ({:?}, include_bytes!({:?})),", rel, file.to_string_lossy()).unwrap();
    }
    src.push_str("];\n");
    std::fs::write(out.join("assets.rs"), src).unwrap();
}
