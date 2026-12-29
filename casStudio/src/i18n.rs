//! Idioma da interface: `CASSTUDIO_LANG`, `language.txt` na pasta de configuração do usuário ou o que o
//! instalador do Windows grava ao lado do executável, nesta ordem. Sem nenhum, vale o português.

use std::sync::OnceLock;

pub fn english() -> bool {
    static EN: OnceLock<bool> = OnceLock::new();
    *EN.get_or_init(|| {
        let user = || std::fs::read_to_string(crate::store::config_dir().join("language.txt")).ok();
        let installed = || std::fs::read_to_string(std::env::current_exe().ok()?.with_file_name("language.txt")).ok();
        let lang = std::env::var("CASSTUDIO_LANG").ok().filter(|v| !v.is_empty()).or_else(user).or_else(installed);
        lang.is_some_and(|v| v.trim().to_ascii_lowercase().starts_with("en"))
    })
}

/// Texto do serviço local no idioma da interface. O que não está em `EN` (como o texto do servidor) fica igual.
pub fn tr(text: &str) -> String {
    if english() { to_english(text) } else { text.to_string() }
}

fn to_english(text: &str) -> String {
    for (pt, en) in EN {
        let Some(parts) = captures(pt, text) else { continue };
        let mut out = String::new();
        for (i, lit) in en.split("{}").enumerate() {
            if i > 0 {
                out.push_str(&to_english(parts[i - 1]));
            }
            out.push_str(lit);
        }
        return out;
    }
    text.to_string()
}

/// Trechos de `text` no lugar de cada `{}` de `pattern`, ou `None` se o resto não for igual.
fn captures<'a>(pattern: &str, text: &'a str) -> Option<Vec<&'a str>> {
    let mut lits = pattern.split("{}");
    let mut rest = text.strip_prefix(lits.next()?)?;
    let lits: Vec<&str> = lits.collect();
    let mut out = Vec::new();
    for (i, lit) in lits.iter().enumerate() {
        let at = if i + 1 == lits.len() { rest.len().checked_sub(lit.len()).filter(|_| rest.ends_with(lit))? } else { rest.find(lit)? };
        out.push(&rest[..at]);
        rest = &rest[at + lit.len()..];
    }
    rest.is_empty().then_some(out)
}

/// Do mais específico para o mais geral: vale o primeiro que casar. Os `{}` ficam na mesma ordem.
const EN: &[(&str, &str)] = &[
    ("{} A transação aberta foi perdida.", "{} The open transaction was lost."),
    ("A conexão foi encerrada pelo servidor. Não foi possível restabelecê-la: {}", "The connection was closed by the server. It could not be re-established: {}"),
    ("A conexão foi encerrada pelo servidor. ({})", "The connection was closed by the server. ({})"),
    ("A conexão foi encerrada pelo servidor.", "The connection was closed by the server."),
    ("Conexão restabelecida com o servidor (spid {}).", "Connection to the server re-established (spid {})."),
    ("Não foi possível restaurar o banco de dados anterior: {}", "Could not restore the previous database: {}"),
    ("Tempo limite de execução expirado.", "Execution timeout expired."),
    ("Consulta cancelada pelo usuário.", "Query was canceled by user."),
    ("Msg {}, Nível {}, Estado {}: {}", "Msg {}, Level {}, State {}: {}"),
    ("(1 linha afetada)", "(1 row affected)"),
    ("({} linhas afetadas)", "({} rows affected)"),
    ("{} Resultado do lote desconhecido. Verifique antes de executar novamente.", "{} The result of the batch is unknown. Check before running it again."),
    // api.rs
    ("Parâmetro obrigatório ausente: {}", "Missing required parameter: {}"),
    ("falha interna: {}", "internal failure: {}"),
    ("Conexão {} não encontrada. Conecte-se novamente.", "Connection {} not found. Connect again."),
    ("Tentativa de logon Microsoft Entra inválida.", "Invalid Microsoft Entra login attempt."),
    ("Já há uma tentativa Microsoft Entra em andamento ou o limite foi atingido.", "A Microsoft Entra attempt is already in progress or the limit was reached."),
    ("Autenticação Microsoft Entra cancelada.", "Microsoft Entra authentication canceled."),
    ("Uma tentativa Microsoft Entra exige configuração própria de conexão.", "A Microsoft Entra attempt requires its own connection settings."),
    ("Informe o nome do servidor.", "Enter the server name."),
    ("Método de autenticação inválido.", "Invalid authentication method."),
    ("Tempo limite ao ler as propriedades do servidor.", "Timeout reading the server properties."),
    ("Conectado, mas não foi possível ler as propriedades do servidor. {}", "Connected, but the server properties could not be read. {}"),
    ("Job {} não encontrado (expirou ou foi substituído).", "Job {} not found (it expired or was replaced)."),
    ("não foi possível iniciar a análise: {}", "could not start parsing: {}"),
    ("falha interna ao analisar o texto", "internal failure parsing the text"),
    ("JSON inválido: {}", "Invalid JSON: {}"),
    ("Rota desconhecida: {}", "Unknown route: {}"),
    // http.rs
    ("erro interno", "internal error"),
    ("cabeçalhos grandes demais", "headers too large"),
    ("tempo esgotado", "timeout"),
    ("requisição inválida", "invalid request"),
    ("Transfer-Encoding não suportado", "Transfer-Encoding not supported"),
    ("Content-Length inválido", "Invalid Content-Length"),
    ("corpo grande demais (máximo 64 MiB)", "body too large (64 MiB maximum)"),
    ("corpo incompleto", "incomplete body"),
    ("Host inválido", "Invalid Host"),
    ("Origin inválido", "Invalid Origin"),
    ("Token de sessão inválido.", "Invalid session token."),
    ("Token de sessão inválido. Abra o casStudio pelo atalho ou pela URL impressa.", "Invalid session token. Open casStudio from its shortcut or from the printed URL."),
    ("método não permitido", "method not allowed"),
    ("não encontrado", "not found"),
    ("somente loopback", "loopback only"),
    // plan.rs e planapi.rs
    ("Conversão em coluna ({}) pode afetar a escolha do plano de execução: CAST/CONVERT na coluna impede o uso de índice (seek).", "Column conversion ({}) may affect the execution plan choice: CAST/CONVERT on the column prevents an index seek."),
    ("Estatísticas ausentes: o objeto {} não foi encontrado nos metadados (pode ser uma view ou estar inacessível); o plano usa um scan com estimativa padrão de {} linhas.", "Missing statistics: object {} was not found in the metadata (it may be a view or be inaccessible); the plan uses a scan with a default estimate of {} rows."),
    ("Estatísticas ausentes: o objeto {} não foi encontrado nos metadados.", "Missing statistics: object {} was not found in the metadata."),
    ("SELECT * provoca Key Lookup para obter as colunas que o índice não contém; liste só as colunas necessárias ou inclua-as no índice (INCLUDE).", "SELECT * causes a Key Lookup to get the columns the index does not contain; list only the columns you need or add them to the index (INCLUDE)."),
    ("Sem predicado de junção: o produto cartesiano entre as entradas pode retornar muitas linhas.", "No join predicate: the Cartesian product of the inputs may return many rows."),
    ("A tabela {} não tem índices e participa de uma junção grande; crie um índice nas colunas de junção.", "Table {} has no indexes and takes part in a large join; create an index on the join columns."),
    ("não foi possível iniciar o planejador: {}", "could not start the planner: {}"),
    ("falha interna no planejador", "internal planner failure"),
    ("Erro interno ao montar o plano de execução.", "Internal error building the execution plan."),
    ("erro ao consultar metadados", "error querying metadata"),
    ("Não foi possível ler os metadados para o plano: {}", "Could not read the metadata for the plan: {}"),
    // store.rs
    ("nao foi possivel criar '{}'", "could not create '{}'"),
    ("falha ao gravar '{}': {}", "failed to write '{}': {}"),
    ("falha ao gravar '{}'", "failed to write '{}'"),
    ("as configuracoes devem ser um objeto JSON", "the settings must be a JSON object"),
    ("'{}' esta corrompido; apague-o (as senhas lembradas serao perdidas)", "'{}' is corrupted; delete it (the remembered passwords will be lost)"),
    ("nao foi possivel decifrar secrets.json (chave diferente ou arquivo alterado)", "could not decrypt secrets.json (different key or modified file)"),
    ("o caminho deve ser absoluto: '{}'", "the path must be absolute: '{}'"),
    ("nao foi possivel abrir a pasta '{}'", "could not open the folder '{}'"),
    ("nao foi possivel abrir '{}'", "could not open '{}'"),
    ("a pasta '{}' nao esta vazia ou nao pode ser removida", "the folder '{}' is not empty or cannot be removed"),
    ("nao foi possivel renomear '{}'", "could not rename '{}'"),
    ("nao foi possivel excluir '{}'", "could not delete '{}'"),
    ("falha ao ler '{}'", "failed to read '{}'"),
    ("o arquivo excede o limite de 64 MiB", "the file exceeds the 64 MiB limit"),
    ("'{}' e uma pasta", "'{}' is a folder"),
    ("'{}' ja existe", "'{}' already exists"),
    ("'{}' nao existe", "'{}' does not exist"),
    // tds.rs e tdsdata.rs
    ("Método de autenticação não reconhecido.", "Unrecognized authentication method."),
    ("A autenticação legada Microsoft Entra por senha está desabilitada.", "Legacy Microsoft Entra password authentication is disabled."),
    ("O Microsoft Entra Integrado exige Windows.", "Microsoft Entra Integrated requires Windows."),
    ("Configure o caminho absoluto do auxiliar CASSQL_ENTRA_HELPER.", "Set the absolute path of the helper in CASSQL_ENTRA_HELPER."),
    ("Configure CASSQL_ENTRA_TENANT_ID.", "Set CASSQL_ENTRA_TENANT_ID."),
    ("Configure a URI do recurso em CASSQL_ENTRA_RESOURCE.", "Set the resource URI in CASSQL_ENTRA_RESOURCE."),
    ("Informe o logon e a credencial do Microsoft Entra.", "Enter the Microsoft Entra login and credential."),
    ("Tempo limite no handshake TLS com {}.", "Timeout in the TLS handshake with {}."),
    ("Resposta PreLogin excede o limite TDS.", "The PreLogin response exceeds the TDS limit."),
    ("Mais de uma resposta SSPI na mesma mensagem.", "More than one SSPI response in the same message."),
    ("escala de tempo invalida {}", "invalid time scale {}"),
    ("sql_variant truncado", "truncated sql_variant"),
    ("token TDS desconhecido {}", "unknown TDS token {}"),
    ("Configure CASSQL_ENTRA_CLIENT_ID para o cliente público.", "Set CASSQL_ENTRA_CLIENT_ID for the public client."),
    ("O Microsoft Entra não retornou um access token válido para envio.", "Microsoft Entra did not return a valid access token."),
    ("pacote TDS com tamanho invalido {}", "TDS packet with invalid size {}"),
    ("tempo esgotado aguardando o servidor", "timeout waiting for the server"),
    ("Resposta TDS inválida: {}", "Invalid TDS response: {}"),
    ("Resposta TDS truncada pelo servidor.", "TDS response truncated by the server."),
    ("configuração TLS inválida: {}", "invalid TLS configuration: {}"),
    ("não foi possível ler o certificado da CA '{}': {}", "could not read the CA certificate '{}': {}"),
    ("certificado inválido em '{}': {}", "invalid certificate in '{}': {}"),
    ("A verificação do certificado exige o certificado da CA (campo 'ca_cert') neste sistema; ou marque 'Confiar no certificado do servidor'.", "Certificate verification requires the CA certificate ('ca_cert' field) on this system; or select 'Trust server certificate'."),
    ("A autenticação do Windows exige o casStudio executado no Windows.", "Windows authentication requires casStudio running on Windows."),
    ("A autenticação do Windows exige validação do certificado TLS do servidor.", "Windows authentication requires validation of the server's TLS certificate."),
    ("A autenticação Microsoft Entra exige validação do certificado TLS do servidor.", "Microsoft Entra authentication requires validation of the server's TLS certificate."),
    ("Tempo limite ao conectar a {}. Verifique o nome do servidor e a porta.", "Timeout connecting to {}. Check the server name and port."),
    ("Não foi possível conectar a {}: {}", "Could not connect to {}: {}"),
    ("nome de servidor inválido para TLS: '{}'", "invalid server name for TLS: '{}'"),
    ("Falha no handshake TLS (TDS 8.0) com {}: {}", "TLS handshake (TDS 8.0) with {} failed: {}"),
    ("O servidor não negociou TDS 8.0 para a autenticação Microsoft Entra.", "The server did not negotiate TDS 8.0 for Microsoft Entra authentication."),
    ("O servidor não negociou TDS 8.0 para a autenticação Windows.", "The server did not negotiate TDS 8.0 for Windows authentication."),
    ("O servidor não apresentou o certificado TLS.", "The server did not present a TLS certificate."),
    ("resposta PreLogin inválida: {}", "invalid PreLogin response: {}"),
    ("O Windows não iniciou a autenticação integrada.", "Windows did not start integrated authentication."),
    ("O access token Microsoft Entra expirou durante a conexão.", "The Microsoft Entra access token expired during the connection."),
    ("O servidor recusou o logon Microsoft Entra.", "The server refused the Microsoft Entra login."),
    ("O servidor confirmou uma versão TDS incompatível com a autenticação selecionada.", "The server confirmed a TDS version that is incompatible with the selected authentication."),
    ("Confirmação FEDAUTH inesperada.", "Unexpected FEDAUTH acknowledgment."),
    ("Resposta SSPI inesperada.", "Unexpected SSPI response."),
    ("O servidor enviou LOGINACK antes de concluir o SSPI.", "The server sent LOGINACK before completing SSPI."),
    ("O servidor encerrou o logon antes da resposta SSPI do cliente.", "The server ended the login before the client's SSPI response."),
    ("O servidor não confirmou o logon (LOGINACK ausente).", "The server did not acknowledge the login (missing LOGINACK)."),
    ("O servidor não confirmou a autenticação Microsoft Entra.", "The server did not acknowledge Microsoft Entra authentication."),
    ("Tempo limite durante a autenticação.", "Timeout during authentication."),
    ("{} com tamanho invalido {}", "{} with invalid size {}"),
    ("tipo de dado TDS nao suportado: {}", "unsupported TDS data type: {}"),
    ("valor decimal com tamanho invalido", "decimal value with invalid size"),
    ("valor de data/hora com tamanho invalido", "date/time value with invalid size"),
    ("sql_variant com tipo base {} nao suportado", "sql_variant with unsupported base type {}"),
    ("valor de tipo {} nao suportado", "unsupported value of type {}"),
    ("FEATUREEXTACK FEDAUTH inválido", "Invalid FEDAUTH FEATUREEXTACK"),
    ("inteiro com tamanho {}", "integer with size {}"),
    ("{} com tamanho {}", "{} with size {}"),
    // main.rs
    ("não foi possível abrir a porta local {}: {}", "could not open local port {}: {}"),
    ("Não foi possível abrir o navegador ({}). Abra a URL acima.", "Could not open the browser ({}). Open the URL above."),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traduz_e_preserva_dados() {
        assert_eq!(to_english("Msg 208, Nível 16, Estado 1: Invalid object name 'x'."), "Msg 208, Level 16, State 1: Invalid object name 'x'.");
        assert_eq!(to_english("A conexão foi encerrada pelo servidor. (tempo esgotado) A transação aberta foi perdida."), "The connection was closed by the server. (timeout) The open transaction was lost.");
        assert_eq!(to_english("falha ao gravar 'C:\\não {}.sql': disco"), "failed to write 'C:\\não {}.sql': disco");
        assert_eq!(to_english("Texto do servidor não listado"), "Texto do servidor não listado");
        for (pt, en) in EN {
            assert_eq!(pt.matches("{}").count(), en.matches("{}").count(), "{pt}");
        }
    }
}
