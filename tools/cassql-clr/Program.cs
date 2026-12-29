using System.Collections;
using System.Data;
using System.Reflection;
using System.Runtime.Loader;
using System.Text;

static class Program
{
    private const int Version = 3;

    static int Main(string[] args)
    {
        var wire = new Wire(Console.OpenStandardInput(), Console.OpenStandardOutput());
        Console.SetOut(TextWriter.Null);
        Console.SetError(TextWriter.Null);
        try
        {
            Sandbox.Enter(args);
            Sandbox.Prove(args);
            wire.Send(Frame.Hello, w => w.Write(Version));
        }
        catch (Exception error)
        {
            Failure(wire, 6522, error);
            return 1;
        }

        UserAssemblies? assemblies = null;
        while (true)
        {
            try
            {
                var (frame, input) = wire.Read();
                using (input)
                {
                    switch (frame)
                    {
                        case Frame.Inspect:
                            var image = Wire.Blob(input, 20 * 1024 * 1024);
                            Wire.End(input);
                            wire.Send(Frame.Result, w => Inspection.Write(image, w));
                            break;
                        case Frame.Load:
                            if (assemblies != null) throw new InvalidDataException("O auxiliar já tem assemblies.");
                            var images = Wire.Array(input, 256, r => Wire.Blob(r, 20 * 1024 * 1024));
                            Wire.End(input);
                            assemblies = new(images);
                            Sandbox.Seal();
                            wire.Send(Frame.Result, _ => { });
                            break;
                        case Frame.Call when assemblies != null:
                            new Invocation(wire, assemblies).Call(input);
                            break;
                        case Frame.Udt when assemblies != null:
                            Udt.Call(wire, assemblies, input);
                            break;
                        default: throw new InvalidDataException("Quadro fora da sequência CLR.");
                    }
                }
            }
            catch (EndOfStreamException) { return 0; }
            catch (Exception caught)
            {
                var error = caught is TargetInvocationException { InnerException: { } inner } ? inner : caught;
                Failure(wire, ErrorNumber(error), error);
                return 1;
            }
        }
    }

    internal static int ErrorNumber(Exception error) => error switch
    {
        UdtException udt => udt.Number,
        OutOfMemoryException => 6532,
        _ => 6522,
    };

    private static void Failure(Wire wire, int number, Exception error)
    {
        wire.Send(Frame.Error, w => WriteFailure(w, number, error));
    }

    internal static void WriteFailure(BinaryWriter w, int number, Exception error)
    {
        w.Write(number);
        Wire.String(w, error.GetType().FullName ?? "Exception");
        string message = error.Message;
        if (message.Length > 4000) message = message[..4000];
        Wire.String(w, string.Concat(message.EnumerateRunes().Select(rune => rune.ToString())));
    }
}

sealed class UserAssemblies : AssemblyLoadContext
{
    private readonly Dictionary<string, (AssemblyName Identity, byte[] Bytes)> images = new(StringComparer.OrdinalIgnoreCase);
    private readonly Assembly shim;
    public Assembly MainAssembly { get; }
    private static readonly HashSet<string> Framework = ((string)AppContext.GetData("TRUSTED_PLATFORM_ASSEMBLIES")!)
        .Split(Path.PathSeparator).Where(p => Path.GetDirectoryName(p) == Path.GetDirectoryName(typeof(object).Assembly.Location))
        .Select(p => Path.GetFileNameWithoutExtension(p)!).ToHashSet(StringComparer.OrdinalIgnoreCase);

    internal static bool IsFramework(string name) => Framework.Contains(name)
        || name.Equals("mscorlib", StringComparison.OrdinalIgnoreCase) || name.Equals("System.Data", StringComparison.OrdinalIgnoreCase);

    public UserAssemblies(byte[][] bundle)
    {
        if (bundle.Length == 0) throw new InvalidDataException("Nenhum assembly enviado.");
        shim = LoadFromAssemblyPath(Path.Combine(AppContext.BaseDirectory, "shim", "System.Data.dll"));
        if (shim.GetName().FullName != "System.Data, Version=4.0.0.0, Culture=neutral, PublicKeyToken=b77a5c561934e089")
            throw new InvalidDataException("Identidade inesperada do System.Data do CLR.");
        string? main = null;
        foreach (var image in bundle)
        {
            using var pe = new System.Reflection.PortableExecutable.PEReader(new MemoryStream(image, writable: false));
            if (!pe.HasMetadata || pe.PEHeaders.CorHeader is not { } header || (header.Flags & System.Reflection.PortableExecutable.CorFlags.ILOnly) == 0)
                throw new BadImageFormatException("O CLR aceita somente assemblies IL gerenciados.");
            var md = System.Reflection.Metadata.PEReaderExtensions.GetMetadataReader(pe);
            var definition = md.GetAssemblyDefinition();
            var name = md.GetString(definition.Name);
            if (md.MethodDefinitions.Any(h => (md.GetMethodDefinition(h).Attributes & MethodAttributes.PinvokeImpl) != 0))
                throw new BadImageFormatException($"DllImport não é suportado em assemblies CLR ({name}).");
            if (Framework.Contains(name) || name.Equals("System.Data", StringComparison.OrdinalIgnoreCase) || name.Equals("cassql-clr", StringComparison.OrdinalIgnoreCase))
                throw new BadImageFormatException("Nome de assembly reservado.");
            var identity = new AssemblyName { Name = name, Version = definition.Version, CultureName = md.GetString(definition.Culture) };
            if (!definition.PublicKey.IsNil) identity.SetPublicKey(md.GetBlobBytes(definition.PublicKey));
            if (!images.TryAdd(name, (identity, image))) throw new BadImageFormatException("Nome de assembly duplicado.");
            main ??= name;
        }
        // A carga é toda antes da primeira chamada, porque no Linux a memória que ela usa será bloqueada depois.
        foreach (var image in images.Values) LoadFromAssemblyName(image.Identity);
        MainAssembly = LoadFromAssemblyName(images[main!].Identity);
    }

    protected override Assembly? Load(AssemblyName name)
    {
        if (name.Name == null) throw new FileNotFoundException();
        if (name.Name.Equals("System.Data", StringComparison.OrdinalIgnoreCase)) return shim;
        if (Framework.Contains(name.Name) || name.Name.Equals("mscorlib", StringComparison.OrdinalIgnoreCase)) return null;
        if (!images.TryGetValue(name.Name, out var image) || name.Version != image.Identity.Version
            || !string.Equals(name.CultureName ?? "", image.Identity.CultureName ?? "", StringComparison.OrdinalIgnoreCase)
            || !(name.GetPublicKeyToken() ?? []).AsSpan().SequenceEqual(image.Identity.GetPublicKeyToken() ?? []))
            throw new FileNotFoundException($"Dependência CLR ausente: {name.FullName}.");
        return LoadFromStream(new MemoryStream(image.Bytes, writable: false));
    }

    protected override nint LoadUnmanagedDll(string unmanagedDllName) => throw new DllNotFoundException("Biblioteca nativa não permitida no CLR.");
    public Type Context => shim.GetType("Microsoft.SqlServer.Server.SqlContext", throwOnError: true)!;
    public ConstructorInfo ExceptionConstructor => shim.GetType("System.Data.SqlClient.SqlException", throwOnError: true)!
        .GetConstructor(BindingFlags.NonPublic | BindingFlags.Instance, null, [typeof(int), typeof(string)], null)!;
}

sealed class Invocation(Wire wire, UserAssemblies assemblies)
{
    private const BindingFlags MethodFlags = BindingFlags.Public | BindingFlags.Static | BindingFlags.DeclaredOnly;
    private Kind[]? pipeColumns;
    private bool allowExecute, allowPipe;
    private bool contextBusy;
    private readonly int ownerThread = Environment.CurrentManagedThreadId;
    private bool active;
    private readonly Dictionary<Type, Udt?> udts = [];

    private Udt? UdtFor(Type managed, Kind kind)
    {
        if (kind != Kind.Bytes) return null;
        if (!udts.TryGetValue(managed, out var udt)) udts[managed] = udt = Udt.For(managed, assemblies.MainAssembly, assemblies.Context.Assembly);
        return udt;
    }

    private bool Supports(Type managed, Kind kind) => UdtFor(managed, kind) != null || Values.Supports(managed, kind);
    private object? ToClr(Value value, Type managed, Kind kind) => UdtFor(managed, kind) is { } udt ? udt.Read(value) : Values.ToClr(value, managed, kind);
    private Value FromClr(object? value, Type managed, Kind kind) => UdtFor(managed, kind) is { } udt ? udt.Write(value) : Values.FromClr(value, kind);

    public void Call(BinaryReader input)
    {
        byte mode = input.ReadByte();
        string typeName = Wire.String(input, 4096);
        string methodName = Wire.String(input, 4096);
        Kind[] arguments = Wire.Array(input, 4096, Wire.Type);
        Kind[] results = Wire.Array(input, 4096, Wire.Type);
        byte[] directions = Wire.Blob(input, 4096);
        var type = assemblies.MainAssembly.GetType(typeName, throwOnError: true)!;
        int trigger = 0;
        bool[] updated = [];
        if (mode == 4)
        {
            trigger = input.ReadByte();
            updated = Wire.Array(input, 4096, r => r.ReadBoolean());
        }
        var bind = assemblies.Context.GetMethod("Bind", BindingFlags.Static | BindingFlags.NonPublic)!;
        bool procedural = mode is 2 or 4;
        allowPipe = procedural;
        var method = mode == 5 ? null : Resolve(type, methodName, arguments, directions);
        var attribute = method?.CustomAttributes.FirstOrDefault(a => a.AttributeType.FullName == "Microsoft.SqlServer.Server.SqlFunctionAttribute" && a.AttributeType.Assembly == assemblies.Context.Assembly);
        allowExecute = procedural || attribute?.NamedArguments.Any(a => a.MemberName == "DataAccess" && a.TypedValue.Value is 1) == true;
        if (mode != 5) bind.Invoke(null, [(Func<string, int, object[][], IEnumerable<object[]>>)Execute, (Action<int, object[]>)Send, trigger, updated]);
        active = true;
        try
        {
            switch (mode)
            {
                case 1:
                    var batch = Wire.Array(input, Wire.Block, Wire.Row);
                    Wire.End(input);
                    if (!Supports(method!.ReturnType, results.Single())) throw new InvalidCastException("Tipo de retorno incompatível.");
                    var scalar = new List<Value>(batch.Length);
                    Exception? failure = null;
                    foreach (var item in batch)
                    {
                        try { scalar.Add(FromClr(method.Invoke(null, Convert(method, arguments, item, directions)), method.ReturnType, results[0])); }
                        catch (Exception error)
                        {
                            failure = error is TargetInvocationException { InnerException: { } inner } ? inner : error;
                            break;
                        }
                    }
                    CheckContext();
                    wire.Send(Frame.Result, w =>
                    {
                        Wire.Row(w, scalar.ToArray());
                        if (failure != null) Program.WriteFailure(w, Program.ErrorNumber(failure), failure);
                    });
                    break;
                case 2:
                    var row = Wire.Row(input);
                    Wire.End(input);
                    if (method!.ReturnType != typeof(void) && method.ReturnType != typeof(int)) throw new InvalidCastException("A procedure deve retornar void ou int.");
                    var parameters = Convert(method, arguments, row, directions);
                    int status = (int?)method.Invoke(null, parameters) ?? 0;
                    CheckContext();
                    wire.Send(Frame.Result, w =>
                    {
                        w.Write(status);
                        w.Write(directions.Count(d => d == 1));
                        for (int i = 0; i < directions.Length; i++)
                            if (directions[i] == 1) { w.Write(i); Wire.WriteValue(w, FromClr(parameters[i], method.GetParameters()[i].ParameterType.GetElementType()!, arguments[i])); }
                    });
                    break;
                case 3:
                    var table = Wire.Row(input);
                    Wire.End(input);
                    string fillName = (string?)attribute?.NamedArguments.FirstOrDefault(a => a.MemberName == "FillRowMethodName").TypedValue.Value
                        ?? throw new InvalidOperationException("Preencha FillRowMethodName na função de tabela.");
                    Table(type, method!, fillName, arguments, results, table);
                    break;
                case 4:
                    Wire.End(input);
                    if (trigger is < 1 or > 3 || method!.ReturnType != typeof(void)) throw new InvalidOperationException("Gatilho CLR inválido.");
                    method.Invoke(null, null);
                    CheckContext();
                    wire.Send(Frame.Result, _ => { });
                    break;
                case 5:
                    Wire.End(input);
                    Aggregate(type, arguments, results.Single());
                    break;
                default: throw new InvalidDataException("Modo CLR inválido.");
            }
        }
        finally { active = false; if (mode != 5) bind.Invoke(null, [null, null, 0, Array.Empty<bool>()]); }
    }

    private MethodInfo Resolve(Type type, string name, Kind[] kinds, byte[] directions) => type.GetMethods(MethodFlags).Single(m =>
        m.Name == name && !m.ContainsGenericParameters && m.GetParameters() is { } p && p.Length == kinds.Length && p.Length == directions.Length
        && p.Select((x, i) => x.ParameterType.IsByRef == (directions[i] == 1)
            && Supports(x.ParameterType.GetElementType() ?? x.ParameterType, kinds[i])).All(match => match));

    private object?[] Convert(MethodInfo method, Kind[] kinds, Value[] values, byte[] directions)
    {
        if (values.Length != kinds.Length) throw new InvalidDataException("Quantidade de argumentos incompatível.");
        return method.GetParameters().Select((p, i) => p.IsOut && directions[i] == 1 ? null
            : ToClr(values[i], p.ParameterType.GetElementType() ?? p.ParameterType, kinds[i])).ToArray();
    }

    private void Table(Type type, MethodInfo method, string fillName, Kind[] args, Kind[] result, Value[] row)
    {
        var fill = type.GetMethods(MethodFlags).Single(m => m.Name == fillName && !m.ContainsGenericParameters && m.ReturnType == typeof(void)
            && m.GetParameters() is { } p && p.Length == result.Length + 1 && !p[0].ParameterType.IsByRef
            && p.Skip(1).Select((x, i) => x.IsOut && x.ParameterType.IsByRef && Supports(x.ParameterType.GetElementType()!, result[i])).All(match => match));
        var sequence = method.Invoke(null, Convert(method, args, row, new byte[args.Length])) as IEnumerable
            ?? throw new InvalidCastException("Função de tabela deve retornar IEnumerable.");
        List<Value[]> rows = new(Wire.Block);
        long estimate = 0;
        foreach (var item in sequence)
        {
            var p = new object?[result.Length + 1];
            p[0] = item;
            fill.Invoke(null, p);
            var values = result.Select((kind, i) => FromClr(p[i + 1], fill.GetParameters()[i + 1].ParameterType.GetElementType()!, kind)).ToArray();
            long size = values.Sum(v => v.Data switch { string text => 32L + 2L * text.Length, byte[] bytes => 32L + bytes.Length, _ => 32L });
            if (rows.Count == Wire.Block || (rows.Count != 0 && estimate + size >= Wire.Max / 2)) { FlushRows(rows); estimate = 0; }
            rows.Add(values);
            estimate += size;
        }
        if (rows.Count != 0) FlushRows(rows);
        CheckContext();
        wire.Send(Frame.Result, _ => { });
    }

    private void FlushRows(List<Value[]> rows)
    {
        wire.Send(Frame.Rows, w => { w.Write((byte)4); w.Write(rows.Count); foreach (var row in rows) Wire.Row(w, row); });
        rows.Clear();
    }

    private void Aggregate(Type type, Kind[] args, Kind result)
    {
        if (!type.CustomAttributes.Any(a => a.AttributeType.FullName == "Microsoft.SqlServer.Server.SqlUserDefinedAggregateAttribute" && a.AttributeType.Assembly == assemblies.Context.Assembly))
            throw new InvalidOperationException("Falta SqlUserDefinedAggregateAttribute.");
        const BindingFlags flags = BindingFlags.Instance | BindingFlags.Public | BindingFlags.DeclaredOnly;
        var init = type.GetMethod("Init", flags, Type.EmptyTypes)!;
        var merge = type.GetMethod("Merge", flags, [type])!;
        var terminate = type.GetMethod("Terminate", flags, Type.EmptyTypes)!;
        var accumulate = type.GetMethods(flags).Single(m => m.Name == "Accumulate" && !m.ContainsGenericParameters && m.ReturnType == typeof(void)
            && m.GetParameters() is { } p && p.Length == args.Length && p.Select((x, i) => Supports(x.ParameterType, args[i])).All(match => match));
        if (init.ReturnType != typeof(void) || merge.ReturnType != typeof(void) || !Supports(terminate.ReturnType, result))
            throw new InvalidOperationException("Assinatura de agregado incompatível.");
        Dictionary<uint, object> groups = [];
        while (true)
        {
            wire.Send(Frame.Result, _ => { });
            var (frame, input) = wire.Read();
            using (input)
            {
                if (frame != Frame.Rows) throw new InvalidDataException("Esperado passo do agregado.");
                byte op = input.ReadByte();
                if (op == 4)
                {
                    Wire.End(input);
                    if (groups.Count != 0) throw new InvalidOperationException("Agregado com grupos em aberto.");
                    wire.Send(Frame.Result, _ => { });
                    return;
                }
                uint id = input.ReadUInt32();
                switch (op)
                {
                    case 0:
                        Wire.End(input);
                        object group = Activator.CreateInstance(type)!;
                        init.Invoke(group, null);
                        groups.Add(id, group);
                        break;
                    case 1:
                        var rows = Wire.Array(input, Wire.Block, Wire.Row);
                        Wire.End(input);
                        foreach (var row in rows) accumulate.Invoke(groups[id], Convert(accumulate, args, row, new byte[args.Length]));
                        break;
                    case 2:
                        uint source = input.ReadUInt32();
                        Wire.End(input);
                        if (source == id) throw new InvalidDataException("Merge com o próprio grupo.");
                        merge.Invoke(groups[id], [groups[source]]);
                        groups.Remove(source);
                        break;
                    case 3:
                        Wire.End(input);
                        var value = FromClr(terminate.Invoke(groups[id], null), terminate.ReturnType, result);
                        groups.Remove(id);
                        wire.Send(Frame.Rows, w => { w.Write(id); Wire.WriteValue(w, value); });
                        break;
                    default: throw new InvalidDataException("Passo de agregado inválido.");
                }
            }
        }
    }

    private void CheckContext()
    {
        if (pipeColumns != null || contextBusy) throw new InvalidOperationException("Resultado ou leitor ainda aberto no CLR.");
    }

    private void Send(int op, object[] items)
    {
        if (!active || Environment.CurrentManagedThreadId != ownerThread || !allowPipe)
            throw new InvalidOperationException("SqlPipe só está disponível na chamada de procedures e gatilhos.");
        if (op == 0) { wire.Send(Frame.Message, w => Wire.String(w, (string)items[0])); return; }
        Kind[]? opening = null;
        wire.Send(Frame.Rows, w =>
        {
            w.Write((byte)(op - 1));
            if (op == 1)
            {
                var columns = items.Cast<object[]>().ToArray();
                opening = columns.Select(c => SqlKind((int)c[1])).ToArray();
                w.Write(columns.Length);
                foreach (var column in columns)
                {
                    Wire.String(w, (string)column[0]);
                    w.Write((int)column[1]);
                    w.Write((int)column[2]);
                    w.Write((byte)column[3]);
                    w.Write((byte)column[4]);
                }
            }
            else if (op == 2) Wire.Row(w, items.Select((v, i) => Values.FromClr(v, pipeColumns![i])).ToArray());
        });
        if (op == 1) pipeColumns = opening;
        if (op == 3) pipeColumns = null;
    }

    private IEnumerable<object[]> Execute(string sql, int commandType, object[][] parameters)
    {
        if (!active || Environment.CurrentManagedThreadId != ownerThread || !allowExecute || contextBusy || pipeColumns != null)
            throw new InvalidOperationException("A rotina não pode abrir um resultado de contexto.");
        wire.Send(Frame.Execute, w =>
        {
            Wire.String(w, sql);
            w.Write(commandType);
            w.Write(parameters.Length);
            foreach (var p in parameters)
            {
                Wire.String(w, (string)p[0]);
                w.Write((int)p[1]); w.Write((int)p[2]); w.Write((int)p[3]); w.Write((byte)p[4]); w.Write((byte)p[5]);
                Wire.WriteValue(w, Values.FromClr(p[6], (int)p[2] < 0 ? Kind.Null : SqlKind((int)p[2])));
            }
        });
        contextBusy = true;
        while (true)
        {
            var (frame, input) = wire.Read();
            using (input)
            {
                if (frame == Frame.Error)
                {
                    int number = input.ReadInt32();
                    string message = Wire.String(input);
                    Wire.End(input);
                    contextBusy = false;
                    throw (Exception)assemblies.ExceptionConstructor.Invoke([number, message]);
                }
                if (frame != Frame.Rows) throw new InvalidDataException("Esperado resultado da conexão de contexto.");
                byte op = input.ReadByte();
                object[] item = op switch
                {
                    0 => [0, Wire.Array(input, 4096, r => new object[] { Wire.String(r, 8192), r.ReadInt32() })],
                    1 => [1, Wire.Array(input, Wire.Block, r => Wire.Row(r).Select(Values.ToObject).ToArray())],
                    2 => [2],
                    3 => [3, input.ReadInt32(), Wire.Array(input, 4096, r => new object[] { r.ReadInt32(), Values.ToObject(Wire.ReadValue(r)) })],
                    _ => throw new InvalidDataException("Resultado de contexto inválido.")
                };
                Wire.End(input);
                if (op == 3) contextBusy = false;
                yield return item;
                if (op == 3) yield break;
                wire.Send(Frame.Rows, w => w.Write((byte)5));
            }
        }
    }

    private static Kind SqlKind(int type) => (SqlDbType)type switch
    {
        SqlDbType.Bit => Kind.Bit, SqlDbType.TinyInt => Kind.Tiny, SqlDbType.SmallInt => Kind.Small, SqlDbType.Int => Kind.Int, SqlDbType.BigInt => Kind.Big,
        SqlDbType.Real => Kind.Real, SqlDbType.Float => Kind.Float, SqlDbType.Decimal => Kind.Decimal, SqlDbType.Money or SqlDbType.SmallMoney => Kind.Money,
        SqlDbType.NChar or SqlDbType.NVarChar or SqlDbType.VarChar or SqlDbType.Char or SqlDbType.Text or SqlDbType.NText => Kind.Text,
        SqlDbType.Binary or SqlDbType.VarBinary or SqlDbType.Image or SqlDbType.Timestamp => Kind.Bytes, SqlDbType.Date => Kind.Date,
        SqlDbType.DateTime or SqlDbType.SmallDateTime => Kind.LegacyDateTime, SqlDbType.DateTime2 => Kind.DateTime, SqlDbType.Time => Kind.Time,
        SqlDbType.DateTimeOffset => Kind.Offset, SqlDbType.UniqueIdentifier => Kind.Guid, SqlDbType.Xml => Kind.Xml,
        _ => throw new InvalidCastException("SqlDbType não suportado pelo CLR.")
    };
}
