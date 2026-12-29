using System.Collections;
using System.Data;
using System.Data.Common;
using System.Data.SqlTypes;
using System.Data.SqlClient;
using System.Runtime.CompilerServices;
using System.Security.Principal;

[assembly: TypeForwardedTo(typeof(SqlBoolean))]
[assembly: TypeForwardedTo(typeof(SqlByte))]
[assembly: TypeForwardedTo(typeof(SqlInt16))]
[assembly: TypeForwardedTo(typeof(SqlInt32))]
[assembly: TypeForwardedTo(typeof(SqlInt64))]
[assembly: TypeForwardedTo(typeof(SqlSingle))]
[assembly: TypeForwardedTo(typeof(SqlDouble))]
[assembly: TypeForwardedTo(typeof(SqlDecimal))]
[assembly: TypeForwardedTo(typeof(SqlMoney))]
[assembly: TypeForwardedTo(typeof(SqlString))]
[assembly: TypeForwardedTo(typeof(SqlChars))]
[assembly: TypeForwardedTo(typeof(SqlBinary))]
[assembly: TypeForwardedTo(typeof(SqlBytes))]
[assembly: TypeForwardedTo(typeof(SqlDateTime))]
[assembly: TypeForwardedTo(typeof(SqlGuid))]
[assembly: TypeForwardedTo(typeof(SqlXml))]
[assembly: TypeForwardedTo(typeof(INullable))]
[assembly: TypeForwardedTo(typeof(SqlTypeException))]
[assembly: TypeForwardedTo(typeof(SqlNullValueException))]
[assembly: TypeForwardedTo(typeof(SqlTruncateException))]
[assembly: TypeForwardedTo(typeof(SqlDbType))]
[assembly: TypeForwardedTo(typeof(CommandType))]
[assembly: TypeForwardedTo(typeof(CommandBehavior))]
[assembly: TypeForwardedTo(typeof(ConnectionState))]
[assembly: TypeForwardedTo(typeof(ParameterDirection))]
[assembly: TypeForwardedTo(typeof(IsolationLevel))]
[assembly: TypeForwardedTo(typeof(UpdateRowSource))]
[assembly: TypeForwardedTo(typeof(DbType))]
[assembly: TypeForwardedTo(typeof(DataTable))]
[assembly: TypeForwardedTo(typeof(DataSet))]
[assembly: TypeForwardedTo(typeof(DataRow))]
[assembly: TypeForwardedTo(typeof(DataColumn))]
[assembly: TypeForwardedTo(typeof(DataRowCollection))]
[assembly: TypeForwardedTo(typeof(DataColumnCollection))]
[assembly: TypeForwardedTo(typeof(DataTableCollection))]
[assembly: TypeForwardedTo(typeof(IDbConnection))]
[assembly: TypeForwardedTo(typeof(IDbCommand))]
[assembly: TypeForwardedTo(typeof(IDbTransaction))]
[assembly: TypeForwardedTo(typeof(IDataReader))]
[assembly: TypeForwardedTo(typeof(IDataRecord))]
[assembly: TypeForwardedTo(typeof(IDataParameter))]
[assembly: TypeForwardedTo(typeof(IDbDataParameter))]
[assembly: TypeForwardedTo(typeof(IDataParameterCollection))]
[assembly: TypeForwardedTo(typeof(DbConnection))]
[assembly: TypeForwardedTo(typeof(DbCommand))]
[assembly: TypeForwardedTo(typeof(DbTransaction))]
[assembly: TypeForwardedTo(typeof(DbDataReader))]
[assembly: TypeForwardedTo(typeof(DbException))]
[assembly: TypeForwardedTo(typeof(DbParameter))]
[assembly: TypeForwardedTo(typeof(DbParameterCollection))]
[assembly: TypeForwardedTo(typeof(DbConnectionStringBuilder))]

namespace Microsoft.SqlServer.Server;

public enum DataAccessKind { None, Read }
public enum SystemDataAccessKind { None, Read }
public enum Format { Unknown, Native, UserDefined }
public enum TriggerAction { Invalid = 0, Insert = 1, Update = 2, Delete = 3 }

[AttributeUsage(AttributeTargets.Method)]
public class SqlFunctionAttribute : Attribute
{
    public DataAccessKind DataAccess { get; set; }
    public SystemDataAccessKind SystemDataAccess { get; set; }
    public bool IsDeterministic { get; set; }
    public bool IsPrecise { get; set; }
    public string? Name { get; set; }
    public string? FillRowMethodName { get; set; }
    public string? TableDefinition { get; set; }
}

[AttributeUsage(AttributeTargets.Method)]
public sealed class SqlProcedureAttribute : Attribute { public string? Name { get; set; } }

[AttributeUsage(AttributeTargets.Method)]
public sealed class SqlTriggerAttribute : Attribute
{
    public string? Name { get; set; }
    public string? Target { get; set; }
    public string? Event { get; set; }
}

[AttributeUsage(AttributeTargets.Class | AttributeTargets.Struct)]
public sealed class SqlUserDefinedAggregateAttribute(Format format) : Attribute
{
    public const int MaxByteSizeValue = 8000;
    public Format Format { get; } = format;
    public int MaxByteSize { get; set; }
    public bool IsInvariantToDuplicates { get; set; }
    public bool IsInvariantToNulls { get; set; }
    public bool IsInvariantToOrder { get; set; } = true;
    public bool IsNullIfEmpty { get; set; }
    public string? Name { get; set; }
}

[AttributeUsage(AttributeTargets.Class | AttributeTargets.Struct)]
public sealed class SqlUserDefinedTypeAttribute(Format format) : Attribute
{
    public Format Format { get; } = format;
    public int MaxByteSize { get; set; }
    public bool IsByteOrdered { get; set; }
    public bool IsFixedLength { get; set; }
    public string? ValidationMethodName { get; set; }
    public string? Name { get; set; }
}

[AttributeUsage(AttributeTargets.Method, Inherited = false)]
public sealed class SqlMethodAttribute : SqlFunctionAttribute
{
    public bool IsMutator { get; set; }
    public bool OnNullCall { get; set; } = true;
    public bool InvokeIfReceiverIsNull { get; set; }
}

[AttributeUsage(AttributeTargets.Field | AttributeTargets.Property | AttributeTargets.Parameter | AttributeTargets.ReturnValue)]
public sealed class SqlFacetAttribute : Attribute
{
    public bool IsFixedLength { get; set; }
    public bool IsNullable { get; set; } = true;
    public int MaxSize { get; set; }
    public int Precision { get; set; }
    public int Scale { get; set; }
}

public interface IBinarySerialize { void Read(BinaryReader reader); void Write(BinaryWriter writer); }

public sealed class SqlTriggerContext
{
    private readonly bool[] updated;
    internal SqlTriggerContext(int action, bool[] updated) { TriggerAction = (TriggerAction)action; this.updated = updated; }
    public TriggerAction TriggerAction { get; }
    public int ColumnCount => updated.Length;
    public bool IsUpdatedColumn(int columnOrdinal) => updated[columnOrdinal];
    public SqlXml EventData => SqlXml.Null;
}

public static class SqlContext
{
    [ThreadStatic] private static Invocation? invocation;
    internal static Invocation Current => invocation ?? throw new InvalidOperationException("Contexto SQL indisponível.");
    public static bool IsAvailable => invocation != null;
    public static SqlPipe? Pipe => invocation?.Pipe;
    public static SqlTriggerContext? TriggerContext => invocation?.Trigger;
    public static WindowsIdentity? WindowsIdentity => null;

    internal static void Bind(Func<string, int, object[][], IEnumerable<object[]>>? execute,
        Action<int, object[]>? send, int action, bool[] updated)
    {
        if (execute == null || send == null) { invocation = null; return; }
        invocation = new(execute, send, action == 0 ? null : new(action, updated));
    }

    internal sealed class Invocation(Func<string, int, object[][], IEnumerable<object[]>> execute,
        Action<int, object[]> send, SqlTriggerContext? trigger)
    {
        internal readonly Func<string, int, object[][], IEnumerable<object[]>> Execute = execute;
        internal readonly SqlPipe Pipe = new(send);
        internal readonly SqlTriggerContext? Trigger = trigger;
        internal bool ConnectionOpen;
        internal bool ReaderOpen;
    }
}

public sealed class SqlPipe
{
    private readonly Action<int, object[]> send;
    private SqlMetaData[]? columns;
    internal SqlPipe(Action<int, object[]> send) => this.send = send;
    public bool IsSendingResults => columns != null;

    public void Send(string message)
    {
        if (IsSendingResults) throw new InvalidOperationException("Um resultado já está aberto.");
        send(0, [message]);
    }

    public void Send(SqlDataRecord record)
    {
        SendResultsStart(record);
        SendResultsRow(record);
        SendResultsEnd();
    }

    public void Send(SqlDataReader reader)
    {
        do
        {
            if (reader.FieldCount == 0) continue;
            var record = new SqlDataRecord(Enumerable.Range(0, reader.FieldCount).Select(i => new SqlMetaData(reader.GetName(i), reader.GetSqlDbType(i))).ToArray());
            SendResultsStart(record);
            while (reader.Read())
            {
                reader.GetSqlValues(record.Values);
                SendResultsRow(record);
            }
            SendResultsEnd();
        } while (reader.NextResult());
    }

    public void ExecuteAndSend(SqlCommand command) { using var reader = command.ExecuteReader(); Send(reader); }

    public void SendResultsStart(SqlDataRecord record)
    {
        if (IsSendingResults) throw new InvalidOperationException("Um resultado já está aberto.");
        send(1, record.Metadata.Select(m => (object)new object[] { m.Name, (int)m.SqlDbType, checked((int)m.MaxLength), m.Precision, m.Scale }).ToArray());
        columns = record.Metadata;
    }

    public void SendResultsRow(SqlDataRecord record)
    {
        if (columns == null || !columns.SequenceEqual(record.Metadata)) throw new InvalidOperationException("Metadados diferentes do resultado aberto.");
        send(2, record.Values);
    }

    public void SendResultsEnd()
    {
        if (!IsSendingResults) throw new InvalidOperationException("Nenhum resultado aberto.");
        send(3, []);
        columns = null;
    }
}

public sealed class SqlMetaData : IEquatable<SqlMetaData>
{
    public static readonly long Max = -1;
    public SqlMetaData(string name, SqlDbType dbType) : this(name, dbType, 0, 0, 0) { }
    public SqlMetaData(string name, SqlDbType dbType, long maxLength) : this(name, dbType, maxLength, 0, 0) { }
    public SqlMetaData(string name, SqlDbType dbType, byte precision, byte scale) : this(name, dbType, 0, precision, scale) { }
    public SqlMetaData(string name, SqlDbType dbType, long maxLength, long locale, SqlCompareOptions compareOptions) : this(name, dbType, maxLength, 0, 0)
    { LocaleId = locale; CompareOptions = compareOptions; }
    private SqlMetaData(string name, SqlDbType type, long length, byte precision, byte scale)
    { Name = name; SqlDbType = type; MaxLength = length; Precision = precision; Scale = scale; }
    public string Name { get; }
    public SqlDbType SqlDbType { get; }
    public long MaxLength { get; }
    public byte Precision { get; }
    public byte Scale { get; }
    public long LocaleId { get; }
    public SqlCompareOptions CompareOptions { get; }
    public string TypeName => SqlDbType.ToString();
    public bool Equals(SqlMetaData? other) => other != null && Name == other.Name && SqlDbType == other.SqlDbType
        && MaxLength == other.MaxLength && Precision == other.Precision && Scale == other.Scale && LocaleId == other.LocaleId && CompareOptions == other.CompareOptions;
    public override bool Equals(object? obj) => Equals(obj as SqlMetaData);
    public override int GetHashCode() => HashCode.Combine(Name, SqlDbType, MaxLength, Precision, Scale, LocaleId, CompareOptions);
}

public class SqlDataRecord : IDataRecord
{
    internal SqlMetaData[] Metadata { get; }
    internal object[] Values { get; }
    public SqlDataRecord(params SqlMetaData[] metaData)
    {
        Metadata = (SqlMetaData[])metaData.Clone();
        Values = new object[Metadata.Length];
        Array.Fill(Values, DBNull.Value);
    }
    public virtual int FieldCount => Values.Length;
    public virtual object this[int ordinal] => GetValue(ordinal);
    public virtual object this[string name] => GetValue(GetOrdinal(name));
    public virtual SqlMetaData GetSqlMetaData(int ordinal) => Metadata[ordinal];
    public virtual string GetName(int ordinal) => Metadata[ordinal].Name;
    public virtual string GetDataTypeName(int ordinal) => Metadata[ordinal].TypeName;
    public virtual Type GetFieldType(int ordinal) => SqlDataReader.FieldType(Metadata[ordinal].SqlDbType);
    public virtual int GetOrdinal(string name) => SqlDataReader.Ordinal(Metadata.Select(m => m.Name), name);
    public virtual object GetSqlValue(int ordinal) => SqlDataReader.ProviderValue(Values[ordinal], Metadata[ordinal].SqlDbType);
    public virtual object GetValue(int ordinal) => SqlDataReader.CommonValue(Values[ordinal]);
    public virtual int GetValues(object[] values) => SqlDataReader.CopyValues(values, FieldCount, GetValue);
    public virtual int GetSqlValues(object[] values) => SqlDataReader.CopyValues(values, FieldCount, GetSqlValue);
    public virtual void SetValue(int ordinal, object value) => Values[ordinal] = value ?? DBNull.Value;
    public virtual int SetValues(params object[] values) => SqlDataReader.CopyValues(Values, values.Length, i => values[i] ?? DBNull.Value);
    public virtual void SetDBNull(int ordinal) => SetValue(ordinal, DBNull.Value);
    public virtual bool IsDBNull(int ordinal) => Values[ordinal] is DBNull or INullable { IsNull: true };
    public virtual bool GetBoolean(int i) => (bool)GetValue(i);
    public virtual byte GetByte(int i) => (byte)GetValue(i);
    public virtual short GetInt16(int i) => (short)GetValue(i);
    public virtual int GetInt32(int i) => (int)GetValue(i);
    public virtual long GetInt64(int i) => (long)GetValue(i);
    public virtual float GetFloat(int i) => (float)GetValue(i);
    public virtual double GetDouble(int i) => (double)GetValue(i);
    public virtual decimal GetDecimal(int i) => (decimal)GetValue(i);
    public virtual string GetString(int i) => (string)GetValue(i);
    public virtual char GetChar(int i) => GetString(i)[0];
    public virtual DateTime GetDateTime(int i) => (DateTime)GetValue(i);
    public virtual Guid GetGuid(int i) => (Guid)GetValue(i);
    public virtual long GetBytes(int i, long offset, byte[]? buffer, int index, int length) => SqlDataReader.CopyBuffer((byte[])GetValue(i), offset, buffer, index, length);
    public virtual long GetChars(int i, long offset, char[]? buffer, int index, int length) => SqlDataReader.CopyBuffer(GetString(i).ToCharArray(), offset, buffer, index, length);
    public virtual IDataReader GetData(int i) => throw new NotSupportedException();
    public virtual void SetBoolean(int i, bool value) => SetValue(i, value);
    public virtual void SetByte(int i, byte value) => SetValue(i, value);
    public virtual void SetInt16(int i, short value) => SetValue(i, value);
    public virtual void SetInt32(int i, int value) => SetValue(i, value);
    public virtual void SetInt64(int i, long value) => SetValue(i, value);
    public virtual void SetFloat(int i, float value) => SetValue(i, value);
    public virtual void SetDouble(int i, double value) => SetValue(i, value);
    public virtual void SetDecimal(int i, decimal value) => SetValue(i, value);
    public virtual void SetString(int i, string value) => SetValue(i, value);
    public virtual void SetChar(int i, char value) => SetString(i, value.ToString());
    public virtual void SetDateTime(int i, DateTime value) => SetValue(i, value);
    public virtual void SetGuid(int i, Guid value) => SetValue(i, value);
    public virtual void SetBytes(int i, long offset, byte[] buffer, int index, int length) =>
        SetValue(i, WriteBuffer(IsDBNull(i) ? [] : (byte[])GetValue(i), offset, buffer, index, length));
    public virtual void SetChars(int i, long offset, char[] buffer, int index, int length) =>
        SetValue(i, new string(WriteBuffer(IsDBNull(i) ? [] : GetString(i).ToCharArray(), offset, buffer, index, length)));
    private static T[] WriteBuffer<T>(T[] value, long offset, T[] buffer, int index, int length)
    {
        if (offset < 0 || offset > value.Length) throw new ArgumentOutOfRangeException(nameof(offset));
        var source = buffer.AsSpan(index, length);
        int end = checked((int)offset + length);
        if (end > value.Length) Array.Resize(ref value, end);
        source.CopyTo(value.AsSpan((int)offset));
        return value;
    }
    public virtual void SetSqlBoolean(int i, SqlBoolean value) => SetValue(i, value);
    public virtual void SetSqlByte(int i, SqlByte value) => SetValue(i, value);
    public virtual void SetSqlInt16(int i, SqlInt16 value) => SetValue(i, value);
    public virtual void SetSqlInt32(int i, SqlInt32 value) => SetValue(i, value);
    public virtual void SetSqlInt64(int i, SqlInt64 value) => SetValue(i, value);
    public virtual void SetSqlSingle(int i, SqlSingle value) => SetValue(i, value);
    public virtual void SetSqlDouble(int i, SqlDouble value) => SetValue(i, value);
    public virtual void SetSqlDecimal(int i, SqlDecimal value) => SetValue(i, value);
    public virtual void SetSqlMoney(int i, SqlMoney value) => SetValue(i, value);
    public virtual void SetSqlString(int i, SqlString value) => SetValue(i, value);
    public virtual void SetSqlChars(int i, SqlChars value) => SetValue(i, value);
    public virtual void SetSqlBinary(int i, SqlBinary value) => SetValue(i, value);
    public virtual void SetSqlBytes(int i, SqlBytes value) => SetValue(i, value);
    public virtual void SetSqlDateTime(int i, SqlDateTime value) => SetValue(i, value);
    public virtual void SetSqlGuid(int i, SqlGuid value) => SetValue(i, value);
    public virtual void SetSqlXml(int i, SqlXml value) => SetValue(i, value);
    public virtual SqlBoolean GetSqlBoolean(int i) => (SqlBoolean)GetSqlValue(i);
    public virtual SqlByte GetSqlByte(int i) => (SqlByte)GetSqlValue(i);
    public virtual SqlInt16 GetSqlInt16(int i) => (SqlInt16)GetSqlValue(i);
    public virtual SqlInt32 GetSqlInt32(int i) => (SqlInt32)GetSqlValue(i);
    public virtual SqlInt64 GetSqlInt64(int i) => (SqlInt64)GetSqlValue(i);
    public virtual SqlSingle GetSqlSingle(int i) => (SqlSingle)GetSqlValue(i);
    public virtual SqlDouble GetSqlDouble(int i) => (SqlDouble)GetSqlValue(i);
    public virtual SqlDecimal GetSqlDecimal(int i) => (SqlDecimal)GetSqlValue(i);
    public virtual SqlMoney GetSqlMoney(int i) => (SqlMoney)GetSqlValue(i);
    public virtual SqlString GetSqlString(int i) => (SqlString)GetSqlValue(i);
    public virtual SqlChars GetSqlChars(int i) => IsDBNull(i) ? SqlChars.Null : new(GetString(i).ToCharArray());
    public virtual SqlBinary GetSqlBinary(int i) => (SqlBinary)GetSqlValue(i);
    public virtual SqlBytes GetSqlBytes(int i) => IsDBNull(i) ? SqlBytes.Null : new((byte[])GetValue(i));
    public virtual SqlDateTime GetSqlDateTime(int i) => (SqlDateTime)GetSqlValue(i);
    public virtual SqlGuid GetSqlGuid(int i) => (SqlGuid)GetSqlValue(i);
    public virtual SqlXml GetSqlXml(int i) => (SqlXml)GetSqlValue(i);
}
