using System.Collections;
using System.Data;
using System.Data.SqlClient;
using System.Data.SqlTypes;
using Microsoft.SqlServer.Server;

[System.Serializable]
[SqlUserDefinedType(Format.Native, IsByteOrdered = true, ValidationMethodName = nameof(Valido))]
public struct Ponto : INullable
{
    private bool nulo;
    public int X { get; set; }
    public int Y;
    public bool IsNull => nulo;
    public static Ponto Null => new Ponto { nulo = true };

    [SqlMethod(OnNullCall = false)]
    public static Ponto Parse(SqlString texto)
    {
        if (texto.IsNull) return Null;
        var partes = texto.Value.Split(',');
        if (partes.Length != 2) throw new System.FormatException("Use X,Y.");
        var cultura = System.Globalization.CultureInfo.InvariantCulture;
        return De(int.Parse(partes[0], cultura), int.Parse(partes[1], cultura));
    }

    public static Ponto De(int x, int y)
    {
        var ponto = new Ponto { X = x, Y = y };
        if (!ponto.Valido()) throw new System.ArgumentOutOfRangeException(nameof(y));
        return ponto;
    }

    private bool Valido() => Y >= 0;
    public override string ToString() => IsNull ? "NULL" : System.FormattableString.Invariant($"{X},{Y}");
    public Ponto Deslocado(int dx) => De(checked(X + dx), Y);

    [SqlMethod(IsMutator = true)]
    public void Mover(int dx) => X = checked(X + dx);
}

[SqlUserDefinedType(Format.UserDefined, MaxByteSize = 4, IsFixedLength = true)]
public struct Contador : INullable, IBinarySerialize
{
    public int Valor;
    public bool IsNull { get; private set; }
    public static Contador Null => new Contador { IsNull = true };
    public static Contador Parse(SqlString texto) => texto.IsNull ? Null : new Contador { Valor = int.Parse(texto.Value, System.Globalization.CultureInfo.InvariantCulture) };
    public override string ToString() => Valor.ToString(System.Globalization.CultureInfo.InvariantCulture);
    public void Read(System.IO.BinaryReader reader) => Valor = reader.ReadInt32();
    public void Write(System.IO.BinaryWriter writer) => writer.Write(Valor);
}

public static class Funcoes
{
    [SqlFunction(DataAccess = DataAccessKind.Read)]
    public static SqlInt32 ContarAte(SqlInt32 n)
    {
        using (var conexao = new SqlConnection("context connection=true"))
        using (var comando = new SqlCommand("SELECT (SELECT COUNT(*) FROM dbo.vendas WHERE valor <= @n)", conexao))
        {
            comando.Parameters.AddWithValue("@n", n.Value);
            conexao.Open();
            return (int)comando.ExecuteScalar();
        }
    }

    public static SqlInt32 Dobro(SqlInt32 n) => n.IsNull ? SqlInt32.Null : n * 2;

    public static SqlString Saudacao(SqlString nome) =>
        nome.IsNull ? SqlString.Null : new SqlString("Olá, " + nome.Value);

    [SqlFunction(FillRowMethodName = "PreencherNumero")]
    public static IEnumerable Numeros(SqlInt32 n)
    {
        for (var i = 1; !n.IsNull && i <= n.Value; i++) yield return i;
    }

    public static void PreencherNumero(object item, out SqlInt32 valor) => valor = (int)item;

    public static Ponto EcoPonto(Ponto p) => p;
    public static Contador EcoContador(Contador c) => c;

    [SqlFunction(FillRowMethodName = "PreencherPonto")]
    public static IEnumerable Pontos(SqlInt32 n)
    {
        for (var i = 1; !n.IsNull && i <= n.Value; i++) yield return i;
    }

    public static void PreencherPonto(object item, out SqlInt32 id, out Ponto p)
    {
        var i = (int)item;
        id = i;
        p = Ponto.De(i, i * 2);
    }

    public static SqlInt32 Falhar(SqlInt32 n) => throw new System.InvalidOperationException("falha proposital " + n.Value);
}

public static class Limites
{
    public static SqlInt32 Girar(SqlInt32 n)
    {
        while (true) { }
    }
}

public static class Memoria
{
    public static SqlInt32 Encher(SqlInt32 n)
    {
        var blocos = new System.Collections.Generic.List<byte[]>();
        while (true) blocos.Add(new byte[16 * 1024 * 1024]);
    }
}

#if NET10_0_OR_GREATER
public static class LimitesMac
{
    public static int MemoriaNativa(int mib)
    {
        int bytes = checked(mib * 1024 * 1024);
        var ponteiro = System.Runtime.InteropServices.Marshal.AllocHGlobal(bytes);
        try
        {
            for (int i = 0; i < bytes; i += System.Environment.SystemPageSize)
                System.Runtime.InteropServices.Marshal.WriteByte(ponteiro, i, 1);
            System.Threading.Thread.Sleep(2000);
            return mib;
        }
        finally { System.Runtime.InteropServices.Marshal.FreeHGlobal(ponteiro); }
    }

    public static int Threads(int total)
    {
        using var parar = new System.Threading.ManualResetEvent(false);
        var threads = new System.Collections.Generic.List<System.Threading.Thread>();
        try
        {
            for (int i = 0; i < total; i++)
            {
                var thread = new System.Threading.Thread(() => parar.WaitOne());
                thread.Start();
                threads.Add(thread);
            }
            System.Threading.Thread.Sleep(2000);
            return threads.Count;
        }
        finally { parar.Set(); foreach (var thread in threads) thread.Join(); }
    }
}
#endif

public static class Isolamento
{
    /// Devolve "OK" se a ação funcionou, ou o nome da exceção recebida.
    public static SqlString Tentar(SqlString acao, SqlString alvo)
    {
        try
        {
            switch (acao.Value)
            {
                case "ler": System.IO.File.ReadAllBytes(alvo.Value); break;
                case "gravar": System.IO.File.WriteAllText(alvo.Value, "invadido"); break;
                case "tcp":
                    using (var cliente = new System.Net.Sockets.TcpClient())
                    {
                        if (!cliente.ConnectAsync("127.0.0.1", int.Parse(alvo.Value)).Wait(3000)) return "System.TimeoutException";
                    }
                    break;
                case "processo":
                    var inicio = new System.Diagnostics.ProcessStartInfo(alvo.Value, "/c exit 0") { UseShellExecute = false };
                    using (var processo = System.Diagnostics.Process.Start(inicio)) processo.WaitForExit(3000);
                    break;
                default: return "acao desconhecida";
            }
            return "OK";
        }
        catch (System.Exception e)
        {
            while (e is System.AggregateException) e = e.InnerException;
            return e.GetType().FullName;
        }
    }
}

public static class Procedimentos
{
    [SqlProcedure]
    public static void Enviar(SqlInt32 n, out SqlInt32 total)
    {
        SqlContext.Pipe.Send("enviando " + n.Value);
        var linha = new SqlDataRecord(new SqlMetaData("id", SqlDbType.Int), new SqlMetaData("nome", SqlDbType.NVarChar, 20));
        SqlContext.Pipe.SendResultsStart(linha);
        for (var i = 1; i <= n.Value; i++)
        {
            linha.SetInt32(0, i);
            linha.SetString(1, "item " + i);
            SqlContext.Pipe.SendResultsRow(linha);
        }
        SqlContext.Pipe.SendResultsEnd();
        total = n;
    }

    [SqlProcedure]
    public static void MoverPonto(Ponto p, SqlInt32 dx, out Ponto saida) =>
        saida = p.IsNull || dx.IsNull ? Ponto.Null : p.Deslocado(dx.Value);

    [SqlProcedure]
    public static void Somar(out SqlInt32 soma)
    {
        using (var conexao = new SqlConnection("context connection=true"))
        using (var comando = new SqlCommand("SELECT SUM(valor) FROM dbo.vendas", conexao))
        {
            conexao.Open();
            soma = (int)comando.ExecuteScalar();
        }
    }

    [SqlProcedure]
    public static void DeixarAberta(out SqlInt32 valor)
    {
        using (var conexao = new SqlConnection("context connection=true"))
        using (var comando = new SqlCommand("BEGIN TRAN", conexao))
        {
            conexao.Open();
            comando.ExecuteNonQuery();
            valor = 7;
        }
    }
}

public static class Gatilhos
{
    [SqlTrigger]
    public static void Registrar()
    {
        using (var conexao = new SqlConnection("context connection=true"))
        using (var comando = new SqlCommand("INSERT INTO dbo.registro (acao, id, v) SELECT @acao, id, v FROM inserted", conexao))
        {
            comando.Parameters.AddWithValue("@acao", SqlContext.TriggerContext.TriggerAction.ToString());
            conexao.Open();
            comando.ExecuteNonQuery();
        }
    }

    [SqlTrigger]
    public static void Recusar() => throw new System.InvalidOperationException("recusado pelo gatilho");
}

[System.Serializable]
[SqlUserDefinedAggregate(Format.Native)]
public struct Soma
{
    private int total;
    public void Init() => total = 0;
    public void Accumulate(SqlInt32 v) { if (!v.IsNull) total += v.Value; }
    public void Merge(Soma outra) => total += outra.total;
    public SqlInt32 Terminate() => total;
}

[System.Serializable]
[SqlUserDefinedAggregate(Format.Native)]
public struct UltimoPonto
{
    private int x;
    private int y;
    private bool tem;
    public void Init() => tem = false;
    public void Accumulate(Ponto p) { if (!p.IsNull) { x = p.X; y = p.Y; tem = true; } }
    public void Merge(UltimoPonto outro) { if (outro.tem) { x = outro.x; y = outro.y; tem = true; } }
    public Ponto Terminate() => tem ? Ponto.De(x, y) : Ponto.Null;
}
