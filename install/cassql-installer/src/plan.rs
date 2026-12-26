//! Plano de instalação: valida entradas, grava arquivos de serviço e configura a senha do `sa`.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use cassql_auth::{AuthManager, PasswordPolicy};
use cassql_platform::{
    generate_systemd_unit_in, generate_windows_service_spec, launchd_install_helper, PlatformInfo,
};

/// Sistema operacional alvo da instalação.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum TargetOs {
    Windows,
    Macos,
    Linux,
}

impl TargetOs {
    pub fn current() -> Self {
        match std::env::consts::OS {
            "windows" => TargetOs::Windows,
            "macos" => TargetOs::Macos,
            _ => TargetOs::Linux,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            TargetOs::Windows => "windows",
            TargetOs::Macos => "macos",
            TargetOs::Linux => "linux",
        }
    }
}

/// Entradas coletadas pela CLI ou pela interface gráfica.
#[derive(Debug, Clone)]
pub struct InstallRequest {
    pub target: TargetOs,
    pub binary: PathBuf,
    pub data_dir: PathBuf,
    pub log_dir: PathBuf,
    pub port: u16,
    pub listen_addr: String,
    pub sa_password: String,
    pub system_wide: bool,
    /// `true` grava os arquivos de serviço e aplica a senha; `false` apenas simula.
    pub apply: bool,
    pub output_dir: PathBuf,
}

/// Resultado da instalação: arquivos gerados e comandos a executar com privilégio.
#[derive(Debug, Clone)]
pub struct InstallPlan {
    pub service_name: String,
    pub written_files: Vec<PathBuf>,
    pub install_commands: Vec<String>,
    pub uninstall_commands: Vec<String>,
    pub sa_password_applied: bool,
    pub notes: Vec<String>,
}

/// Política mínima para a senha do `sa` neste instalador: 12 caracteres e as 4 classes.
pub fn sa_password_policy() -> PasswordPolicy {
    PasswordPolicy {
        enforce_policy: true,
        min_length: 12,
        require_uppercase: true,
        require_lowercase: true,
        require_digit: true,
        require_symbol: true,
        ..PasswordPolicy::default()
    }
}

pub fn validate_sa_password(password: &str) -> Result<()> {
    if password.is_empty() {
        bail!("a senha do login `sa` não pode ser vazia");
    }
    sa_password_policy()
        .validate(password)
        .map_err(|e| anyhow!("{}", e))
}

/// Diretórios padrão do SO alvo (reusa `cassql-platform`).
pub fn default_paths(target: TargetOs, system_wide: bool) -> cassql_platform::DefaultPaths {
    let home = std::env::var_os(if target == TargetOs::Windows {
        "USERPROFILE"
    } else {
        "HOME"
    })
    .map(PathBuf::from);
    PlatformInfo::default_paths_for_os(target.as_str(), home.as_deref(), system_wide)
}

/// Executa (ou simula) a instalação.
pub fn run(req: &InstallRequest) -> Result<InstallPlan> {
    validate_sa_password(&req.sa_password)?;
    if req.port == 0 {
        bail!("porta TCP inválida: 0");
    }
    if req.apply && !req.binary.is_file() {
        bail!(
            "binário do servidor não encontrado em '{}'",
            req.binary.display()
        );
    }

    // Gerenciadores de serviço (SCM/systemd/launchd) não herdam o diretório atual: tudo absoluto.
    let req = &absolutize(req)?;
    if req.apply {
        cassql_core::version::refuse_newer_format(&req.data_dir)?;
    }

    let mut written_files = Vec::new();
    let mut notes = Vec::new();

    let (service_name, install_commands, uninstall_commands) = match req.target {
        TargetOs::Linux => {
            let spec = generate_systemd_unit_in(
                &req.binary,
                &req.data_dir,
                &req.log_dir,
                req.port,
                Some(&req.output_dir),
            );
            if req.apply {
                let dest = req.output_dir.join(&spec.service_name);
                write_file(&dest, &spec.unit_content)?;
                written_files.push(dest);
                let env = req.output_dir.join("cassql.env");
                write_file(&env, &env_file_contents(req))?;
                written_files.push(env);
            }
            notes.push(
                "`cassql.env` contém a senha do `sa` e é instalado com permissão 0600.".to_string(),
            );
            (
                spec.service_name,
                spec.install_commands,
                spec.uninstall_commands,
            )
        }
        TargetOs::Macos => {
            let sudo = if req.system_wide { "sudo " } else { "" };
            let mut cmds = Vec::new();
            let binary = macos_service_binary(&req.binary, req.system_wide)?;
            if binary != req.binary {
                cmds.push(format!(
                    "{sudo}mkdir -p {}",
                    shell_path(binary.parent().unwrap())
                ));
                cmds.push(format!(
                    "{sudo}install -m 0755 {} {}",
                    shell_path(&req.binary),
                    shell_path(&binary)
                ));
            }
            let plan = launchd_install_helper(
                &binary,
                &req.data_dir,
                &req.log_dir,
                req.port,
                req.system_wide,
            );
            if req.apply {
                let dest = req.output_dir.join("com.cassql.server.plist");
                plan.write_to(&dest)?;
                written_files.push(dest);
            }
            let source = req.output_dir.join("com.cassql.server.plist");
            if source != plan.plist_path {
                cmds.push(format!(
                    "{sudo}mkdir -p {}",
                    shell_path(plan.plist_path.parent().unwrap())
                ));
                cmds.push(format!(
                    "{sudo}cp {} {}",
                    shell_path(&source),
                    shell_path(&plan.plist_path)
                ));
            }
            cmds.extend(plan.install_commands);
            (plan.label, cmds, plan.uninstall_commands)
        }
        TargetOs::Windows => {
            let spec =
                generate_windows_service_spec(&req.binary, &req.data_dir, &req.log_dir, req.port);
            if req.apply {
                let dest = req.output_dir.join("cassql-service.xml");
                // reconfigurar não desliga a opção que o serviço já tinha
                let local_ips = std::fs::read_to_string(&dest).is_ok_and(|old| old.contains(" --listen-local-ips"));
                write_file(&dest, &spec.xml_config.replace("</arguments>", if local_ips { " --listen-local-ips</arguments>" } else { "</arguments>" }))?;
                written_files.push(dest);
            }
            notes.push(spec.notes.clone());
            if req.target == TargetOs::current() {
                // Quem grava na pasta troca o executável (ou planta uma DLL) e o serviço o roda como LocalSystem.
                let folder = req.binary.parent().filter(|dir| cassql_core::private_fs::open_to_users(dir, true));
                if folder.is_some() || cassql_core::private_fs::open_to_users(&req.binary, true) {
                    notes.push(format!(
                        "ATENÇÃO: usuários comuns podem alterar '{}'. Mova o casSQL para Program Files ou restrinja a pasta \
                         antes de registrar o serviço, que roda como LocalSystem.",
                        req.binary.display()
                    ));
                }
            }
            (
                spec.service_name,
                vec![
                    spec.sc_create_command.clone(),
                    spec.sc_description_command.clone(),
                    spec.sc_failure_command.clone(),
                    spec.sc_start_command.clone(),
                ],
                vec![spec.sc_stop_command.clone(), spec.sc_delete_command.clone()],
            )
        }
    };

    let mut sa_password_applied = false;
    if req.apply {
        let cfg = req.output_dir.join("config.json");
        write_file(&cfg, &server_config_json(req)?)?;
        written_files.push(cfg);
        apply_sa_password(&req.data_dir, &req.sa_password)?;
        sa_password_applied = true;
    }

    Ok(InstallPlan {
        service_name,
        written_files,
        install_commands,
        uninstall_commands,
        sa_password_applied,
        notes,
    })
}

fn shell_path(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

fn macos_service_binary(source: &Path, system_wide: bool) -> Result<PathBuf> {
    if !source.starts_with("/Volumes")
        && !source.ends_with("casSQL Setup.app/Contents/Resources/cassql")
        && !source.starts_with("/tmp")
        && !source.starts_with("/private/tmp")
    {
        return Ok(source.to_path_buf());
    }
    if system_wide {
        return Ok(PathBuf::from("/Library/Application Support/casSQL/bin/cassql"));
    }
    let home = std::env::var_os("HOME").context("HOME ausente para o LaunchAgent")?;
    let home = PathBuf::from(home);
    if !home.is_absolute() {
        bail!("HOME precisa ser absoluto para o LaunchAgent");
    }
    Ok(home.join("Library/Application Support/casSQL/bin/cassql"))
}

/// Torna binário e diretórios absolutos. Só o alvo nativo é resolvido contra o diretório atual;
/// um caminho de outro SO (gerar config do Linux no Windows, por exemplo) é mantido como veio.
fn absolutize(req: &InstallRequest) -> Result<InstallRequest> {
    if req.target != TargetOs::current() {
        return Ok(req.clone());
    }
    let cwd = std::env::current_dir().context("não foi possível ler o diretório atual")?;
    let abs = |p: &Path| -> PathBuf {
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd.join(p)
        }
    };
    Ok(InstallRequest {
        binary: std::fs::canonicalize(&req.binary)
            .map(strip_verbatim_prefix)
            .unwrap_or_else(|_| abs(&req.binary)),
        data_dir: abs(&req.data_dir),
        log_dir: abs(&req.log_dir),
        output_dir: abs(&req.output_dir),
        ..req.clone()
    })
}

/// Remove o prefixo verbatim `\\?\` que `canonicalize` adiciona no Windows e que o SCM,
/// o WinSW e os arquivos de configuração não aceitam.
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(stripped) if !stripped.starts_with("UNC\\") => PathBuf::from(stripped),
        _ => path,
    }
}

/// Grava (ou regrava) a senha do `sa` no `security.json` do diretório de dados.
fn apply_sa_password(data_dir: &Path, password: &str) -> Result<()> {
    cassql_core::private_fs::create_private_dir(data_dir)
        .with_context(|| format!("não foi possível criar '{}'", data_dir.display()))?;
    let auth = AuthManager::open_with_sa_password(data_dir, Some(password))
        .map_err(|e| anyhow!("falha ao abrir o armazenamento de segurança: {}", e))?;
    auth.alter_login_password("sa", password)
        .map_err(|e| anyhow!("falha ao definir a senha do `sa`: {}", e))?;
    Ok(())
}

fn server_config_json(req: &InstallRequest) -> Result<String> {
    Ok(serde_json::to_string_pretty(&serde_json::json!({
        "data_dir": req.data_dir,
        "log_dir": req.log_dir,
        "listen_addr": req.listen_addr,
        "port": req.port,
        "max_connections": 100,
        "buffer_pool_pages": 1024,
        "page_size": 8192
    }))?)
}

fn env_file_contents(req: &InstallRequest) -> String {
    format!(
        "# Ambiente do serviço casSQL (permissão 0600 — contém segredo)\nCASSQL_SA_PASSWORD={}\nRUST_LOG=info\n",
        req.sa_password
    )
}

fn write_file(path: &Path, contents: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("não foi possível criar '{}'", parent.display()))?;
    }
    std::fs::write(path, contents)
        .with_context(|| format!("não foi possível gravar '{}'", path.display()))?;
    #[cfg(unix)]
    if path.extension().is_some_and(|e| e == "env") {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(dir: &Path, target: TargetOs) -> InstallRequest {
        InstallRequest {
            target,
            binary: dir.join("cassql"),
            data_dir: dir.join("data"),
            log_dir: dir.join("logs"),
            port: 1433,
            listen_addr: "127.0.0.1".to_string(),
            sa_password: "SenhaForte!2026".to_string(),
            system_wide: false,
            apply: true,
            output_dir: dir.join("out"),
        }
    }

    #[test]
    fn senha_fraca_e_rejeitada() {
        assert!(validate_sa_password("").is_err());
        assert!(validate_sa_password("curta1!A").is_err(), "< 12 chars");
        assert!(validate_sa_password("semsimbolo123A").is_err());
        assert!(validate_sa_password("SemDigito!!!!").is_err());
        assert!(validate_sa_password("SenhaForte!2026").is_ok());
    }

    #[test]
    fn instala_grava_arquivos_e_senha_para_os_tres_sos() {
        for (i, target) in [TargetOs::Linux, TargetOs::Macos, TargetOs::Windows]
            .into_iter()
            .enumerate()
        {
            let dir =
                std::env::temp_dir().join(format!("cassql_installer_{}_{}", std::process::id(), i));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("cassql"), b"fake binary").unwrap();

            let r = req(&dir, target);
            let plan = run(&r).unwrap();

            assert!(plan.sa_password_applied);
            assert!(!plan.install_commands.is_empty());
            assert!(!plan.uninstall_commands.is_empty());
            for f in &plan.written_files {
                assert!(f.is_file(), "arquivo não gravado: {}", f.display());
            }
            assert!(r.data_dir.join("security.json").is_file());

            // A senha gravada autentica; a antiga não.
            let auth = AuthManager::open(&r.data_dir).unwrap();
            assert!(!auth.is_using_default_sa_password());

            // Binário ausente aborta antes de qualquer gravação.
            let mut bad = req(&dir, target);
            bad.binary = dir.join("inexistente");
            assert!(run(&bad).is_err());

            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn reconfigurar_mantem_listen_local_ips() {
        let dir = std::env::temp_dir().join(format!("cassql_installer_local_ips_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cassql"), b"fake binary").unwrap();
        let mut r = req(&dir, TargetOs::Windows);
        let xml = r.output_dir.join("cassql-service.xml");
        run(&r).unwrap();
        let old = std::fs::read_to_string(&xml).unwrap();
        assert!(!old.contains("--listen-local-ips"));
        std::fs::write(&xml, old.replace("</arguments>", " --listen-local-ips</arguments>")).unwrap();
        r.port = 1444;
        for _ in 0..2 {
            run(&r).unwrap();
            let new = std::fs::read_to_string(&xml).unwrap();
            assert!(new.contains(" --port 1444 --listen-local-ips</arguments>"), "{new}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Pasta marcada por versão mais nova: recusa antes de gravar a senha, a configuração ou os arquivos do serviço.
    #[test]
    fn pasta_de_versao_mais_nova_nao_recebe_nada() {
        for (i, target) in [TargetOs::Linux, TargetOs::Macos, TargetOs::Windows].into_iter().enumerate() {
            let dir = std::env::temp_dir().join(format!("cassql_installer_nova_{}_{}", std::process::id(), i));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("data")).unwrap();
            std::fs::write(dir.join("cassql"), b"fake binary").unwrap();
            std::fs::write(dir.join("data").join("catalog.json"), b"\xFF{}").unwrap();

            let error = run(&req(&dir, target)).unwrap_err().to_string();
            assert!(error.contains("versão mais nova do casSQL"), "{error}");
            // O instalador do Windows recusa antes de chamar este e repete o texto.
            let inno = include_str!("../../packaging/windows/cassql.iss.template");
            let text = error.split_once(": ").unwrap().1;
            for sentence in text.split_inclusive(". ") {
                assert!(inno.contains(sentence.trim()), "{sentence}");
            }
            let names = |d: &Path| -> Vec<_> { std::fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name()).collect() };
            assert_eq!(names(&dir.join("data")), ["catalog.json"]);
            assert_eq!(std::fs::read(dir.join("data").join("catalog.json")).unwrap(), b"\xFF{}");
            assert_eq!(names(&dir).len(), 2, "só o binário e a pasta de dados");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn caminhos_relativos_viram_absolutos_sem_prefixo_verbatim() {
        let dir = std::env::temp_dir().join(format!("cassql_abs_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cassql"), b"fake binary").unwrap();

        let mut r = req(&dir, TargetOs::current());
        r.data_dir = PathBuf::from("rel-data");
        r.log_dir = PathBuf::from("rel-logs");
        r.output_dir = dir.join("out");
        r.apply = false;

        let abs = absolutize(&r).unwrap();
        for p in [&abs.binary, &abs.data_dir, &abs.log_dir, &abs.output_dir] {
            assert!(p.is_absolute(), "não absoluto: {}", p.display());
            assert!(
                !p.to_string_lossy().starts_with(r"\\?\"),
                "prefixo verbatim vazou: {}",
                p.display()
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn servico_linux_usa_diretorio_de_saida() {
        let mut r = req(&std::env::current_dir().unwrap(), TargetOs::Linux);
        r.apply = false;
        r.output_dir = r.output_dir.join("casSQL Setup.app");
        let cmds = run(&r).unwrap().install_commands.join("\n");
        for file in ["cassql.service", "cassql.env"] {
            assert!(cmds.contains(&shell_path(&r.output_dir.join(file))));
        }
        assert!(cmds.find("mkdir -p").unwrap() < cmds.find("install -m 0600").unwrap());
        r.output_dir = PathBuf::from("/etc/cassql");
        assert!(!run(&r).unwrap().install_commands.iter().any(|c| c.contains("install -m 0600")));
    }

    #[test]
    fn servico_macos_instala_binario_antes_do_launchd() {
        let mut r = req(Path::new("/Volumes"), TargetOs::Macos);
        r.apply = false;
        r.system_wide = true;
        r.binary = PathBuf::from("/Volumes/casSQL Setup.app/Contents/Resources/cassql");
        let binary = macos_service_binary(&r.binary, true).unwrap();
        assert_eq!(binary, Path::new("/Library/Application Support/casSQL/bin/cassql"));
        let cmds = run(&r).unwrap().install_commands.join("\n");
        let copy = format!("sudo install -m 0755 {} {}", shell_path(&r.binary), shell_path(&binary));
        assert!(cmds.find(&copy).unwrap() < cmds.find("launchctl bootstrap").unwrap());
        let pkg = Path::new("/usr/local/bin/cassql");
        assert_eq!(macos_service_binary(pkg, true).unwrap(), pkg);
    }

    #[test]
    fn caminhos_padrao_cobrem_os_tres_sos() {
        assert!(default_paths(TargetOs::Windows, true)
            .data_dir
            .to_string_lossy()
            .contains("casSQL"));
        assert_eq!(
            default_paths(TargetOs::Linux, true).data_dir,
            PathBuf::from("/var/lib/cassql")
        );
        assert!(default_paths(TargetOs::Macos, true)
            .log_dir
            .to_string_lossy()
            .contains("Logs"));
    }
}
