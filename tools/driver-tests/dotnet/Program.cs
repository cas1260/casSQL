using System.Data;
using System.Data.Common;
using System.Data.Odbc;
using Microsoft.Data.SqlClient;

if (args.Length != 1 || !System.Net.IPEndPoint.TryParse(args[0], out var destino)
    || !System.Net.IPAddress.IsLoopback(destino.Address) || destino.Port < 1024 || destino.Port == 1433)
{
    Console.Error.WriteLine("Informe o endereço de teste local em porta alta (ex.: 127.0.0.1:17323).");
    return 2;
}

string? senha = Environment.GetEnvironmentVariable("CASSQL_DRIVER_TEST_PASSWORD");
if (string.IsNullOrEmpty(senha))
{
    Console.Error.WriteLine("Defina CASSQL_DRIVER_TEST_PASSWORD para o servidor descartável.");
    return 2;
}

string host = destino.AddressFamily == System.Net.Sockets.AddressFamily.InterNetworkV6 ? $"[{destino.Address}]" : destino.Address.ToString();
string servidor = $"tcp:{host},{destino.Port}";
int falhas = 0;
try
{
    var sql = new SqlConnectionStringBuilder
    {
        DataSource = servidor, InitialCatalog = "tempdb", UserID = "sa", Password = senha,
        Encrypt = SqlConnectionEncryptOption.Optional, TrustServerCertificate = true,
        Pooling = true, MaxPoolSize = 1, ConnectTimeout = 5, ConnectRetryCount = 0,
    };
    await Verificar(() => new SqlConnection(sql.ConnectionString), "SqlClient 8.0.0", "@valor");
    ExecuteSql(sql.ConnectionString);
    SqlConnection.ClearAllPools();
    falhas += BrokerELedger(() => new SqlConnection(sql.ConnectionString), "SqlClient 8.0.0", completo: true);
    SqlConnection.ClearAllPools();

    foreach (int versao in new[] { 17, 18 })
    {
        var odbc = new OdbcConnectionStringBuilder
        {
            Driver = $"ODBC Driver {versao} for SQL Server",
            ["Server"] = servidor, ["Database"] = "tempdb", ["UID"] = "sa", ["PWD"] = senha,
            ["Encrypt"] = "no", ["TrustServerCertificate"] = "yes",
        };
        await Verificar(() => new OdbcConnection(odbc.ConnectionString), $"ODBC {versao}", "?");
        falhas += BrokerELedger(() => new OdbcConnection(odbc.ConnectionString), $"ODBC {versao}", completo: false);
    }
    return falhas == 0 ? 0 : 1;
}
catch (Exception erro)
{
    Console.Error.WriteLine(erro.Message.Replace(senha, "[oculto]", StringComparison.Ordinal));
    return 1;
}

static async Task Verificar(Func<DbConnection> conectar, string nome, string marcador)
{
    int spid;
    using (var primeira = conectar())
    {
        primeira.Open();
        spid = Convert.ToInt32(Consultar(primeira, "SELECT @@SPID"));
        Parametro(primeira, marcador, 17);
        Consultar(primeira, "USE master");
        Conferir(Equals(Consultar(primeira, "SELECT DB_NAME()"), "master"), $"{nome}: USE master");
    }

    using var segunda = conectar();
    segunda.Open();
    Conferir(Convert.ToInt32(Consultar(segunda, "SELECT @@SPID")) == spid, $"{nome}: pool não reutilizou o SPID");
    var banco = Consultar(segunda, "SELECT DB_NAME()");
    Conferir(Equals(banco, "tempdb") && Equals(banco, segunda.Database), $"{nome}: banco do pool incorreto ({banco})");
    Parametro(segunda, marcador, 18);

    using var comando = segunda.CreateCommand();
    comando.CommandText = "WAITFOR DELAY '00:00:15'; SELECT 1";
    comando.CommandTimeout = 8;
    var inicio = System.Diagnostics.Stopwatch.StartNew();
    var emExecucao = Task.Run(comando.ExecuteScalar);
    await Task.WhenAny(emExecucao, Task.Delay(500));
    Conferir(!emExecucao.IsCompleted, $"{nome}: WAITFOR não ficou em execução");
    comando.Cancel();
    try
    {
        var resultado = await emExecucao;
        // ODBC pode concluir sem linha ao receber DONE_ATTN.
        Conferir(resultado is null or DBNull, $"{nome}: o SELECT rodou após o cancelamento");
    }
    catch (DbException)
    {
        // SqlClient devolve a interrupção como exceção.
    }
    Conferir(inicio.Elapsed < TimeSpan.FromSeconds(7), $"{nome}: cancelamento excedeu o prazo");
    Conferir(Convert.ToInt32(Consultar(segunda, "SELECT 1")) == 1, $"{nome}: conexão inutilizável após cancelamento");
    Console.WriteLine($"{nome}: reset, parâmetros e cancelamento aprovados");
}

// Com parâmetros, o SqlClient envia CommandType.Text como RPC sp_executesql.
static void ExecuteSql(string conexao)
{
    using var c = new SqlConnection(conexao);
    c.Open();
    Consultar(c, "CREATE TABLE dbo.sonda_rpc(id int PRIMARY KEY, v int NOT NULL)");
    Consultar(c, "INSERT dbo.sonda_rpc SELECT value, value * 2 FROM GENERATE_SERIES(1, 100000)");
    Consultar(c, "CREATE TYPE dbo.sonda_ids AS TABLE(id int NOT NULL, nome nvarchar(20) NULL)");

    // O servidor não expõe o plano: a varredura forçada por id + 0 serve de comparação.
    double busca = Mediana(c, "SELECT v FROM dbo.sonda_rpc WHERE id = @id");
    double varredura = Mediana(c, "SELECT v FROM dbo.sonda_rpc WHERE id + 0 = @id");
    Conferir(busca < varredura / 4, $"sp_executesql: índice não usado (busca {busca:N2} ms; varredura {varredura:N2} ms)");

    using (var saida = new SqlCommand("SELECT @total = COUNT(*), @texto = N'ação' FROM dbo.sonda_rpc WHERE id <= @id; SET @soma += 5", c))
    {
        saida.Parameters.Add("@id", SqlDbType.Int).Value = 42;
        saida.Parameters.Add("@total", SqlDbType.Int).Direction = ParameterDirection.Output;
        saida.Parameters.Add("@texto", SqlDbType.NVarChar, 20).Direction = ParameterDirection.Output;
        var soma = saida.Parameters.Add("@soma", SqlDbType.Int);
        soma.Direction = ParameterDirection.InputOutput;
        soma.Value = 10;
        saida.ExecuteNonQuery();
        Conferir(Equals(saida.Parameters["@total"].Value, 42) && Equals(saida.Parameters["@texto"].Value, "ação") && Equals(soma.Value, 15),
            $"sp_executesql: OUTPUT incorreto ({saida.Parameters["@total"].Value}; {saida.Parameters["@texto"].Value}; {soma.Value})");
    }

    var linhas = new DataTable();
    linhas.Columns.Add("id", typeof(int));
    linhas.Columns.Add("nome", typeof(string));
    linhas.Rows.Add(7, "ação");
    linhas.Rows.Add(99999, DBNull.Value);
    linhas.Rows.Add(200000, "fora");
    foreach (var (tabela, esperado) in new[] { (linhas, "3;1;200012"), (linhas.Clone(), "0;0;0") })
    {
        using var tvp = new SqlCommand("""
            SELECT CONCAT((SELECT COUNT(*) FROM @ids), ';', (SELECT COUNT(*) FROM @ids WHERE nome = N'ação'), ';',
                (SELECT ISNULL(SUM(s.v), 0) FROM dbo.sonda_rpc s JOIN @ids i ON i.id = s.id))
            """, c);
        var p = tvp.Parameters.Add("@ids", SqlDbType.Structured);
        p.TypeName = "dbo.sonda_ids";
        p.Value = tabela;
        var obtido = tvp.ExecuteScalar();
        Conferir(Equals(obtido, esperado), $"sp_executesql: TVP devolveu {obtido}, esperado {esperado}");
    }
    Console.WriteLine($"SqlClient 8.0.0: sp_executesql com índice ({busca:N2} ms contra {varredura:N2} ms), OUTPUT e TVP aprovados");
}

static double Mediana(SqlConnection conexao, string sql)
{
    var tempos = new double[9];
    for (int i = 0; i < tempos.Length; i++)
    {
        using var comando = new SqlCommand(sql, conexao);
        comando.Parameters.Add("@id", SqlDbType.Int).Value = 72000 + i;
        var inicio = System.Diagnostics.Stopwatch.StartNew();
        var v = comando.ExecuteScalar();
        tempos[i] = inicio.Elapsed.TotalMilliseconds;
        Conferir(Equals(v, 2 * (72000 + i)), $"sp_executesql: valor incorreto ({v})");
    }
    Array.Sort(tempos);
    return tempos[tempos.Length / 2];
}

static object? Consultar(DbConnection conexao, string sql)
{
    using var comando = conexao.CreateCommand();
    comando.CommandTimeout = 5;
    comando.CommandText = sql;
    return comando.ExecuteScalar();
}

static void Parametro(DbConnection conexao, string marcador, int valor)
{
    using var comando = conexao.CreateCommand();
    comando.CommandTimeout = 5;
    comando.CommandText = $"SELECT CAST({marcador} AS int)";
    var parametro = comando.CreateParameter();
    parametro.ParameterName = "@valor";
    parametro.DbType = DbType.Int32;
    parametro.Value = valor;
    comando.Parameters.Add(parametro);
    Conferir(Convert.ToInt32(comando.ExecuteScalar()) == valor, "Parâmetro devolveu valor incorreto");
}

// Os dois recursos não valem em tempdb: cada driver usa um banco descartável.
int BrokerELedger(Func<DbConnection> conectar, string nome, bool completo)
{
    string banco = $"drv_{Guid.NewGuid():N}";
    int erros = 0;
    using var conexao = conectar();
    conexao.Open();
    Linhas(conexao, $"CREATE DATABASE {banco}");
    try
    {
        Linhas(conexao, $"USE {banco}");
        foreach (var (recurso, teste) in new (string, Action<DbConnection, bool>)[] { ("Service Broker", Broker), ("Ledger", Ledger) })
        {
            try
            {
                teste(conexao, completo);
                Console.WriteLine($"{nome}: {recurso} aprovado");
            }
            catch (Exception erro)
            {
                erros++;
                Console.Error.WriteLine($"{nome}: {recurso} FALHOU: {erro.Message.Replace(senha, "[oculto]", StringComparison.Ordinal)}");
            }
        }
    }
    finally
    {
        // Conexão nova: a do teste pode ter ficado inutilizável.
        conexao.Close();
        SqlConnection.ClearAllPools();
        using var limpeza = conectar();
        limpeza.Open();
        Linhas(limpeza, "USE master");
        Linhas(limpeza, $"DROP DATABASE {banco}");
    }
    return erros;
}

static void Broker(DbConnection c, bool completo)
{
    foreach (var ddl in new[]
    {
        "CREATE MESSAGE TYPE [//drv/Texto] VALIDATION = NONE",
        "CREATE CONTRACT [//drv/Contrato] ([//drv/Texto] SENT BY INITIATOR)",
        "CREATE QUEUE dbo.FilaDestino",
        "CREATE QUEUE dbo.FilaOrigem",
        "CREATE SERVICE [//drv/Origem] ON QUEUE dbo.FilaOrigem",
        "CREATE SERVICE [//drv/Destino] ON QUEUE dbo.FilaDestino ([//drv/Contrato])",
    })
        Linhas(c, ddl);

    const string texto = "Ação: coração, maçã e pingüim às três";
    Linhas(c, """
        DECLARE @h uniqueidentifier;
        BEGIN DIALOG @h FROM SERVICE [//drv/Origem] TO SERVICE '//drv/Destino'
            ON CONTRACT [//drv/Contrato] WITH ENCRYPTION = OFF;
        SEND ON CONVERSATION @h MESSAGE TYPE [//drv/Texto] (@p0);
        """, texto);

    const string receber = "WAITFOR (RECEIVE TOP (1) conversation_handle, message_sequence_number, message_body FROM dbo.FilaDestino), TIMEOUT ";
    var recebidas = Linhas(c, receber + "3000");
    Conferir(recebidas is [[Guid h, long and 0, byte[] corpo]] && h != Guid.Empty && System.Text.Encoding.Unicode.GetString(corpo) == texto,
        $"RECEIVE devolveu {Descrever(recebidas)}");

    var relogio = System.Diagnostics.Stopwatch.StartNew();
    var vazio = Linhas(c, receber + "1000");
    Conferir(vazio.Count == 0 && relogio.ElapsedMilliseconds is >= 900 and < 4000,
        $"WAITFOR vazio: {vazio.Count} linhas em {relogio.ElapsedMilliseconds} ms");

    if (!completo)
        return;
    using var espera = c.CreateCommand();
    espera.CommandText = receber + "30000";
    espera.CommandTimeout = 40;
    relogio.Restart();
    var emExecucao = Task.Run(() => { using var r = espera.ExecuteReader(); while (r.Read()) { } });
    Conferir(!emExecucao.Wait(500), "WAITFOR longo não ficou em execução");
    espera.Cancel();
    bool interrompido = false;
    try { emExecucao.GetAwaiter().GetResult(); }
    catch (DbException) { interrompido = true; }
    Conferir(interrompido && relogio.Elapsed < TimeSpan.FromSeconds(7), $"cancelamento do WAITFOR: {relogio.ElapsedMilliseconds} ms, exceção={interrompido}");
    Conferir(Linhas(c, "SELECT @p0", 5) is [[5]], "conexão inutilizável após cancelar o WAITFOR");
}

static void Ledger(DbConnection c, bool completo)
{
    Linhas(c, "CREATE TABLE dbo.contas (id int NOT NULL PRIMARY KEY, saldo decimal(12,2) NOT NULL) WITH (LEDGER = ON (LEDGER_VIEW = dbo.contas_livro))");
    Linhas(c, "INSERT INTO dbo.contas (id, saldo) VALUES (@p0, @p1)", 1, 100.00m);
    var esperado = new List<string> { "INSERT 1 100" };
    if (completo)
    {
        Linhas(c, "INSERT INTO dbo.contas (id, saldo) VALUES (@p0, @p1)", 2, 50.00m);
        Linhas(c, "UPDATE dbo.contas SET saldo = @p0 WHERE id = @p1", 80.00m, 1);
        Linhas(c, "DELETE FROM dbo.contas WHERE id = @p0", 2);
        esperado.AddRange(["INSERT 2 50", "DELETE 1 100", "INSERT 1 80", "DELETE 2 50"]);
    }
    var livro = Linhas(c, "SELECT ledger_operation_type_desc, id, saldo FROM dbo.contas_livro")
        .Select(l => FormattableString.Invariant($"{l[0]} {l[1]} {(decimal)l[2]:0.##}")).Order().ToList();
    Conferir(livro.SequenceEqual(esperado.Order()), $"visão do Ledger: {string.Join("; ", livro)}");

    var gerado = Linhas(c, "EXEC sys.sp_generate_database_ledger_digest");
    Conferir(gerado is [[string _, ..]], $"digest não veio como texto: {Descrever(gerado)}");
    var digest = (string)gerado[0][0];
    var verificado = Linhas(c, "EXEC sys.sp_verify_database_ledger @p0", digest);
    Conferir(verificado.Count == 1, $"verificação devolveu {Descrever(verificado)}");

    // Um digest com o resumo trocado precisa ser acusado.
    var falso = System.Text.RegularExpressions.Regex.Replace(digest, "(\"hash\"\\s*:\\s*\"(?:0x)?)([0-9A-Fa-f])",
        m => m.Groups[1].Value + (m.Groups[2].Value == "0" ? "1" : "0"));
    Conferir(falso != digest, $"campo hash não encontrado no digest: {digest}");
    bool acusou = false;
    try { Linhas(c, "EXEC sys.sp_verify_database_ledger @p0", falso); }
    catch (InvalidOperationException erro) when (erro.InnerException is DbException) { acusou = true; }
    Conferir(acusou, "a verificação aceitou um digest alterado");
}

// Lê todos os resultados (erros tardios do lote aparecem) e diz qual SQL falhou.
static List<object[]> Linhas(DbConnection conexao, string sql, params object[] valores)
{
    using var comando = conexao.CreateCommand();
    comando.CommandTimeout = 30;
    comando.CommandText = conexao is OdbcConnection ? System.Text.RegularExpressions.Regex.Replace(sql, @"@p\d", "?") : sql;
    for (int i = 0; i < valores.Length; i++)
    {
        var p = comando.CreateParameter();
        p.ParameterName = $"@p{i}";
        p.Value = valores[i];
        comando.Parameters.Add(p);
    }
    try
    {
        var linhas = new List<object[]>();
        using var leitor = comando.ExecuteReader();
        do
        {
            while (leitor.Read())
            {
                var linha = new object[leitor.FieldCount];
                leitor.GetValues(linha);
                linhas.Add(linha);
            }
        } while (leitor.NextResult());
        return linhas;
    }
    catch (DbException erro)
    {
        throw new InvalidOperationException($"{erro.Message} | SQL: {sql}", erro);
    }
}

static string Descrever(List<object[]> linhas) =>
    $"{linhas.Count} linhas " + string.Join("; ", linhas.Select(l => string.Join(", ", l.Select(v => $"{v} ({v.GetType().Name})"))));

static void Conferir(bool condicao, string mensagem)
{
    if (!condicao)
        throw new InvalidOperationException(mensagem);
}
