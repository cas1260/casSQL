using System.Data.SqlTypes;
using System.Reflection;
using System.Runtime.InteropServices;

// MS-SSCLRT 2.3.1: ordem do layout, sem padding entre campos.
sealed class UdtNative
{
    private readonly Type type;
    private readonly (FieldInfo Field, UdtNative Codec)[] fields = [];
    private readonly TypeCode code;
    public int Size { get; }

    public UdtNative(Type type, int depth = 0)
    {
        this.type = type;
        code = Type.GetTypeCode(type);
        if (type.IsPrimitive)
        {
            Size = code switch
            {
                TypeCode.Boolean or TypeCode.Byte or TypeCode.SByte => 1,
                TypeCode.Int16 or TypeCode.UInt16 => 2,
                TypeCode.Int32 or TypeCode.UInt32 or TypeCode.Single => 4,
                TypeCode.Int64 or TypeCode.UInt64 or TypeCode.Double => 8,
                _ => throw Unsupported(type)
            };
            return;
        }
        if (depth == 64 || (depth != 0 && !type.IsValueType) || type.IsEnum || type.IsByRefLike || type.IsAutoLayout)
            throw Unsupported(type);
        if (type == typeof(SqlBoolean)) Size = 1;
        else if (type == typeof(SqlByte)) Size = 2;
        else if (type == typeof(SqlInt16)) Size = 3;
        else if (type == typeof(SqlInt32) || type == typeof(SqlSingle)) Size = 5;
        else if (type == typeof(SqlInt64) || type == typeof(SqlDouble) || type == typeof(SqlDateTime) || type == typeof(SqlMoney)) Size = 9;
        else
        {
            var members = type.GetFields(BindingFlags.Instance | BindingFlags.Public | BindingFlags.NonPublic);
            var ordered = members.Select(field => (Field: field, Offset: Marshal.OffsetOf(field.DeclaringType!, field.Name).ToInt64()))
                .OrderBy(member => member.Offset).ToArray();
            var parts = new List<(FieldInfo, UdtNative)>(ordered.Length);
            long lastOffset = -1;
            foreach (var member in ordered)
            {
                if (member.Offset == lastOffset) throw Unsupported(type);
                lastOffset = member.Offset;
                var codec = new UdtNative(member.Field.FieldType, depth + 1);
                Size += codec.Size;
                if (Size > 8000) throw Unsupported(type);
                parts.Add((member.Field, codec));
            }
            if (Size == 0) throw Unsupported(type);
            fields = parts.ToArray();
        }
    }

    private static InvalidOperationException Unsupported(Type type) => new($"Layout Native não suportado para '{type}'.");

    private static ulong FloatBits(ulong bits, ulong sign, bool negative) => (bits & sign) == 0 ? bits ^ sign : negative ? ~bits : bits;
    private static ulong ReadFloat(ulong bits, ulong sign) => (bits & sign) != 0 ? bits ^ sign : ~bits;

    private static void Put(Stream output, ulong value, int size)
    {
        Span<byte> bytes = stackalloc byte[8];
        System.Buffers.Binary.BinaryPrimitives.WriteUInt64BigEndian(bytes, value);
        output.Write(bytes[(8 - size)..]);
    }

    private static ulong Get(Stream input, int size)
    {
        Span<byte> bytes = stackalloc byte[8];
        bytes.Clear();
        input.ReadExactly(bytes[(8 - size)..]);
        return System.Buffers.Binary.BinaryPrimitives.ReadUInt64BigEndian(bytes);
    }

    private static bool Flag(Stream input) => Get(input, 1) switch
    {
        0 => false, 1 => true, _ => throw new InvalidDataException("Indicador booleano Native inválido.")
    };

    public void Write(Stream output, object value)
    {
        if (fields.Length != 0)
        {
            foreach (var (field, codec) in fields) codec.Write(output, field.GetValue(value)!);
            return;
        }
        if (value is SqlBoolean flag)
        {
            Put(output, flag.IsNull ? 0UL : flag.Value ? 2UL : 1UL, 1);
            return;
        }
        int width = Size;
        if (value is INullable sql)
        {
            Put(output, sql.IsNull ? 0UL : 1UL, 1);
            width--;
        }
        ulong bits = value switch
        {
            bool v => v ? 1UL : 0UL, byte v => v, sbyte v => (byte)(v ^ 0x80),
            ushort v => v, short v => (ushort)(v ^ 0x8000),
            uint v => v, int v => (uint)v ^ 0x80000000U,
            ulong v => v, long v => (ulong)v ^ 0x8000000000000000UL,
            float v => FloatBits(BitConverter.SingleToUInt32Bits(v), 0x80000000U, v < 0),
            double v => FloatBits(BitConverter.DoubleToUInt64Bits(v), 0x8000000000000000UL, v < 0),
            SqlByte v => v.IsNull ? 0UL : v.Value,
            SqlInt16 v => (ushort)((v.IsNull ? 0 : v.Value) ^ 0x8000),
            SqlInt32 v => (uint)(v.IsNull ? 0 : v.Value) ^ 0x80000000U,
            SqlInt64 v => (ulong)(v.IsNull ? 0 : v.Value) ^ 0x8000000000000000UL,
            SqlSingle v => FloatBits(BitConverter.SingleToUInt32Bits(v.IsNull ? 0 : v.Value), 0x80000000U, !v.IsNull && v.Value < 0),
            SqlDouble v => FloatBits(BitConverter.DoubleToUInt64Bits(v.IsNull ? 0 : v.Value), 0x8000000000000000UL, !v.IsNull && v.Value < 0),
            SqlDateTime v => ((ulong)((uint)(v.IsNull ? 0 : v.DayTicks) ^ 0x80000000U) << 32) | ((uint)(v.IsNull ? 0 : v.TimeTicks) ^ 0x80000000U),
            SqlMoney v => (ulong)(v.IsNull ? 0 : (long)(v.Value * 10000m)) ^ 0x8000000000000000UL,
            _ => throw Unsupported(type)
        };
        Put(output, bits, width);
    }

    public object Read(Stream input)
    {
        if (fields.Length != 0)
        {
            object value = Activator.CreateInstance(type)!;
            foreach (var (field, codec) in fields) field.SetValue(value, codec.Read(input));
            return value;
        }
        if (type.IsPrimitive)
        {
            if (code == TypeCode.Boolean) return Flag(input);
            ulong bits = Get(input, Size);
            return code switch
            {
                TypeCode.Byte => (object)(byte)bits, TypeCode.SByte => (sbyte)(bits ^ 0x80),
                TypeCode.UInt16 => (ushort)bits, TypeCode.Int16 => (short)(bits ^ 0x8000),
                TypeCode.UInt32 => (uint)bits, TypeCode.Int32 => (int)(bits ^ 0x80000000U),
                TypeCode.UInt64 => bits, TypeCode.Int64 => (long)(bits ^ 0x8000000000000000UL),
                TypeCode.Single => BitConverter.UInt32BitsToSingle((uint)ReadFloat(bits, 0x80000000U)),
                TypeCode.Double => BitConverter.UInt64BitsToDouble(ReadFloat(bits, 0x8000000000000000UL)),
                _ => throw Unsupported(type)
            };
        }
        if (type == typeof(SqlBoolean)) return Get(input, 1) switch
        {
            0 => SqlBoolean.Null, 1 => SqlBoolean.False, 2 => SqlBoolean.True,
            _ => throw new InvalidDataException("SqlBoolean Native inválido.")
        };
        bool present = Flag(input);
        ulong data = Get(input, Size - 1);
        if (type == typeof(SqlByte)) return present ? new SqlByte((byte)data) : SqlByte.Null;
        if (type == typeof(SqlInt16)) return present ? new SqlInt16((short)(data ^ 0x8000)) : SqlInt16.Null;
        if (type == typeof(SqlInt32)) return present ? new SqlInt32((int)(data ^ 0x80000000U)) : SqlInt32.Null;
        if (type == typeof(SqlInt64)) return present ? new SqlInt64((long)(data ^ 0x8000000000000000UL)) : SqlInt64.Null;
        if (type == typeof(SqlSingle)) return present ? new SqlSingle(BitConverter.UInt32BitsToSingle((uint)ReadFloat(data, 0x80000000U))) : SqlSingle.Null;
        if (type == typeof(SqlDouble)) return present ? new SqlDouble(BitConverter.UInt64BitsToDouble(ReadFloat(data, 0x8000000000000000UL))) : SqlDouble.Null;
        if (type == typeof(SqlDateTime)) return present ? new SqlDateTime((int)((data >> 32) ^ 0x80000000U), (int)(data ^ 0x80000000U)) : SqlDateTime.Null;
        if (type == typeof(SqlMoney)) return present ? new SqlMoney((long)(data ^ 0x8000000000000000UL) / 10000m) : SqlMoney.Null;
        throw Unsupported(type);
    }
}
