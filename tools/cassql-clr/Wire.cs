using System.Buffers.Binary;
using System.Data.SqlTypes;
using System.Text;

enum Frame : byte { Hello = 1, Load, Inspect, Call, Rows, Execute, Message, Result, Error, Udt }
enum Kind : byte { Null, Bit, Tiny, Small, Int, Big, Real, Float, Decimal, Text, Bytes, Date, Time, DateTime, Offset, Guid, Money, Xml, LegacyDateTime }
readonly record struct Value(Kind Kind, object? Data);

sealed class Wire(Stream input, Stream output)
{
    public const int Max = 64 * 1024 * 1024;
    public const int Block = 1000;
    public static readonly Encoding Text = Encoding.GetEncoding("utf-16", EncoderFallback.ExceptionFallback, DecoderFallback.ExceptionFallback);

    public (Frame, BinaryReader) Read()
    {
        Span<byte> size = stackalloc byte[4];
        input.ReadExactly(size);
        uint length = BinaryPrimitives.ReadUInt32LittleEndian(size);
        if (length is 0 or > Max) throw new InvalidDataException("Tamanho de quadro CLR inválido.");
        int type = input.ReadByte();
        if (type < (int)Frame.Hello || type > (int)Frame.Udt) throw new InvalidDataException("Tipo de quadro CLR inválido.");
        byte[] body = GC.AllocateUninitializedArray<byte>((int)length - 1);
        input.ReadExactly(body);
        return ((Frame)type, new BinaryReader(new MemoryStream(body, writable: false)));
    }

    public void Send(Frame type, Action<BinaryWriter> body)
    {
        using var stream = new MemoryStream();
        using var writer = new BinaryWriter(stream);
        writer.Write((byte)type);
        body(writer);
        if (stream.Length > Max) throw new InvalidDataException("Quadro CLR excede 64 MiB.");
        Span<byte> size = stackalloc byte[4];
        BinaryPrimitives.WriteInt32LittleEndian(size, (int)stream.Length);
        output.Write(size);
        output.Write(stream.GetBuffer().AsSpan(0, (int)stream.Length));
        output.Flush();
    }

    public static void End(BinaryReader reader)
    {
        if (reader.BaseStream.Position != reader.BaseStream.Length) throw new InvalidDataException("Dados extras no quadro CLR.");
    }

    public static int Count(BinaryReader reader, int maximum)
    {
        int length = reader.ReadInt32();
        return length >= 0 && length <= maximum ? length : throw new InvalidDataException("Contagem CLR inválida.");
    }

    public static byte[] Blob(BinaryReader reader, int maximum = Max)
    {
        int length = Count(reader, maximum);
        if (length > reader.BaseStream.Length - reader.BaseStream.Position) throw new EndOfStreamException();
        return reader.ReadBytes(length);
    }

    public static void Blob(BinaryWriter writer, byte[] bytes)
    {
        if (bytes.Length > Max - writer.BaseStream.Position - 4) throw new InvalidDataException("Quadro CLR excede 64 MiB.");
        writer.Write(bytes.Length);
        writer.Write(bytes);
    }

    public static string String(BinaryReader reader, int maximum = Max) => Text.GetString(Blob(reader, maximum));
    public static void String(BinaryWriter writer, string value) => Blob(writer, Text.GetBytes(value));
    public static T[] Array<T>(BinaryReader reader, int maximum, Func<BinaryReader, T> read)
    {
        int length = Count(reader, maximum);
        var result = new T[length];
        for (int i = 0; i < length; i++) result[i] = read(reader);
        return result;
    }

    public static Kind Type(BinaryReader reader)
    {
        Kind kind = (Kind)reader.ReadByte();
        return kind <= Kind.LegacyDateTime ? kind : throw new InvalidDataException("Tipo SQL inválido.");
    }

    public static Value ReadValue(BinaryReader reader)
    {
        Kind kind = Type(reader);
        return new(kind, kind switch
        {
            Kind.Null => null,
            Kind.Bit => reader.ReadByte() switch { 0 => false, 1 => true, _ => throw new InvalidDataException() },
            Kind.Tiny => reader.ReadByte(), Kind.Small => reader.ReadInt16(), Kind.Int or Kind.Date => reader.ReadInt32(),
            Kind.Big or Kind.Time or Kind.DateTime or Kind.LegacyDateTime => reader.ReadInt64(),
            Kind.Real => reader.ReadSingle(), Kind.Float => reader.ReadDouble(),
            Kind.Decimal or Kind.Money => ReadDecimal(reader),
            Kind.Text or Kind.Xml => String(reader), Kind.Bytes => Blob(reader),
            Kind.Offset => (reader.ReadInt64(), reader.ReadInt32()),
            Kind.Guid => new Guid(reader.ReadBytes(16), bigEndian: true),
            _ => throw new InvalidDataException()
        });
    }

    private static SqlDecimal ReadDecimal(BinaryReader reader)
    {
        Int128 signed = unchecked((Int128)(((UInt128)reader.ReadUInt64()) | ((UInt128)reader.ReadUInt64() << 64)));
        byte scale = reader.ReadByte();
        UInt128 magnitude = unchecked((UInt128)(signed < 0 ? -signed : signed));
        return new SqlDecimal(38, scale, signed >= 0,
            [unchecked((int)magnitude), unchecked((int)(magnitude >> 32)), unchecked((int)(magnitude >> 64)), unchecked((int)(magnitude >> 96))]);
    }

    public static void WriteValue(BinaryWriter writer, Value value)
    {
        if (writer.BaseStream.Position > Max - 32) throw new InvalidDataException("Quadro CLR excede 64 MiB.");
        writer.Write((byte)value.Kind);
        switch (value.Kind)
        {
            case Kind.Null: break;
            case Kind.Bit: writer.Write((bool)value.Data!); break;
            case Kind.Tiny: writer.Write((byte)value.Data!); break;
            case Kind.Small: writer.Write((short)value.Data!); break;
            case Kind.Int: case Kind.Date: writer.Write((int)value.Data!); break;
            case Kind.Big: case Kind.Time: case Kind.DateTime: case Kind.LegacyDateTime: writer.Write((long)value.Data!); break;
            case Kind.Real: writer.Write((float)value.Data!); break;
            case Kind.Float: writer.Write((double)value.Data!); break;
            case Kind.Decimal: case Kind.Money:
                var number = (SqlDecimal)value.Data!;
                var parts = number.Data;
                Int128 magnitude = (Int128)(uint)parts[0] | (Int128)(uint)parts[1] << 32 | (Int128)(uint)parts[2] << 64 | (Int128)(uint)parts[3] << 96;
                Int128 signed = number.IsPositive ? magnitude : -magnitude;
                writer.Write(unchecked((ulong)signed)); writer.Write(unchecked((long)(signed >> 64))); writer.Write(number.Scale);
                break;
            case Kind.Text: case Kind.Xml: String(writer, (string)value.Data!); break;
            case Kind.Bytes: Blob(writer, (byte[])value.Data!); break;
            case Kind.Offset:
                var (ticks, offset) = ((long, int))value.Data!;
                writer.Write(ticks); writer.Write(offset);
                break;
            case Kind.Guid: writer.Write(((Guid)value.Data!).ToByteArray(bigEndian: true)); break;
            default: throw new InvalidDataException();
        }
    }

    public static Value[] Row(BinaryReader reader) => Array(reader, 4096, ReadValue);
    public static void Row(BinaryWriter writer, Value[] row)
    {
        writer.Write(row.Length);
        foreach (var value in row) WriteValue(writer, value);
    }
}
