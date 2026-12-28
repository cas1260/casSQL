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

    foreach (int versao in new[] { 17, 18 })
    {
        var odbc = new OdbcConnectionStringBuilder
        {
            Driver = $"ODBC Driver {versao} for SQL Server",
            ["Server"] = servidor, ["Database"] = "tempdb", ["UID"] = "sa", ["PWD"] = senha,
            ["Encrypt"] = "no", ["TrustServerCertificate"] = "yes",
        };
        await Verificar(() => new OdbcConnection(odbc.ConnectionString), $"ODBC {versao}", "?");
    }
    return 0;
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

static void Conferir(bool condicao, string mensagem)
{
    if (!condicao)
        throw new InvalidOperationException(mensagem);
}
