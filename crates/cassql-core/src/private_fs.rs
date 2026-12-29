//! Arquivos e pastas que só a conta do servidor, o SYSTEM e os administradores podem abrir.
//!
//! No Unix a criação usa `0o600`. No Windows a DACL herdada costuma dar leitura a `Usuários` (Program Files) ou escrita a
//! `Usuários autenticados` (`C:\pasta`, `D:\pasta`): esses acessos são retirados e a herança é bloqueada.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// Cria um arquivo novo para dados secretos. Ninguém mais o abre antes de a permissão ser aplicada.
pub fn create_secret(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0);
    let file = options.open(path)?;
    protect(path);
    Ok(file)
}

/// Cria a pasta e, se ela for nova ou estiver vazia, restringe o acesso. Pasta com conteúdo não é alterada: pode ser compartilhada.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    std::fs::create_dir_all(path)?;
    if path.parent().is_some() && std::fs::read_dir(path)?.next().is_none() {
        protect(path);
    }
    Ok(())
}

/// Retira o acesso de usuários comuns. Uma DACL já protegida contra herança é escolha do administrador e fica como está.
/// Volume sem ACL (FAT, alguns compartilhamentos) não impede o funcionamento: fica o aviso no log.
pub fn protect(path: &Path) {
    if let Err(error) = try_protect(path) {
        tracing::warn!(path = %path.display(), %error, "Não foi possível restringir o acesso ao arquivo ou pasta");
    }
}

/// Como `protect`, mas o chamador decide o que fazer se a proteção falhar.
pub fn try_protect(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    return windows::protect(path);
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(())
    }
}

/// Remove concessões a AppContainers da pasta e dos arquivos existentes antes de iniciar o CLR.
#[cfg(windows)]
pub fn protect_from_appcontainers(root: &Path) -> io::Result<()> {
    use std::os::windows::fs::MetadataExt;
    if root.parent().is_none() { return Err(io::ErrorKind::InvalidInput.into()); }
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "Dados ou logs do CLR contêm ponto de nova análise."));
        }
        windows::remove_appcontainers(&path)?;
        if metadata.is_dir() {
            for entry in std::fs::read_dir(path)? { pending.push(entry?.path()); }
        }
    }
    Ok(())
}

/// Usuários comuns têm acesso (`write`: acesso de escrita) pela DACL? Sempre `false` fora do Windows.
pub fn open_to_users(path: &Path, write: bool) -> bool {
    #[cfg(windows)]
    return windows::open_to_users(path, write).unwrap_or(false);
    #[cfg(not(windows))]
    {
        let _ = (path, write);
        false
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        GetNamedSecurityInfoW, SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        GetSecurityDescriptorDacl, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    };

    /// Memória devolvida pela API do Windows, liberada com `LocalFree`.
    struct Local(*mut core::ffi::c_void);
    impl Drop for Local {
        fn drop(&mut self) {
            // SAFETY: ponteiro alocado pela API com LocalAlloc (ou nulo, aceito por LocalFree) e liberado uma única vez.
            unsafe { LocalFree(self.0) };
        }
    }

    struct Ace<'a> {
        kind: &'a str,
        flags: &'a str,
        rights: &'a str,
        trustee: &'a str,
    }

    fn wide(text: &std::ffi::OsStr) -> Vec<u16> {
        text.encode_wide().chain([0]).collect()
    }

    fn read_dacl(path: &Path) -> io::Result<String> {
        let name = wide(path.as_os_str());
        let mut descriptor = Local(null_mut());
        // SAFETY: `name` termina em zero; só o descritor é pedido, e ele é liberado por `Local`.
        let status = unsafe {
            GetNamedSecurityInfoW(name.as_ptr(), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION,
                null_mut(), null_mut(), null_mut(), null_mut(), &mut descriptor.0)
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let (mut text, mut len) = (null_mut::<u16>(), 0u32);
        // SAFETY: descritor válido obtido acima; a API aloca `text` com `len` unidades UTF-16.
        if unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(descriptor.0, SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION, &mut text, &mut len)
        } == 0 {
            return Err(io::Error::last_os_error());
        }
        let _owned = Local(text.cast());
        // SAFETY: `text` tem `len` unidades inicializadas e vive até o fim da função.
        let units = unsafe { std::slice::from_raw_parts(text, len as usize) };
        Ok(String::from_utf16_lossy(units).trim_end_matches('\0').to_string())
    }

    fn write_dacl(path: &Path, sddl: &str) -> io::Result<()> {
        let (name, sddl) = (wide(path.as_os_str()), wide(sddl.as_ref()));
        let mut descriptor = Local(null_mut());
        // SAFETY: `sddl` termina em zero; o descritor alocado é liberado por `Local`.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut descriptor.0, null_mut())
        } == 0 {
            return Err(io::Error::last_os_error());
        }
        let (mut present, mut defaulted, mut dacl) = (0, 0, null_mut());
        // SAFETY: descritor válido; `dacl` aponta para dentro dele e só é usado enquanto ele vive.
        let status = unsafe {
            if GetSecurityDescriptorDacl(descriptor.0, &mut present, &mut dacl, &mut defaulted) == 0 {
                return Err(io::Error::last_os_error());
            }
            // DACL nula daria acesso a todos.
            if present == 0 || dacl.is_null() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            SetNamedSecurityInfoW(name.as_ptr(), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                null_mut(), null_mut(), dacl, null())
        };
        if status == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(status as i32)) }
    }

    /// `D:<flags>(tipo;flags;direitos;;;conta)...` -> (protegida contra herança, entradas).
    fn parse(sddl: &str) -> io::Result<(bool, Vec<Ace<'_>>)> {
        let invalid = || io::Error::new(io::ErrorKind::Unsupported, "DACL com entradas não reconhecidas");
        let body = sddl.strip_prefix("D:").ok_or_else(invalid)?;
        let (flags, aces) = body.split_at(body.find('(').unwrap_or(body.len()));
        let mut parsed = Vec::new();
        for ace in aces.split('(').skip(1) {
            let fields: Vec<_> = ace.strip_suffix(')').ok_or_else(invalid)?.split(';').collect();
            let [kind @ ("A" | "D"), flags, rights, "", "", trustee] = fields[..] else { return Err(invalid()) };
            parsed.push(Ace { kind, flags, rights, trustee });
        }
        Ok((flags.contains('P'), parsed))
    }

    /// Todos, usuários autenticados, Usuários, interativos, rede, convidados, anônimos e usuários/convidados do domínio.
    fn broad(trustee: &str) -> bool {
        matches!(trustee, "WD" | "AU" | "BU" | "IU" | "NU" | "BG" | "AN" | "DU" | "DG" | "LG")
            || (trustee.starts_with("S-1-5-21-") && (trustee.ends_with("-513") || trustee.ends_with("-514")))
    }

    fn writes(rights: &str) -> bool {
        if let Some(hex) = rights.strip_prefix("0x") {
            // WRITE_DATA, APPEND_DATA, DELETE_CHILD, DELETE, WRITE_DAC, WRITE_OWNER, GENERIC_ALL e GENERIC_WRITE.
            return u32::from_str_radix(hex, 16).map_or(true, |mask| mask & 0x500D_0046 != 0);
        }
        rights.as_bytes().chunks(2).any(|right| matches!(right, b"FA" | b"FW" | b"GA" | b"GW" | b"DC" | b"LC" | b"DT" | b"SD" | b"WD" | b"WO"))
    }

    fn inheritable(flags: &str) -> String {
        flags.as_bytes().chunks(2).filter(|flag| *flag != b"ID").map(|flag| String::from_utf8_lossy(flag)).collect()
    }

    fn appcontainer_grant(ace: &Ace<'_>) -> bool {
        ace.kind == "A" && matches!(ace.trustee, "AC" | "S-1-15-2-1" | "S-1-15-2-2")
    }

    pub fn remove_appcontainers(path: &Path) -> io::Result<()> {
        let dacl = read_dacl(path)?;
        let (_, aces) = parse(&dacl)?;
        remove_appcontainer_grants(path, &aces)
    }

    fn remove_appcontainer_grants(path: &Path, aces: &[Ace<'_>]) -> io::Result<()> {
        if !aces.iter().any(appcontainer_grant) { return Ok(()); }
        let mut sddl = String::from("D:P");
        for ace in aces.iter().filter(|ace| !appcontainer_grant(ace)) {
            sddl += &format!("({};{};{};;;{})", ace.kind, inheritable(ace.flags), ace.rights, ace.trustee);
        }
        write_dacl(path, &sddl)
    }

    pub fn protect(path: &Path) -> io::Result<()> {
        let current = read_dacl(path)?;
        let (protected, aces) = parse(&current)?;
        if protected { return remove_appcontainer_grants(path, &aces); }
        let mut sddl = String::from("D:P");
        for ace in aces.iter().filter(|ace| !appcontainer_grant(ace) && (ace.kind == "D" || !(broad(ace.trustee) || matches!(ace.trustee, "SY" | "BA" | "OW")))) {
            sddl += &format!("({};{};{};;;{})", ace.kind, inheritable(ace.flags), ace.rights, ace.trustee);
        }
        let flags = if path.is_dir() { "OICI" } else { "" };
        for trustee in ["SY", "BA", "OW"] {
            sddl += &format!("(A;{flags};FA;;;{trustee})");
        }
        write_dacl(path, &sddl)
    }

    pub fn open_to_users(path: &Path, write: bool) -> io::Result<bool> {
        let current = read_dacl(path)?;
        let (_, aces) = parse(&current)?;
        Ok(aces.iter().any(|ace| ace.kind == "A" && broad(ace.trustee) && (!write || writes(ace.rights))))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn temp(name: &str) -> std::path::PathBuf {
            let dir = std::env::temp_dir().join(format!("cassql_private_fs_{name}_{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        #[test]
        fn retira_usuarios_comuns_e_preserva_escolha_do_administrador() {
            let root = temp("dacl");
            // Mesma herança de `C:\pasta`: usuários autenticados alteram, Usuários leem; e uma conta de serviço com acesso próprio.
            write_dacl(&root, "D:P(A;OICI;0x1301bf;;;AU)(A;OICI;0x1200a9;;;BU)(A;OICI;FA;;;NS)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;OW)").unwrap();
            assert!(super::super::open_to_users(&root, true));

            let data = root.join("data");
            super::super::create_private_dir(&data).unwrap();
            assert!(!super::super::open_to_users(&data, false), "{}", read_dacl(&data).unwrap());
            std::fs::write(data.join("filho"), b"x").unwrap();
            assert!(!super::super::open_to_users(&data.join("filho"), false), "a pasta protege os arquivos novos");

            let secret = root.join("segredo");
            let mut file = super::super::create_secret(&secret).unwrap();
            assert!(File::open(&secret).is_err(), "sem compartilhamento durante a gravação");
            io::Write::write_all(&mut file, b"hash").unwrap();
            drop(file);
            assert_eq!(std::fs::read(&secret).unwrap(), b"hash");
            let sddl = read_dacl(&secret).unwrap();
            assert!(!super::super::open_to_users(&secret, false) && sddl.contains(";;;NS)"), "{sddl}");

            // Pasta existente com conteúdo e DACL já protegida não mudam.
            let shared = root.join("compartilhada");
            std::fs::create_dir(&shared).unwrap();
            std::fs::write(shared.join("alheio"), b"x").unwrap();
            super::super::create_private_dir(&shared).unwrap();
            assert!(super::super::open_to_users(&shared, true));
            let before = read_dacl(&root).unwrap();
            super::super::protect(&root);
            assert_eq!(read_dacl(&root).unwrap(), before);
            std::fs::remove_dir_all(&root).unwrap();
        }
    }
}
