using Microsoft.Data.SqlClient;
using Microsoft.SqlServer.Management.Common;
using Microsoft.SqlServer.Management.Smo;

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
var configuracao = new SqlConnectionStringBuilder
{
    DataSource = $"tcp:{host},{destino.Port}", InitialCatalog = "tempdb", UserID = "sa", Password = senha,
    Encrypt = SqlConnectionEncryptOption.Optional, TrustServerCertificate = true,
    ConnectTimeout = 5, ConnectRetryCount = 0,
};
try
{
    using var conexao = new SqlConnection(configuracao.ConnectionString);
    conexao.Open();
    using var comando = conexao.CreateCommand();
    comando.CommandTimeout = 5;
    string tabela = $"PoolProbe_{Guid.NewGuid():N}";
    comando.CommandText = $"CREATE TABLE dbo.[{tabela}] (id int NOT NULL PRIMARY KEY, descricao nvarchar(40) NULL)";
    comando.ExecuteNonQuery();
    var contexto = new ServerConnection(conexao) { StatementTimeout = 15 };
    try
    {
        var servidor = new Server(contexto);
        var objeto = servidor.Databases["tempdb"]?.Tables[tabela, "dbo"]
            ?? throw new InvalidOperationException("SMO não listou a tabela de teste");
        var script = string.Join('\n', objeto.Script().Cast<string>());
        if (!script.Contains($"CREATE TABLE [dbo].[{tabela}]", StringComparison.OrdinalIgnoreCase)
            || !script.Contains("[descricao]", StringComparison.OrdinalIgnoreCase))
            throw new InvalidOperationException("SMO gerou um script incompleto");
        Console.WriteLine("SMO 181.48.0: listagem e script aprovados");
    }
    finally
    {
        if (conexao.State != System.Data.ConnectionState.Open)
            conexao.Open();
        comando.CommandText = $"DROP TABLE dbo.[{tabela}]";
        comando.ExecuteNonQuery();
        contexto.Disconnect();
    }
    return 0;
}
catch (Exception erro)
{
    Console.Error.WriteLine(erro.GetBaseException().Message.Replace(senha, "[oculto]", StringComparison.Ordinal));
    return 1;
}
