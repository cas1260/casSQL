//! Troca de arquivo já gravado e sincronizado. No Windows, antivírus e backup
//! seguram o destino sem compartilhar a remoção (erros 5 e 32) por pouco tempo.

use std::io;
use std::path::Path;

/// Substitui `dst` por `src`.
pub fn replace_file(src: &Path, dst: &Path) -> io::Result<()> {
    retry(|| std::fs::rename(src, dst))
}

/// Como `replace_file`, e a troca já está no disco quando volta (no Windows).
#[cfg(windows)]
pub fn replace_file_durable(src: &Path, dst: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(src: *const u16, dst: *const u16, flags: u32) -> i32;
    }
    const REPLACE_EXISTING: u32 = 1;
    const WRITE_THROUGH: u32 = 8;
    let wide = |path: &Path| path.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let (src, dst) = (wide(src), wide(dst));
    retry(|| {
        // SAFETY: os buffers UTF-16 terminados em zero vivem durante a chamada síncrona.
        if unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), REPLACE_EXISTING | WRITE_THROUGH) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })
}

#[cfg(not(windows))]
pub fn replace_file_durable(src: &Path, dst: &Path) -> io::Result<()> {
    replace_file(src, dst)
}

/// Repete a troca com as pausas de `cassql_cluster::disk::replace_file`: 5, 10, 20, 40 e 80 ms.
///
/// No Raft (`det::is_active`) não espera: a aplicação do log tem de dar o mesmo
/// resultado em todo nó, e a pausa dependeria da máquina.
fn retry(mut swap: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    let mut delays = [5, 10, 20, 40, 80].into_iter();
    loop {
        let error = match swap() {
            Err(error) if cfg!(windows) && !crate::det::is_active() && matches!(error.raw_os_error(), Some(5 | 32)) => error,
            done => return done,
        };
        let Some(delay) = delays.next() else { return Err(error) };
        std::thread::sleep(std::time::Duration::from_millis(delay));
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("cassql_replace_{name}_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn troca_direta() {
        let dir = temp("ok");
        let src = dir.join("novo");
        let dst = dir.join("velho");
        std::fs::write(&dst, b"antes").unwrap();
        std::fs::write(&src, b"depois").unwrap();
        replace_file(&src, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"depois");
        assert!(!src.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Quem lê deixando apagar, como a cópia de um backup, não impede a troca; e o caminho pode passar de 260 caracteres.
    #[cfg(windows)]
    #[test]
    fn leitor_que_deixa_apagar_e_caminho_longo_nao_impedem() {
        let base = temp("leitor");
        let longa = (0..6).fold(base.clone(), |dir, _| dir.join("p".repeat(50)));
        std::fs::create_dir_all(&longa).unwrap();
        for dir in [&base, &longa] {
            let (src, dst) = (dir.join("novo"), dir.join("alvo"));
            std::fs::write(&dst, b"original").unwrap();
            std::fs::write(&src, b"novo").unwrap();
            let leitor = std::fs::File::open(&dst).unwrap();
            replace_file(&src, &dst).unwrap();
            drop(leitor);
            assert_eq!(std::fs::read(&dst).unwrap(), b"novo");
        }
        let _ = std::fs::remove_dir_all(base);
    }

    /// Preso o tempo todo, devolve o erro e o destino fica como estava.
    #[cfg(windows)]
    #[test]
    fn preso_sempre_falha_sem_trocar_o_destino() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = temp("preso");
        let dst = dir.join("alvo");
        let src = dir.join("novo");
        std::fs::write(&dst, b"original").unwrap();
        std::fs::write(&src, b"novo").unwrap();
        // FILE_SHARE_READ: o outro processo lê, mas não deixa remover nem substituir.
        let sempre = std::fs::OpenOptions::new().read(true).share_mode(1).open(&dst).unwrap();
        let err = replace_file(&src, &dst).unwrap_err();
        assert!(matches!(err.raw_os_error(), Some(5 | 32)), "{err}");
        assert_eq!(std::fs::read(&dst).unwrap(), b"original");
        drop(sempre);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn processo_auxiliar_segura_destino() {
        use std::os::windows::fs::OpenOptionsExt;
        let Ok(path) = std::env::var("CASSQL_REPLACE_LOCK_PATH") else { return };
        let ready = std::env::var("CASSQL_REPLACE_LOCK_READY").unwrap();
        let go = std::env::var("CASSQL_REPLACE_LOCK_GO").unwrap();
        let _lock = std::fs::OpenOptions::new().read(true).share_mode(1).open(path).unwrap();
        std::fs::write(ready, []).unwrap();
        while !Path::new(&go).exists() {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        std::thread::sleep(std::time::Duration::from_millis(60));
    }

    #[cfg(windows)]
    #[test]
    fn preso_curto_em_outro_processo_passa() {
        let dir = temp("curto");
        let (src, dst, ready, go) = (dir.join("novo"), dir.join("alvo"), dir.join("ready"), dir.join("go"));
        std::fs::write(&dst, b"original").unwrap();
        std::fs::write(&src, b"novo").unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "replace::tests::processo_auxiliar_segura_destino"])
            .env("CASSQL_REPLACE_LOCK_PATH", &dst)
            .env("CASSQL_REPLACE_LOCK_READY", &ready)
            .env("CASSQL_REPLACE_LOCK_GO", &go)
            .spawn().unwrap();
        while !ready.exists() {
            assert!(child.try_wait().unwrap().is_none(), "processo auxiliar terminou antes de prender o arquivo");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        std::fs::write(&go, []).unwrap();
        let start = std::time::Instant::now();
        replace_file(&src, &dst).unwrap();
        assert!(start.elapsed() >= std::time::Duration::from_millis(20));
        assert_eq!(std::fs::read(&dst).unwrap(), b"novo");
        assert!(child.wait().unwrap().success());
        let _ = std::fs::remove_dir_all(dir);
    }
}
