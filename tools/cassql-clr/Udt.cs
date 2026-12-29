using System.Data.SqlTypes;
using System.Reflection;

enum UdtOp : byte { Inspect, Parse, Text, Validate, Get, Invoke, Mutate, Set, Static, Member }

sealed class UdtException(int number, string message) : Exception(message)
{
    public int Number { get; } = number;
}

sealed class Udt
{
    private const int MaxInline = 8000;
    private const int MaxWire = Wire.Max - 32;
    private const BindingFlags Instance = BindingFlags.Public | BindingFlags.Instance | BindingFlags.DeclaredOnly;
    private const BindingFlags Static = BindingFlags.Public | BindingFlags.Static | BindingFlags.DeclaredOnly;
    private const string Namespace = "Microsoft.SqlServer.Server.";
    private readonly Type type;
    private readonly Assembly shim;
    private readonly MethodInfo parse, text;
    private readonly MemberInfo nullMember;
    private readonly MethodInfo? validate, read, write;
    private readonly UdtNative? native;
    private readonly int maximum;
    private readonly bool fixedLength, byteOrdered;

    private Udt(Type type, Assembly shim)
    {
        this.type = type;
        this.shim = shim;
        if (!type.IsVisible || type.IsAbstract || type.IsGenericType || !typeof(INullable).IsAssignableFrom(type) ||
            (!type.IsValueType && type.GetConstructor(Type.EmptyTypes) == null))
            throw Invalid("o tipo deve ser público, concreto, não genérico, implementar INullable e ter construtor público sem argumentos");
        if (type.GetFields(Static | BindingFlags.NonPublic).Any(field => !field.IsInitOnly && !field.IsLiteral))
            throw Invalid("o tipo possui campo estático mutável");
        var attribute = Attribute(type, "SqlUserDefinedTypeAttribute") ?? throw Invalid("falta SqlUserDefinedTypeAttribute");
        parse = type.GetMethod("Parse", Static, [typeof(SqlString)]) ?? throw Invalid("falta Parse(SqlString) público e estático");
        text = type.GetMethod("ToString", Instance, Type.EmptyTypes) ?? throw Invalid("falta ToString() público");
        nullMember = (MemberInfo?)type.GetProperty("Null", Static, null, type, Type.EmptyTypes, null) ??
            type.GetField("Null", Static) ?? throw Invalid("falta propriedade ou campo público estático Null");
        if (parse.ReturnType != type || parse.ContainsGenericParameters || text.ReturnType != typeof(string) || text.ContainsGenericParameters ||
            nullMember is PropertyInfo { GetMethod.IsPublic: not true } ||
            (nullMember is FieldInfo field && (field.FieldType != type || !field.IsInitOnly)))
            throw Invalid("assinatura de Parse, ToString ou Null incompatível");
        if (Named<string>(attribute, "ValidationMethodName") is { Length: > 0 } validator)
        {
            validate = type.GetMethod(validator, Instance | BindingFlags.NonPublic, Type.EmptyTypes);
            if (validate == null || validate.ReturnType != typeof(bool) || validate.ContainsGenericParameters)
                throw Invalid("a validação deve ser um método de instância sem argumentos que retorna bool");
        }
        int declared = Named<int>(attribute, "MaxByteSize");
        byteOrdered = Named<bool>(attribute, "IsByteOrdered");
        fixedLength = Named<bool>(attribute, "IsFixedLength");
        switch (attribute.ConstructorArguments.Single().Value)
        {
            case 1 when !attribute.NamedArguments.Any(arg => arg.MemberName == "MaxByteSize"):
                if (!type.IsValueType && !type.IsLayoutSequential) throw Invalid("classes Native precisam de layout sequencial");
                native = new(type);
                maximum = native.Size;
                fixedLength = true;
                break;
            case 2 when declared is -1 or (>= 1 and <= MaxInline):
                var binary = shim.GetType(Namespace + "IBinarySerialize", throwOnError: true)!;
                if (!binary.IsAssignableFrom(type)) throw Invalid("falta IBinarySerialize");
                if (fixedLength && declared == -1) throw Invalid("IsFixedLength requer tamanho definido");
                maximum = declared;
                read = binary.GetMethod("Read")!;
                write = binary.GetMethod("Write")!;
                break;
            default: throw Invalid("Format ou MaxByteSize inválido");
        }
        foreach (var method in type.GetMethods(Instance | Static))
            if (Named<bool>(Attribute(method, "SqlMethodAttribute"), "IsMutator") && (method.IsStatic || method.ReturnType != typeof(void)))
                throw Invalid("um modificador deve ser método de instância com retorno void");
    }

    private CustomAttributeData? Attribute(MemberInfo member, string name) => member.CustomAttributes.SingleOrDefault(
        attribute => attribute.AttributeType.Assembly == shim && attribute.AttributeType.FullName == Namespace + name);

    private static T? Named<T>(CustomAttributeData? data, string name, T? fallback = default) =>
        data?.NamedArguments.FirstOrDefault(arg => arg.MemberName == name).TypedValue.Value is T value ? value : fallback;

    private InvalidOperationException Invalid(string message) => new($"UDT '{type.FullName}': {message}.");

    public static Udt? For(Type managed, Assembly main, Assembly shim) =>
        managed.Assembly == main && managed.CustomAttributes.Any(attribute => attribute.AttributeType.Assembly == shim &&
            attribute.AttributeType.FullName == Namespace + "SqlUserDefinedTypeAttribute") ? new Udt(managed, shim) : null;

    public object? Read(Value value) => Argument(value, type, Kind.Bytes);
    public Value Write(object? value) => Encode(value);

    public static void Call(Wire wire, UserAssemblies assemblies, BinaryReader input)
    {
        var op = (UdtOp)input.ReadByte();
        string name = Wire.String(input, 4096);
        var managed = assemblies.MainAssembly.GetType(name, throwOnError: op != UdtOp.Inspect)
            ?? throw new UdtException(6556, $"CREATE TYPE falhou: tipo '{name}' não encontrado no assembly '{assemblies.MainAssembly.GetName().Name}'.");
        var udt = new Udt(managed, assemblies.Context.Assembly);
        if (op == UdtOp.Inspect)
        {
            Wire.End(input);
            wire.Send(Frame.Result, writer =>
            {
                writer.Write(udt.maximum);
                writer.Write(udt.fixedLength);
                writer.Write(udt.byteOrdered);
                writer.Write(udt.native != null);
                Wire.String(writer, udt.type.AssemblyQualifiedName!);
            });
            return;
        }
        string member = Wire.String(input, 4096);
        if (op == UdtOp.Member)
        {
            var mode = (UdtOp)input.ReadByte();
            Wire.End(input);
            var (parameters, resultType) = udt.Member(mode, member);
            wire.Send(Frame.Result, writer =>
            {
                writer.Write((byte)udt.KindOf(resultType));
                writer.Write(resultType == udt.type);
                writer.Write(parameters.Length);
                foreach (var parameter in parameters)
                {
                    writer.Write((byte)udt.KindOf(parameter));
                    writer.Write(parameter == udt.type);
                }
            });
            return;
        }
        Kind result = Wire.Type(input);
        Kind[] arguments = Wire.Array(input, 4096, Wire.Type);
        var batch = Wire.Array(input, Wire.Block, Wire.Row);
        Wire.End(input);
        var invoke = udt.Bind(op, member, arguments, result);
        wire.Send(Frame.Result, writer =>
        {
            writer.Write(batch.Length);
            foreach (var row in batch)
            {
                if (row.Length != arguments.Length) throw new InvalidDataException("Quantidade de argumentos incompatível.");
                Wire.WriteValue(writer, invoke(row));
            }
        });
    }

    private Kind KindOf(Type managed) => managed == type ? Kind.Bytes : Values.Infer(Nullable.GetUnderlyingType(managed) ?? managed);

    private (Type[], Type) Member(UdtOp op, string name)
    {
        if (name.Length is 0 or > 128) throw Invalid("nome de membro inválido");
        if (op is UdtOp.Get or UdtOp.Set)
        {
            var p = type.GetProperty(name, Instance);
            var f = type.GetField(name, Instance);
            if (p == null && f == null) throw MissingPropertyOrField(name);
            if (p?.GetIndexParameters().Length == 0 && (op == UdtOp.Get ? p.GetMethod : p.SetMethod) is { IsPublic: true })
                return op == UdtOp.Get ? ([], p.PropertyType) : ([p.PropertyType], type);
            if (f != null && (op == UdtOp.Get || !f.IsInitOnly))
                return op == UdtOp.Get ? ([], f.FieldType) : ([f.FieldType], type);
        }
        else if (op is UdtOp.Invoke or UdtOp.Mutate or UdtOp.Static)
        {
            var m = FindMethod(op, name);
            if (!m.ContainsGenericParameters && Named<bool>(Attribute(m, "SqlMethodAttribute"), "IsMutator") == (op == UdtOp.Mutate))
                return (m.GetParameters().Select(parameter => parameter.ParameterType).ToArray(), op == UdtOp.Mutate ? type : m.ReturnType);
        }
        throw Invalid($"membro '{name}' ausente ou incompatível");
    }

    private MethodInfo FindMethod(UdtOp op, string member) =>
        type.GetMethods(op == UdtOp.Static ? Static : Instance).SingleOrDefault(candidate => candidate.Name == member && !candidate.IsSpecialName)
            ?? throw new UdtException(6506, $"Método '{member}' não encontrado no tipo '{type.FullName}'.");

    private UdtException MissingPropertyOrField(string member) =>
        new(6592, $"Propriedade ou campo '{member}' não encontrado no tipo '{type.FullName}'.");

    private Func<Value[], Value> Bind(UdtOp op, string member, Kind[] args, Kind result)
    {
        if (op == UdtOp.Parse && args is [Kind.Text] && result == Kind.Bytes)
            return row => row[0].Kind == Kind.Null ? default : Encode(parse.Invoke(null, [Values.ToClr(row[0], typeof(SqlString), Kind.Text)]));
        if (op == UdtOp.Text && args is [Kind.Bytes] && result == Kind.Text)
            return row => row[0].Kind == Kind.Null ? default : Values.FromClr(text.Invoke(Decode(row[0], verify: false), null), Kind.Text);
        if (op == UdtOp.Validate && args is [Kind.Bytes] && result == Kind.Bytes)
            return row => { if (row[0].Kind != Kind.Null) Decode(row[0], verify: true); return row[0]; };

        if (op is not (UdtOp.Get or UdtOp.Set or UdtOp.Static or UdtOp.Invoke or UdtOp.Mutate) ||
            member.Length is 0 or > 128 || (op != UdtOp.Static && (args.Length == 0 || args[0] != Kind.Bytes)))
            throw Invalid("operação ou membro inválido");
        if (op is UdtOp.Get or UdtOp.Set)
        {
            var property = type.GetProperty(member, Instance);
            var field = type.GetField(member, Instance);
            if (property == null && field == null) throw MissingPropertyOrField(member);
            if (op == UdtOp.Get && args.Length == 1)
            {
                if (property?.GetMethod is { IsPublic: true } getter && property.GetIndexParameters().Length == 0 && Supports(property.PropertyType, result))
                    return BindMethod(getter, [], result, op);
                if (field != null && Supports(field.FieldType, result))
                    return row => row[0].Kind == Kind.Null ? default : Result(field.GetValue(Decode(row[0], verify: false)), field.FieldType, result);
            }
            if (op == UdtOp.Set && args.Length == 2 && result == Kind.Bytes)
            {
                if (property?.SetMethod is { IsPublic: true } setter && property.GetIndexParameters().Length == 0 && Supports(property.PropertyType, args[1]))
                    return BindMethod(setter, args[1..], result, op);
                if (field is { IsInitOnly: false } && Supports(field.FieldType, args[1]))
                    return row =>
                    {
                        if (row[0].Kind == Kind.Null) return default;
                        var instance = Decode(row[0], verify: false);
                        field.SetValue(instance, Argument(row[1], field.FieldType, args[1]));
                        return Encode(instance);
                    };
            }
            throw Invalid($"propriedade ou campo '{member}' ausente ou incompatível");
        }
        var method = FindMethod(op, member);
        return BindMethod(method, op == UdtOp.Static ? args : args[1..], result, op);
    }

    private Func<Value[], Value> BindMethod(MethodInfo method, Kind[] args, Kind result, UdtOp op)
    {
        var attribute = Attribute(method, "SqlMethodAttribute");
        var parameters = method.GetParameters();
        bool mutator = op is UdtOp.Mutate or UdtOp.Set;
        if (method.ContainsGenericParameters || parameters.Length != args.Length ||
            parameters.Where((parameter, index) => !Supports(parameter.ParameterType, args[index])).Any() ||
            (op != UdtOp.Set && Named<bool>(attribute, "IsMutator") != mutator) ||
            (mutator ? result != Kind.Bytes || method.ReturnType != typeof(void) : !Supports(method.ReturnType, result)))
            throw Invalid($"assinatura ou modo de chamada incompatível com '{method.Name}'");
        if (Named<int>(attribute, "DataAccess") != 0 || Named<int>(attribute, "SystemDataAccess") != 0)
            throw Invalid("conexão de contexto em métodos de UDT não é suportada");
        bool onNull = Named(attribute, "OnNullCall", true);
        bool nullReceiver = Named<bool>(attribute, "InvokeIfReceiverIsNull");
        int offset = method.IsStatic ? 0 : 1;
        return row =>
        {
            if (offset != 0 && row[0].Kind == Kind.Null && !nullReceiver) return default;
            if (!onNull && row.Skip(offset).Any(value => value.Kind == Kind.Null)) return mutator ? row[0] : default;
            object? instance = method.IsStatic ? null : Argument(row[0], type, Kind.Bytes);
            var values = parameters.Select((parameter, index) => Argument(row[index + offset], parameter.ParameterType, args[index])).ToArray();
            var value = method.Invoke(instance, values);
            return mutator ? Encode(instance) : Result(value, method.ReturnType, result);
        };
    }

    private bool Supports(Type managed, Kind kind) => managed == type ? kind == Kind.Bytes : Values.Supports(managed, kind);
    private Value Result(object? value, Type managed, Kind kind) => managed == type ? Encode(value) : Values.FromClr(value, kind);

    private object? Argument(Value value, Type managed, Kind kind)
    {
        if (managed != type) return Values.ToClr(value, managed, kind);
        if (value.Kind != Kind.Null) return Decode(value, verify: false);
        var instance = nullMember is PropertyInfo property ? property.GetValue(null) : ((FieldInfo)nullMember).GetValue(null);
        return instance is INullable { IsNull: true } ? instance : throw Invalid("Null não retornou uma instância nula");
    }

    private void CheckSize(int size)
    {
        if (maximum != -1 && size > maximum) throw TooLarge(size);
        if (fixedLength && size < maximum)
            throw new UdtException(6235, $"Erro de serialização: tamanho ({size}) menor que o tamanho fixo ({maximum}) do tipo '{type.FullName}'.");
        if (size > MaxWire) throw Invalid("tamanho dos bytes serializados excede o limite do protocolo");
    }

    private UdtException TooLarge(long size) =>
        new(6234, $"Erro de truncamento: tamanho ({size}) excede o máximo ({maximum}) do tipo '{type.FullName}'.");

    private object Decode(Value value, bool verify)
    {
        if (value is not { Kind: Kind.Bytes, Data: byte[] bytes }) throw Invalid("esperava bytes serializados");
        CheckSize(bytes.Length);
        using var stream = new MemoryStream(bytes, writable: false);
        object instance;
        if (native != null) instance = native.Read(stream);
        else
        {
            instance = Activator.CreateInstance(type)!;
            using var reader = new BinaryReader(stream, System.Text.Encoding.UTF8, leaveOpen: true);
            read!.Invoke(instance, [reader]);
        }
        if (stream.Position != stream.Length || ((INullable)instance).IsNull) throw Invalid("representação binária inválida");
        if (verify)
        {
            if (validate?.Invoke(instance, null) is false) throw Invalid("o método de validação recusou o valor");
            var encoded = Encode(instance);
            if (encoded.Data is not byte[] canonical || (byteOrdered && !bytes.AsSpan().SequenceEqual(canonical)))
                throw Invalid("a representação binária não é canônica");
        }
        return instance;
    }

    private Value Encode(object? instance)
    {
        if (instance is null or INullable { IsNull: true }) return default;
        using var stream = new LimitedStream(this);
        if (native != null) native.Write(stream, instance);
        else
        {
            using var writer = new BinaryWriter(stream, System.Text.Encoding.UTF8, leaveOpen: true);
            write!.Invoke(instance, [writer]);
        }
        byte[] bytes = stream.Bytes();
        CheckSize(bytes.Length);
        return new(Kind.Bytes, bytes);
    }

    private sealed class LimitedStream(Udt udt) : Stream
    {
        private readonly MemoryStream inner = new();
        public override bool CanRead => true;
        public override bool CanSeek => true;
        public override bool CanWrite => true;
        public override long Length => inner.Length;
        public override long Position { get => inner.Position; set { Check(value); inner.Position = value; } }
        public override void Flush() { }
        public override int Read(byte[] buffer, int offset, int count) => inner.Read(buffer, offset, count);
        public override long Seek(long offset, SeekOrigin origin)
        {
            Position = checked(offset + (origin switch { SeekOrigin.Begin => 0, SeekOrigin.Current => Position, SeekOrigin.End => Length, _ => throw new ArgumentOutOfRangeException(nameof(origin)) }));
            return Position;
        }
        public override void SetLength(long value) { Check(value); inner.SetLength(value); }
        public override void Write(byte[] buffer, int offset, int count) => Write(buffer.AsSpan(offset, count));
        public override void Write(ReadOnlySpan<byte> buffer) { Check(Position + buffer.Length); inner.Write(buffer); }
        private void Check(long size)
        {
            if (udt.maximum != -1 && size > udt.maximum) throw udt.TooLarge(size);
            if (size < 0 || size > MaxWire) throw new InvalidDataException("UDT excede o limite de serialização.");
        }
        public byte[] Bytes() => inner.ToArray();
        protected override void Dispose(bool disposing) { if (disposing) inner.Dispose(); base.Dispose(disposing); }
    }
}
