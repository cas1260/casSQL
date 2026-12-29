//! Instalador do casSQL: registra o serviço nativo (Windows / macOS / Linux) e configura
//! a senha do login `sa`. Dois modos: `gui` (interface no navegador) e `install` (linha de comando).

mod gui;
mod i18n;
mod plan;

use std::io::{IsTerminal, Write};
use std::path::PathBuf;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

use plan::{InstallRequest, TargetOs};

#[derive(Parser)]
#[command(
    name = "cassql-installer",
    version,
    about = "Instalador do serviço casSQL (Windows/macOS/Linux) e configuração da senha do `sa`"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Abre a interface gráfica do instalador no navegador (padrão quando não há terminal).
    Gui {
        /// Não abrir o navegador automaticamente; apenas imprimir a URL.
        #[arg(long)]
        no_open: bool,
    },
    /// Instala o serviço pela linha de comando.
    Install {
        /// Sistema operacional alvo (padrão: o atual).
        #[arg(long, value_enum)]
        os: Option<TargetOs>,
        /// Caminho do binário `cassql`.
        #[arg(long)]
        binary: Option<PathBuf>,
        /// Diretório de dados.
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Diretório de logs.
        #[arg(long)]
        log_dir: Option<PathBuf>,
        /// Destino dos arquivos de serviço gerados.
        #[arg(long)]
        output_dir: Option<PathBuf>,
        /// Porta TCP do listener MS-TDS.
        #[arg(long, default_value_t = 1433)]
        port: u16,
        /// Endereço de escuta.
        #[arg(long, default_value = "127.0.0.1")]
        listen: String,
        /// Senha do login `sa`. Omitida: lida de CASSQL_SA_PASSWORD ou solicitada no terminal.
        #[arg(long)]
        sa_password: Option<String>,
        /// Gerar uma senha forte aleatória para o `sa` e exibi-la ao final.
        #[arg(long, conflicts_with = "sa_password")]
        generate_password: bool,
        /// Serviço do sistema em vez de serviço do usuário (LaunchDaemon no macOS).
        #[arg(long)]
        system_wide: bool,
        /// Apenas mostrar o que seria feito, sem gravar arquivos nem alterar a senha.
        #[arg(long)]
        dry_run: bool,
        /// Saída em JSON em vez de texto.
        #[arg(long)]
        json: bool,
    },
    /// Mostra os comandos de desinstalação do serviço para o SO alvo.
    Uninstall {
        #[arg(long, value_enum)]
        os: Option<TargetOs>,
        #[arg(long)]
        output_dir: Option<PathBuf>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::Gui { no_open }) => gui::serve(!no_open),
        Some(Command::Install {
            os,
            binary,
            data_dir,
            log_dir,
            output_dir,
            port,
            listen,
            sa_password,
            generate_password,
            system_wide,
            dry_run,
            json,
        }) => {
            let target = os.unwrap_or_else(TargetOs::current);
            let paths = plan::default_paths(target, system_wide);
            let generated = generate_password;
            // `--json` é saída para consumo automatizado (instalador gráfico, scripts):
            // perguntar no terminal travaria o chamador, então falha em vez de pedir.
            let password = resolve_password(sa_password, generate_password, !json)?;

            let req = InstallRequest {
                target,
                binary: binary.unwrap_or_else(|| default_binary(target)),
                data_dir: data_dir.unwrap_or(paths.data_dir),
                log_dir: log_dir.unwrap_or(paths.log_dir),
                port,
                listen_addr: listen,
                sa_password: password,
                system_wide,
                apply: !dry_run,
                output_dir: output_dir.unwrap_or(paths.config_dir),
            };
            let result = plan::run(&req)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "os": target.as_str(),
                        "service_name": result.service_name,
                        "applied": result.sa_password_applied,
                        "written_files": result.written_files,
                        "install_commands": result.install_commands,
                        "uninstall_commands": result.uninstall_commands,
                        "notes": result.notes,
                        "generated_sa_password": if generated { Some(&req.sa_password) } else { None },
                    }))?
                );
            } else {
                print_report(&req, &result, generated);
            }
            Ok(())
        }
        Some(Command::Uninstall { os, output_dir }) => {
            let target = os.unwrap_or_else(TargetOs::current);
            let paths = plan::default_paths(target, false);
            let req = InstallRequest {
                target,
                binary: default_binary(target),
                data_dir: paths.data_dir.clone(),
                log_dir: paths.log_dir.clone(),
                port: 1433,
                listen_addr: "127.0.0.1".to_string(),
                // Placeholder válido: `apply: false` não toca em nenhuma senha.
                sa_password: "Placeholder!2026".to_string(),
                system_wide: false,
                apply: false,
                output_dir: output_dir.unwrap_or(paths.config_dir),
            };
            let result = plan::run(&req)?;
            println!("Desinstalação do serviço casSQL ({}):\n", target.as_str());
            for cmd in &result.uninstall_commands {
                println!("  {cmd}");
            }
            Ok(())
        }
        // Sem argumentos: GUI quando houver sessão interativa, ajuda caso contrário.
        None => {
            if std::io::stdout().is_terminal() {
                gui::serve(true)
            } else {
                use clap::CommandFactory;
                Cli::command().print_help()?;
                println!();
                Ok(())
            }
        }
    }
}

fn default_binary(target: TargetOs) -> PathBuf {
    let name = if target == TargetOs::Windows {
        "cassql.exe"
    } else {
        "cassql"
    };
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(name)))
        .unwrap_or_else(|| PathBuf::from(name))
}

/// Resolve a senha do `sa`: flag, geração aleatória, variável de ambiente ou prompt.
/// Com `allow_prompt = false` nunca pergunta: falha, para não travar um chamador automatizado.
fn resolve_password(flag: Option<String>, generate: bool, allow_prompt: bool) -> Result<String> {
    if generate {
        return Ok(cassql_auth::AuthManager::generate_random_sa_password());
    }
    if let Some(p) = flag.filter(|p| !p.is_empty()) {
        return Ok(p);
    }
    if let Ok(p) = std::env::var(cassql_auth::ENV_SA_PASSWORD) {
        if !p.is_empty() {
            return Ok(p);
        }
    }
    if !allow_prompt || !std::io::stdin().is_terminal() {
        bail!(
            "senha do `sa` não informada: use --sa-password, --generate-password ou defina {}",
            cassql_auth::ENV_SA_PASSWORD
        );
    }
    // ponytail: prompt sem ocultar os caracteres (sem dependência de TTY tipo `rpassword`).
    // Teto: a senha aparece na tela. Para digitação oculta, use --generate-password,
    // CASSQL_SA_PASSWORD ou a interface gráfica.
    print!("Senha do login `sa` (mínimo 12 caracteres, maiúscula+minúscula+dígito+símbolo): ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let typed = line.trim_end_matches(['\r', '\n']).to_string();
    if typed.is_empty() {
        bail!("senha vazia");
    }
    Ok(typed)
}

fn print_report(req: &InstallRequest, result: &plan::InstallPlan, generated: bool) {
    let mode = if result.sa_password_applied {
        "INSTALADO"
    } else {
        "SIMULAÇÃO (nada foi gravado)"
    };
    println!("casSQL Installer — {mode}");
    println!("  SO alvo ............ {}", req.target.as_str());
    println!("  Serviço ............ {}", result.service_name);
    println!("  Binário ............ {}", req.binary.display());
    println!("  Dados .............. {}", req.data_dir.display());
    println!("  Logs ............... {}", req.log_dir.display());
    println!("  Listener ........... {}:{}", req.listen_addr, req.port);

    if !result.written_files.is_empty() {
        println!("\nArquivos gravados:");
        for f in &result.written_files {
            println!("  {}", f.display());
        }
    }
    println!("\nExecute com privilégio de administrador:");
    for cmd in &result.install_commands {
        println!("  {cmd}");
    }
    println!("\nDesinstalação:");
    for cmd in &result.uninstall_commands {
        println!("  {cmd}");
    }
    if !result.notes.is_empty() {
        println!("\nObservações:");
        for n in &result.notes {
            println!("  - {n}");
        }
    }
    if generated {
        println!(
            "\nSenha gerada para o login `sa` (guarde agora; ela não será exibida novamente):"
        );
        println!("  {}", req.sa_password);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn senha_vem_da_flag_e_da_geracao() {
        assert_eq!(
            resolve_password(Some("Flag!Senha2026".into()), false, true).unwrap(),
            "Flag!Senha2026"
        );
        let gen = resolve_password(None, true, true).unwrap();
        assert!(
            plan::validate_sa_password(&gen).is_ok(),
            "senha gerada deve passar na política"
        );
    }

    #[test]
    fn sem_prompt_falha_em_vez_de_travar() {
        // Garante que `--json` (allow_prompt = false) nunca bloqueia esperando stdin:
        // foi a causa do travamento do instalador gráfico em modo silencioso.
        let prev = std::env::var(cassql_auth::ENV_SA_PASSWORD).ok();
        std::env::remove_var(cassql_auth::ENV_SA_PASSWORD);
        let err = resolve_password(None, false, false).unwrap_err();
        if let Some(p) = prev {
            std::env::set_var(cassql_auth::ENV_SA_PASSWORD, p);
        }
        assert!(
            err.to_string().contains("--sa-password"),
            "erro inesperado: {err}"
        );
    }

    #[test]
    fn binario_padrao_usa_extensao_do_alvo() {
        assert!(default_binary(TargetOs::Windows)
            .to_string_lossy()
            .ends_with("cassql.exe"));
        assert!(default_binary(TargetOs::Linux)
            .to_string_lossy()
            .ends_with("cassql"));
    }
}
