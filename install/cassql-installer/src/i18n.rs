//! Interface gráfica em inglês. O instalador do Windows grava `language.txt` ao lado do executável com o
//! idioma escolhido; sem o arquivo vale o português. A linha de comando continua em português.

pub fn english() -> bool {
    std::env::current_exe()
        .and_then(|exe| std::fs::read_to_string(exe.with_file_name("language.txt")))
        .is_ok_and(|v| v.trim().to_ascii_lowercase().starts_with("en"))
}

pub fn tr(text: &str) -> String {
    if english() {
        to_english(text)
    } else {
        text.to_string()
    }
}

/// Do trecho mais longo para o mais curto: um texto não corta outro que o contém.
fn to_english(text: &str) -> String {
    let mut pairs = EN.to_vec();
    pairs.sort_by_key(|(pt, _)| std::cmp::Reverse(pt.len()));
    pairs.iter().fold(text.to_string(), |s, (pt, en)| s.replace(pt, en))
}

const EN: &[(&str, &str)] = &[
    ("lang=\"pt-BR\"", "lang=\"en\""),
    ("Etapas da instalação", "Installation steps"),
    ("Bem-vindo ao casSQL", "Welcome to casSQL"),
    ("Este assistente configura o serviço do casSQL neste computador.", "This wizard configures the casSQL service on this computer."),
    ("Servidor de banco de dados compatível com o Microsoft SQL Server.", "Database server compatible with Microsoft SQL Server."),
    ("Este assistente configura o casSQL neste computador:", "This wizard configures casSQL on this computer:"),
    ("define a senha do login <b>sa</b>, a conta administrativa do servidor;", "sets the password of the <b>sa</b> login, the server's administrative account;"),
    ("escolhe a porta, o endereço de escuta e as pastas de dados e de log;", "sets the port, the listen address and the data and log folders;"),
    ("gera os arquivos do serviço do sistema (launchd, systemd ou Windows).", "creates the system service files (launchd, systemd or Windows)."),
    ("Para administrar o servidor e executar consultas, use o <b>cas Management Studio</b>,", "To manage the server and run queries, use <b>cas Management Studio</b>,"),
    ("instalado junto com o casSQL.", "installed with casSQL."),
    ("Clique em Avançar para começar.", "Click Next to begin."),
    ("Seu sistema", "Your system"),
    ("Confira o sistema detectado antes de continuar.", "Check the detected system before continuing."),
    ("Confira o sistema detectado e o tipo de serviço a configurar.", "Check the detected system and the type of service to configure."),
    ("Sistema operacional", "Operating system"),
    ("Arquitetura", "Architecture"),
    (">Computador<", ">Computer<"),
    ("Servidor casSQL", "casSQL server"),
    ("Configurar o serviço para", "Configure the service for"),
    ("Windows (serviço do Windows)", "Windows (Windows service)"),
    ("Serviço do sistema, não do usuário (exige privilégio de administrador)", "System service, not a user service (requires administrator privileges)"),
    ("Senha do administrador", "Administrator password"),
    ("A senha é gravada como hash PBKDF2 e não pode ser recuperada depois. Guarde-a em local seguro.", "The password is stored as a PBKDF2 hash and cannot be recovered later. Keep it in a safe place."),
    ("Mínimo de 12 caracteres, com letra maiúscula, letra minúscula, dígito e símbolo.", "At least 12 characters, with an uppercase letter, a lowercase letter, a digit and a symbol."),
    (">Senha<", ">Password<"),
    ("Confirmar senha", "Confirm password"),
    ("Mostrar a senha", "Show password"),
    ("Gerar uma senha forte automaticamente (exibida ao final)", "Generate a strong password automatically (shown at the end)"),
    ("A senha é gravada como hash PBKDF2-HMAC-SHA256 com 100.000 iterações.", "The password is stored as a PBKDF2-HMAC-SHA256 hash with 100,000 iterations."),
    ("O valor original não pode ser recuperado depois.", "The original value cannot be recovered later."),
    ("Rede e armazenamento", "Network and storage"),
    ("Mantenha 127.0.0.1 enquanto o TLS e o firewall não estiverem configurados.", "Keep 127.0.0.1 until TLS and the firewall are configured."),
    ("Escolha a porta, o endereço de escuta e as pastas usadas pelo servidor.", "Choose the port, the listen address and the folders used by the server."),
    ("Porta TCP<", "TCP port<"),
    ("Endereço de escuta<", "Listen address<"),
    ("Pasta de dados", "Data folder"),
    ("Pasta de logs", "Log folder"),
    ("Destino dos arquivos de serviço", "Service files destination"),
    ("Escutar em 0.0.0.0 expõe o servidor na rede. Mantenha 127.0.0.1", "Listening on 0.0.0.0 exposes the server to the network. Keep 127.0.0.1"),
    ("até configurar o TLS e o firewall.", "until TLS and the firewall are configured."),
    ("Pronto para configurar", "Ready to configure"),
    ("Nada foi gravado ainda. Use Simular para ver o resultado sem alterar o disco.", "Nothing has been written yet. Use Simulate to see the result without changing the disk."),
    ("Revise as opções antes de gravar qualquer arquivo.", "Review the options before writing any file."),
    ("Instalar grava a senha do login sa e os arquivos de serviço.", "Install writes the sa login password and the service files."),
    ("Simular mostra o que seria feito, sem gravar nada.", "Simulate shows what would be done, without writing anything."),
    ("data-title=\"Concluir\"", "data-title=\"Finish\""),
    (">Concluir<", ">Finish<"),
    (">Simular<", ">Simulate<"),
    (">Voltar<", ">Back<"),
    (">Cancelar<", ">Cancel<"),
    (">Avançar<", ">Next<"),
    ("[\"Boas-vindas\", \"Sistema\", \"Senha\", \"Rede\", \"Revisão\", \"Concluir\"]", "[\"Welcome\", \"System\", \"Password\", \"Network\", \"Review\", \"Finish\"]"),
    ("\"Instalar\" : \"Avançar\"", "\"Install\" : \"Next\""),
    ("\"Fechar\" : \"Cancelar\"", "\"Close\" : \"Cancel\""),
    ("\"indisponível\"", "\"unavailable\""),
    ("As senhas não conferem.", "The passwords do not match."),
    ("\"Sistema alvo\"", "\"Target system\""),
    ("[\"Servidor\"", "[\"Server\""),
    ("\"Arquivos de serviço\"", "\"Service files\""),
    ("[\"Endereço\"", "[\"Address\""),
    ("\"Senha do sa\"", "\"sa password\""),
    ("\"gerada automaticamente\" : \"definida por você\"", "\"generated automatically\" : \"set by you\""),
    ("A senha precisa ter no mínimo 12 caracteres, com letra maiúscula, ", "The password must have at least 12 characters, with an uppercase letter, "),
    ("\"letra minúscula, dígito e símbolo.\"", "\"a lowercase letter, a digit and a symbol.\""),
    ("As senhas digitadas não conferem.", "The passwords you typed do not match."),
    ("Porta TCP inválida. Informe um número entre 1 e 65535.", "Invalid TCP port. Enter a number between 1 and 65535."),
    ("\"o endereço de escuta\"", "\"the listen address\""),
    ("\"a pasta de dados\"", "\"the data folder\""),
    ("\"a pasta de logs\"", "\"the log folder\""),
    ("\"o destino dos arquivos de serviço\"", "\"the service files destination\""),
    ("\"Informe \"", "\"Enter \""),
    ("\"Instalando…\" : \"Simulando…\"", "\"Installing…\" : \"Simulating…\""),
    ("A configuração falhou", "Configuration failed"),
    ("\"erro desconhecido\"", "\"unknown error\""),
    ("Corrija o problema e clique em Voltar para tentar de novo.", "Fix the problem and click Back to try again."),
    ("Nada foi alterado no serviço.", "Nothing was changed in the service."),
    ("\"Concluído\"", "\"Done\""),
    ("Configuração concluída", "Configuration complete"),
    ("Simulação concluída", "Simulation complete"),
    ("Execute os comandos abaixo para ativar o serviço.", "Run the commands below to enable the service."),
    ("Nada foi gravado. Use Voltar e Instalar para aplicar.", "Nothing was written. Use Back and Install to apply."),
    ("Serviço: <b>", "Service: <b>"),
    ("Senha gerada para o login sa.</b> Guarde agora: ela não será exibida de novo.", "Password generated for the sa login.</b> Save it now: it will not be shown again."),
    ("Arquivos gravados:", "Files written:"),
    ("Execute com privilégio de administrador:", "Run with administrator privileges:"),
    ("Para remover o serviço:", "To remove the service:"),
    ("Observações:", "Notes:"),
    ("Depois, abra o <b>cas Management Studio</b> e conecte com o login sa.", "Then open <b>cas Management Studio</b> and connect with the sa login."),
    ("Sair do casSQL Setup?", "Exit casSQL Setup?"),
    ("casSQL Setup encerrado. Pode fechar esta janela.", "casSQL Setup has ended. You can close this window."),
    // erros e observações que a página mostra
    ("JSON inválido", "Invalid JSON"),
    ("sistema operacional alvo inválido", "invalid target operating system"),
    ("campo obrigatório ausente", "missing required field"),
    ("porta TCP inválida", "invalid TCP port"),
    ("a senha do login `sa` não pode ser vazia", "the `sa` login password cannot be empty"),
    ("binário do servidor não encontrado em", "server executable not found in"),
    ("não foi possível ler o diretório atual", "could not read the current directory"),
    ("não foi possível criar", "could not create"),
    ("não foi possível gravar", "could not write"),
    ("falha ao abrir o armazenamento de segurança", "failed to open the security store"),
    ("falha ao definir a senha do `sa`", "failed to set the `sa` password"),
    ("HOME ausente para o LaunchAgent", "HOME is missing for the LaunchAgent"),
    ("HOME precisa ser absoluto para o LaunchAgent", "HOME must be absolute for the LaunchAgent"),
    ("`cassql.env` contém a senha do `sa` e é instalado com permissão 0600.", "`cassql.env` contains the `sa` password and is installed with 0600 permission."),
    ("ATENÇÃO: usuários comuns podem alterar", "WARNING: standard users can change"),
    ("Mova o casSQL para Program Files ou restrinja a pasta antes de registrar o serviço, que roda como LocalSystem.", "Move casSQL to Program Files or restrict the folder before registering the service, which runs as LocalSystem."),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pagina_em_ingles_sem_portugues() {
        let en = to_english(include_str!("ui.html"));
        for (n, l) in en.lines().enumerate() {
            let l = l.trim_start();
            assert!(l.starts_with("//") || l.starts_with("/*") || !l.chars().any(|c| "áàâãéêíóôõúçÁÀÂÃÉÊÍÓÔÕÚÇ".contains(c)), "linha {}: {l}", n + 1);
        }
        assert!(en.contains("lang=\"en\"") && en.contains(">Next<") && en.contains("fetch(\"/install?t=\""));
        assert_eq!(to_english("porta TCP inválida: 0"), "invalid TCP port: 0");
    }
}
