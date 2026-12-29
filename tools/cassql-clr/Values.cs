using System.Data.SqlTypes;
using System.Numerics;
using System.Xml;

static class Values
{
    private const long Epoch = 621355968000000000;

    public static object? ToClr(Value value, Type declared, Kind expected)
    {
        Type type = Nullable.GetUnderlyingType(declared) ?? declared;
        if (!Supports(declared, expected)) throw new InvalidCastException($"{declared} não corresponde a {expected}.");
        if (value.Kind == Kind.Null)
        {
            if (typeof(INullable).IsAssignableFrom(type))
                return type.GetProperty("Null")?.GetValue(null) ?? type.GetField("Null")!.GetValue(null);
            if (!declared.IsValueType || type != declared) return null;
            throw new InvalidCastException($"NULL não pode ser convertido em {type}.");
        }
        if (value.Kind != expected) throw new InvalidCastException($"{value.Kind} não corresponde a {expected}.");
        var data = value.Data!;
        return value.Kind switch
        {
            Kind.Bit when type == typeof(SqlBoolean) => new SqlBoolean((bool)data),
            Kind.Tiny when type == typeof(SqlByte) => new SqlByte((byte)data),
            Kind.Small when type == typeof(SqlInt16) => new SqlInt16((short)data),
            Kind.Int when type == typeof(SqlInt32) => new SqlInt32((int)data),
            Kind.Big when type == typeof(SqlInt64) => new SqlInt64((long)data),
            Kind.Real when type == typeof(SqlSingle) => new SqlSingle((float)data),
            Kind.Float when type == typeof(SqlDouble) => new SqlDouble((double)data),
            Kind.Decimal or Kind.Money when type == typeof(decimal) => ExactDecimal((SqlDecimal)data),
            Kind.Money when type == typeof(SqlMoney) => new SqlMoney(ExactDecimal((SqlDecimal)data)),
            Kind.Text when type == typeof(SqlString) => new SqlString((string)data),
            Kind.Text when type == typeof(SqlChars) => new SqlChars(((string)data).ToCharArray()),
            Kind.Bytes when type == typeof(SqlBinary) => new SqlBinary((byte[])data),
            Kind.Bytes when type == typeof(SqlBytes) => new SqlBytes((byte[])data),
            Kind.Date or Kind.DateTime or Kind.LegacyDateTime => Temporal(value, type),
            Kind.Time => new TimeSpan((long)data),
            Kind.Offset => Offset(((long, int))data),
            Kind.Guid when type == typeof(SqlGuid) => new SqlGuid((Guid)data),
            Kind.Xml => new SqlXml(XmlReader.Create(new StringReader((string)data), new XmlReaderSettings { ConformanceLevel = ConformanceLevel.Fragment, DtdProcessing = DtdProcessing.Prohibit, XmlResolver = null })),
            _ => data
        };
    }

    public static bool Supports(Type type, Kind expected)
    {
        type = Nullable.GetUnderlyingType(type) ?? type;
        return expected switch
        {
            Kind.Bit => type == typeof(bool) || type == typeof(SqlBoolean),
            Kind.Tiny => type == typeof(byte) || type == typeof(SqlByte),
            Kind.Small => type == typeof(short) || type == typeof(SqlInt16),
            Kind.Int => type == typeof(int) || type == typeof(SqlInt32),
            Kind.Big => type == typeof(long) || type == typeof(SqlInt64),
            Kind.Real => type == typeof(float) || type == typeof(SqlSingle),
            Kind.Float => type == typeof(double) || type == typeof(SqlDouble),
            Kind.Decimal => type == typeof(decimal) || type == typeof(SqlDecimal),
            Kind.Money => type == typeof(decimal) || type == typeof(SqlDecimal) || type == typeof(SqlMoney),
            Kind.Text => type == typeof(string) || type == typeof(SqlString) || type == typeof(SqlChars),
            Kind.Bytes => type == typeof(byte[]) || type == typeof(SqlBinary) || type == typeof(SqlBytes),
            Kind.Date or Kind.DateTime or Kind.LegacyDateTime => type == typeof(DateTime) || type == typeof(SqlDateTime),
            Kind.Time => type == typeof(TimeSpan),
            Kind.Offset => type == typeof(DateTimeOffset),
            Kind.Guid => type == typeof(Guid) || type == typeof(SqlGuid),
            Kind.Xml => type == typeof(SqlXml),
            _ => false
        };
    }

    private static decimal ExactDecimal(SqlDecimal number)
    {
        var result = number.Value;
        if (new SqlDecimal(result).CompareTo(number) != 0) throw new OverflowException();
        return result;
    }

    private static object Temporal(Value value, Type type)
    {
        long ticks = value.Kind == Kind.Date ? (long)(int)value.Data! * TimeSpan.TicksPerDay : (long)value.Data!;
        DateTime date = new(checked(ticks + Epoch));
        if (type == typeof(SqlDateTime)) return new SqlDateTime(date);
        return value.Kind == Kind.LegacyDateTime ? new SqlDateTime(date).Value : date;
    }

    private static DateTimeOffset Offset((long Ticks, int Offset) value) =>
        new DateTimeOffset(checked(value.Ticks + Epoch), TimeSpan.Zero).ToOffset(TimeSpan.FromSeconds(value.Offset));

    public static Value FromClr(object? value, Kind expected = Kind.Null)
    {
        if (value is null or DBNull || value is INullable { IsNull: true }) return default;
        Kind kind = expected == Kind.Null ? Infer(value.GetType()) : expected;
        if (!Supports(value.GetType(), kind)) throw new InvalidCastException($"{value.GetType()} não corresponde a {kind}.");
        return new(kind, value switch
        {
            SqlBoolean v => v.Value, SqlByte v => v.Value, SqlInt16 v => v.Value, SqlInt32 v => v.Value, SqlInt64 v => v.Value,
            SqlSingle v => v.Value, SqlDouble v => v.Value,
            decimal v => new SqlDecimal(v), SqlMoney v => new SqlDecimal(v.Value),
            SqlString v => v.Value, SqlChars v => new string(v.Value), SqlBinary v => v.Value, SqlBytes v => v.Value,
            DateTime v => Date(v, kind), SqlDateTime v => Date(v.Value, kind), TimeSpan v => v.Ticks,
            DateTimeOffset v => (v.UtcTicks - Epoch, (int)v.Offset.TotalSeconds),
            SqlGuid v => v.Value, SqlXml v => v.Value,
            _ => value
        });
    }

    private static object Date(DateTime value, Kind kind)
    {
        if (kind == Kind.Date) return (int)((value.Date.Ticks - Epoch) / TimeSpan.TicksPerDay);
        return (kind == Kind.LegacyDateTime ? new SqlDateTime(value).Value.Ticks : value.Ticks) - Epoch;
    }

    internal static Kind Infer(Type type)
    {
        if (type == typeof(SqlDateTime)) return Kind.LegacyDateTime;
        if (type == typeof(SqlMoney)) return Kind.Money;
        if (type == typeof(DateTime)) return Kind.DateTime;
        for (var candidate = Kind.Bit; candidate <= Kind.LegacyDateTime; candidate++)
            if (Supports(type, candidate)) return candidate;
        throw new InvalidCastException($"{type} não é um tipo SQL do CLR.");
    }

    public static object ToObject(Value value) => value.Kind switch
    {
        Kind.Null => DBNull.Value, Kind.Date or Kind.DateTime or Kind.LegacyDateTime => Temporal(value, typeof(DateTime)),
        Kind.Time => new TimeSpan((long)value.Data!), Kind.Offset => Offset(((long, int))value.Data!),
        Kind.Money => ExactDecimal((SqlDecimal)value.Data!), Kind.Xml => ToClr(value, typeof(SqlXml), Kind.Xml)!,
        Kind.Decimal => value.Data!, _ => value.Data!
    };
}
