// Embute casStudio/ui (exceto tests/ e package.json) no binario: gera $OUT_DIR/assets.rs.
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
    let mut files = Vec::new();
    walk(&ui, &ui, &mut files);
    let mut src = String::from("pub static ASSETS: &[(&str, &[u8])] = &[\n");
    for (rel, abs) in &files {
        // canonicalize() no Windows devolve \\?\C:\... ; include_bytes! aceita.
        let abs = abs.trim_start_matches("//?/");
        writeln!(src, "    ({:?}, include_bytes!({:?})),", rel, abs).unwrap();
    }
    src.push_str("];\n");
    let out = Path::new(&std::env::var("OUT_DIR").unwrap()).join("assets.rs");
    std::fs::write(out, src).unwrap();
}
