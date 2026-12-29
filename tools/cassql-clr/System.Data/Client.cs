using System.Collections;
using System.ComponentModel;
using System.Data.Common;
using System.Data.SqlTypes;
using Microsoft.SqlServer.Server;

namespace System.Data.SqlClient;

public sealed class SqlException : DbException
{
    internal SqlException(int number, string message) : base(message) { Number = number; }
    public int Number { get; }
}

public sealed class SqlConnection : DbConnection
{
    private string connectionString = "";
    private SqlContext.Invocation? context;
    public SqlConnection() { }
    public SqlConnection(string connectionString) => ConnectionString = connectionString;
    [System.Diagnostics.CodeAnalysis.AllowNull]
    public override string ConnectionString
    {
        get => connectionString;
        set { if (context != null) throw new InvalidOperationException(); connectionString = value ?? ""; }
    }
    public override string Database => "";
    public override string DataSource => "";
    public override string ServerVersion => "";
    public override ConnectionState State => context == null ? ConnectionState.Closed : ConnectionState.Open;
    public override void Open()
    {
        var builder = new DbConnectionStringBuilder { ConnectionString = connectionString };
        if (builder.Count != 1 || !builder.TryGetValue("context connection", out var value) || !bool.TryParse(value.ToString(), out bool enabled) || !enabled)
            throw new SqlException(40517, "Apenas context connection=true é suportado.");
        var current = SqlContext.Current;
        if (current.ConnectionOpen) throw new InvalidOperationException("Já existe uma conexão de contexto aberta.");
        current.ConnectionOpen = true;
        context = current;
    }
    private SqlDataReader? reader;
    internal SqlDataReader Execute(SqlCommand command)
    {
        if (context == null || !ReferenceEquals(context, SqlContext.Current) || context.ReaderOpen) throw new InvalidOperationException("Conexão fechada ou leitor já aberto.");
        if (command.CommandType is not (CommandType.Text or CommandType.StoredProcedure)) throw new SqlException(40517, "CommandType não suportado.");
        SqlParameter[] parameters = command.Parameters.Cast<SqlParameter>().ToArray();
        var values = parameters.Select(p => new object[] { p.ParameterName, (int)p.Direction, p.HasSqlType ? (int)p.SqlDbType : -1,
            p.Size, p.Precision, p.Scale, p.Value ?? DBNull.Value }).ToArray();
        context.ReaderOpen = true;
        var active = context;
        reader = new(active.Execute(command.CommandText, (int)command.CommandType, values).GetEnumerator(), parameters, () => active.ReaderOpen = false);
        try { reader.NextResult(); return reader; }
        catch { reader.Close(); throw; }
    }
    public override void Close()
    {
        try { reader?.Close(); }
        finally { reader = null; if (context != null) { context.ConnectionOpen = false; context = null; } }
    }
    protected override void Dispose(bool disposing) { if (disposing) Close(); base.Dispose(disposing); }
    public override void ChangeDatabase(string databaseName) => throw new SqlException(40517, "ChangeDatabase não é suportado na conexão de contexto.");
    public new SqlCommand CreateCommand() => new("", this);
    protected override DbCommand CreateDbCommand() => CreateCommand();
    public new SqlTransaction BeginTransaction() => BeginTransaction(IsolationLevel.Unspecified);
    public new SqlTransaction BeginTransaction(IsolationLevel level) => throw new SqlException(40517, "Use BEGIN TRAN por texto na conexão de contexto.");
    protected override DbTransaction BeginDbTransaction(IsolationLevel level) => BeginTransaction(level);
}

public sealed class SqlTransaction : DbTransaction
{
    private SqlTransaction() { }
    protected override DbConnection? DbConnection => null;
    public override IsolationLevel IsolationLevel => IsolationLevel.Unspecified;
    public override void Commit() => throw new NotSupportedException();
    public override void Rollback() => throw new NotSupportedException();
}

public sealed class SqlCommand : DbCommand
{
    public SqlCommand() { }
    public SqlCommand(string cmdText) => CommandText = cmdText;
    public SqlCommand(string cmdText, SqlConnection connection) : this(cmdText) => Connection = connection;
    public SqlCommand(string cmdText, SqlConnection connection, SqlTransaction transaction) : this(cmdText, connection) => Transaction = transaction;
    [System.Diagnostics.CodeAnalysis.AllowNull]
    public override string CommandText { get; set; } = "";
    public override int CommandTimeout { get; set; } = 30;
    public override CommandType CommandType { get; set; } = CommandType.Text;
    public override bool DesignTimeVisible { get; set; }
    public override UpdateRowSource UpdatedRowSource { get; set; }
    public new SqlConnection? Connection { get; set; }
    public new SqlTransaction? Transaction { get; set; }
    public new SqlParameterCollection Parameters { get; } = new();
    protected override DbConnection? DbConnection { get => Connection; set => Connection = (SqlConnection?)value; }
    protected override DbTransaction? DbTransaction { get => Transaction; set => Transaction = (SqlTransaction?)value; }
    protected override DbParameterCollection DbParameterCollection => Parameters;
    public new SqlParameter CreateParameter() => new();
    protected override DbParameter CreateDbParameter() => CreateParameter();
    public override void Prepare() { }
    public override void Cancel() => throw new SqlException(40517, "Cancel na conexão de contexto não é suportado.");
    public new SqlDataReader ExecuteReader() => ExecuteReader(CommandBehavior.Default);
    public new SqlDataReader ExecuteReader(CommandBehavior behavior)
    {
        if ((behavior & ~(CommandBehavior.CloseConnection | CommandBehavior.SequentialAccess)) != 0)
            throw new SqlException(40517, "CommandBehavior não suportado na conexão de contexto.");
        var connection = Connection ?? throw new InvalidOperationException("Comando sem conexão.");
        var reader = connection.Execute(this);
        if (behavior.HasFlag(CommandBehavior.CloseConnection)) reader.CloseConnection = connection;
        return reader;
    }
    protected override DbDataReader ExecuteDbDataReader(CommandBehavior behavior) => ExecuteReader(behavior);
    public override int ExecuteNonQuery() { using var reader = ExecuteReader(); reader.Close(); return reader.RecordsAffected; }
    public override object? ExecuteScalar() { using var reader = ExecuteReader(); return reader.FieldCount != 0 && reader.Read() ? reader.GetValue(0) : null; }
}

public sealed class SqlParameter : DbParameter
{
    private SqlDbType? type;
    public SqlParameter() { }
    public SqlParameter(string parameterName, object value) { ParameterName = parameterName; Value = value; }
    public SqlParameter(string parameterName, SqlDbType dbType) { ParameterName = parameterName; SqlDbType = dbType; }
    public SqlParameter(string parameterName, SqlDbType dbType, int size) : this(parameterName, dbType) => Size = size;
    public SqlParameter(string parameterName, SqlDbType dbType, int size, string sourceColumn) : this(parameterName, dbType, size) => SourceColumn = sourceColumn;
    internal bool HasSqlType => type.HasValue;
    public SqlDbType SqlDbType { get => type ?? SqlDataReader.InferSqlType(Value); set => type = value; }
    public override DbType DbType
    {
        get => SqlDbType switch
        {
            SqlDbType.Bit => DbType.Boolean, SqlDbType.TinyInt => DbType.Byte, SqlDbType.SmallInt => DbType.Int16, SqlDbType.Int => DbType.Int32, SqlDbType.BigInt => DbType.Int64,
            SqlDbType.Real => DbType.Single, SqlDbType.Float => DbType.Double, SqlDbType.Decimal => DbType.Decimal, SqlDbType.Money => DbType.Currency,
            SqlDbType.NChar => DbType.StringFixedLength, SqlDbType.NVarChar => DbType.String, SqlDbType.Binary or SqlDbType.VarBinary => DbType.Binary,
            SqlDbType.Date => DbType.Date, SqlDbType.DateTime => DbType.DateTime, SqlDbType.DateTime2 => DbType.DateTime2, SqlDbType.Time => DbType.Time,
            SqlDbType.DateTimeOffset => DbType.DateTimeOffset, SqlDbType.UniqueIdentifier => DbType.Guid, SqlDbType.Xml => DbType.Xml, _ => DbType.Object
        };
        set => SqlDbType = value switch
        {
            DbType.Boolean => SqlDbType.Bit, DbType.Byte => SqlDbType.TinyInt, DbType.Int16 => SqlDbType.SmallInt, DbType.Int32 => SqlDbType.Int, DbType.Int64 => SqlDbType.BigInt,
            DbType.Single => SqlDbType.Real, DbType.Double => SqlDbType.Float, DbType.Decimal => SqlDbType.Decimal, DbType.Currency => SqlDbType.Money,
            DbType.StringFixedLength => SqlDbType.NChar, DbType.String => SqlDbType.NVarChar, DbType.Binary => SqlDbType.VarBinary,
            DbType.Date => SqlDbType.Date, DbType.DateTime => SqlDbType.DateTime, DbType.DateTime2 => SqlDbType.DateTime2, DbType.Time => SqlDbType.Time,
            DbType.DateTimeOffset => SqlDbType.DateTimeOffset, DbType.Guid => SqlDbType.UniqueIdentifier, DbType.Xml => SqlDbType.Xml,
            _ => throw new SqlException(40517, "DbType não suportado na conexão de contexto.")
        };
    }
    public override ParameterDirection Direction { get; set; } = ParameterDirection.Input;
    public override bool IsNullable { get; set; }
    [System.Diagnostics.CodeAnalysis.AllowNull] public override string ParameterName { get; set; } = "";
    [System.Diagnostics.CodeAnalysis.AllowNull] public override string SourceColumn { get; set; } = "";
    public override bool SourceColumnNullMapping { get; set; }
    public override int Size { get; set; }
    public override byte Precision { get; set; }
    public override byte Scale { get; set; }
    public override object? Value { get; set; }
    public override void ResetDbType() => type = null;
    public void ResetSqlDbType() => type = null;
}

public sealed class SqlParameterCollection : DbParameterCollection
{
    private readonly List<SqlParameter> parameters = [];
    public override int Count => parameters.Count;
    public override object SyncRoot => ((ICollection)parameters).SyncRoot;
    public new SqlParameter this[int index] { get => parameters[index]; set => parameters[index] = value; }
    public new SqlParameter this[string name] { get => this[Find(name)]; set => this[Find(name)] = value; }
    private int Find(string name) => IndexOf(name) is int i and >= 0 ? i : throw new IndexOutOfRangeException(name);
    public SqlParameter Add(SqlParameter value) { parameters.Add(value); return value; }
    public SqlParameter Add(string name, SqlDbType type) => Add(new SqlParameter(name, type));
    public SqlParameter Add(string name, SqlDbType type, int size) => Add(new SqlParameter(name, type, size));
    public SqlParameter Add(string name, SqlDbType type, int size, string column) => Add(new SqlParameter(name, type, size, column));
    public SqlParameter AddWithValue(string name, object value) => Add(new SqlParameter(name, value));
    public override int Add(object value) { Add((SqlParameter)value); return Count - 1; }
    public override void AddRange(Array values) { foreach (var value in values) Add(value!); }
    public void AddRange(SqlParameter[] values) => parameters.AddRange(values);
    public override void Clear() => parameters.Clear();
    public override bool Contains(object value) => IndexOf(value) >= 0;
    public override bool Contains(string value) => IndexOf(value) >= 0;
    public override void CopyTo(Array array, int index) => ((ICollection)parameters).CopyTo(array, index);
    public override IEnumerator GetEnumerator() => parameters.GetEnumerator();
    public override int IndexOf(object value) => value is SqlParameter p ? parameters.IndexOf(p) : -1;
    public override int IndexOf(string name) => parameters.FindIndex(p => string.Equals(p.ParameterName, name, StringComparison.OrdinalIgnoreCase));
    public override void Insert(int index, object value) => parameters.Insert(index, (SqlParameter)value);
    public override void Remove(object value) => parameters.Remove((SqlParameter)value);
    public override void RemoveAt(int index) => parameters.RemoveAt(index);
    public override void RemoveAt(string name) => RemoveAt(Find(name));
    protected override DbParameter GetParameter(int index) => this[index];
    protected override DbParameter GetParameter(string name) => this[name];
    protected override void SetParameter(int index, DbParameter value) => this[index] = (SqlParameter)value;
    protected override void SetParameter(string name, DbParameter value) => this[name] = (SqlParameter)value;
}

public sealed class SqlDataReader : DbDataReader
{
    private readonly IEnumerator<object[]> source;
    private readonly SqlParameter[] parameters;
    private readonly Action close;
    private object[][] columns = [];
    private object[][] rows = [];
    private int next;
    private object[]? current;
    private bool done, closed, end = true;
    private int affected = -1;
    internal SqlConnection? CloseConnection;
    internal SqlDataReader(IEnumerator<object[]> source, SqlParameter[] parameters, Action close)
    { this.source = source; this.parameters = parameters; this.close = close; }

    private object[] Receive()
    {
        try
        {
            if (!source.MoveNext()) throw new InvalidOperationException("Resposta de contexto incompleta.");
            return source.Current;
        }
        catch { done = true; throw; }
    }
    public override bool NextResult()
    {
        if (closed) throw new InvalidOperationException();
        while (Read()) { }
        columns = [];
        if (done) return false;
        var frame = Receive();
        if ((int)frame[0] == 3)
        {
            done = true;
            affected = (int)frame[1];
            foreach (var item in (object[][])frame[2])
            {
                var parameter = parameters[(int)item[0]];
                parameter.Value = parameter.Value is INullable ? ProviderValue(item[1], parameter.SqlDbType) : item[1];
            }
            return false;
        }
        if ((int)frame[0] != 0) throw new InvalidOperationException("Esperado início de resultado.");
        columns = (object[][])frame[1];
        rows = [];
        next = 0;
        end = false;
        return true;
    }
    private bool More()
    {
        if (end || done) return false;
        if (next < rows.Length) return true;
        var frame = Receive();
        if ((int)frame[0] == 2) { end = true; return false; }
        if ((int)frame[0] != 1) throw new InvalidOperationException("Esperado bloco de linhas.");
        rows = (object[][])frame[1];
        next = 0;
        return true;
    }
    public override bool Read()
    {
        if (closed) throw new InvalidOperationException();
        current = More() ? rows[next++] : null;
        return current != null;
    }
    public override void Close()
    {
        if (closed) return;
        try { while (NextResult()) { } }
        finally { closed = true; source.Dispose(); close(); CloseConnection?.Close(); }
    }
    public override int Depth => 0;
    public override int FieldCount => columns.Length;
    public override bool HasRows => current != null || More();
    public override bool IsClosed => closed;
    public override int RecordsAffected => affected;
    public override object this[int ordinal] => GetValue(ordinal);
    public override object this[string name] => GetValue(GetOrdinal(name));
    public override string GetName(int ordinal) => (string)columns[ordinal][0];
    internal SqlDbType GetSqlDbType(int ordinal) => (SqlDbType)(int)columns[ordinal][1];
    public override string GetDataTypeName(int ordinal) => GetSqlDbType(ordinal).ToString();
    public override Type GetFieldType(int ordinal) => FieldType(GetSqlDbType(ordinal));
    public override int GetOrdinal(string name) => Ordinal(columns.Select(c => (string)c[0]), name);
    private object Raw(int ordinal) => (current ?? throw new InvalidOperationException("Leitor fora de uma linha."))[ordinal];
    public override object GetValue(int ordinal) => CommonValue(Raw(ordinal));
    public object GetSqlValue(int ordinal) => ProviderValue(Raw(ordinal), GetSqlDbType(ordinal));
    public override object GetProviderSpecificValue(int ordinal) => GetSqlValue(ordinal);
    public override int GetValues(object[] values) => CopyValues(values, FieldCount, GetValue);
    public int GetSqlValues(object[] values) => CopyValues(values, FieldCount, GetSqlValue);
    public override int GetProviderSpecificValues(object[] values) => GetSqlValues(values);
    public override bool IsDBNull(int i) => Raw(i) is DBNull or INullable { IsNull: true };
    public override bool GetBoolean(int i) => (bool)GetValue(i);
    public override byte GetByte(int i) => (byte)GetValue(i);
    public override short GetInt16(int i) => (short)GetValue(i);
    public override int GetInt32(int i) => (int)GetValue(i);
    public override long GetInt64(int i) => (long)GetValue(i);
    public override float GetFloat(int i) => (float)GetValue(i);
    public override double GetDouble(int i) => (double)GetValue(i);
    public override decimal GetDecimal(int i) => (decimal)GetValue(i);
    public override string GetString(int i) => (string)GetValue(i);
    public override char GetChar(int i) => GetString(i)[0];
    public override DateTime GetDateTime(int i) => (DateTime)GetValue(i);
    public DateTimeOffset GetDateTimeOffset(int i) => (DateTimeOffset)GetValue(i);
    public TimeSpan GetTimeSpan(int i) => (TimeSpan)GetValue(i);
    public override Guid GetGuid(int i) => (Guid)GetValue(i);
    public override long GetBytes(int i, long offset, byte[]? buffer, int index, int length) => CopyBuffer((byte[])GetValue(i), offset, buffer, index, length);
    public override long GetChars(int i, long offset, char[]? buffer, int index, int length) => CopyBuffer(GetString(i).ToCharArray(), offset, buffer, index, length);
    public SqlBoolean GetSqlBoolean(int i) => (SqlBoolean)GetSqlValue(i);
    public SqlByte GetSqlByte(int i) => (SqlByte)GetSqlValue(i);
    public SqlInt16 GetSqlInt16(int i) => (SqlInt16)GetSqlValue(i);
    public SqlInt32 GetSqlInt32(int i) => (SqlInt32)GetSqlValue(i);
    public SqlInt64 GetSqlInt64(int i) => (SqlInt64)GetSqlValue(i);
    public SqlSingle GetSqlSingle(int i) => (SqlSingle)GetSqlValue(i);
    public SqlDouble GetSqlDouble(int i) => (SqlDouble)GetSqlValue(i);
    public SqlDecimal GetSqlDecimal(int i) => (SqlDecimal)GetSqlValue(i);
    public SqlMoney GetSqlMoney(int i) => (SqlMoney)GetSqlValue(i);
    public SqlString GetSqlString(int i) => (SqlString)GetSqlValue(i);
    public SqlChars GetSqlChars(int i) => IsDBNull(i) ? SqlChars.Null : new(GetString(i).ToCharArray());
    public SqlBinary GetSqlBinary(int i) => (SqlBinary)GetSqlValue(i);
    public SqlBytes GetSqlBytes(int i) => IsDBNull(i) ? SqlBytes.Null : new((byte[])GetValue(i));
    public SqlDateTime GetSqlDateTime(int i) => (SqlDateTime)GetSqlValue(i);
    public SqlGuid GetSqlGuid(int i) => (SqlGuid)GetSqlValue(i);
    public SqlXml GetSqlXml(int i) => (SqlXml)GetSqlValue(i);
    public override IEnumerator GetEnumerator() => new DbEnumerator(this);

    internal static int Ordinal(IEnumerable<string> names, string name)
    {
        var entries = names.ToArray();
        int index = Array.IndexOf(entries, name);
        if (index < 0) index = Array.FindIndex(entries, candidate => string.Equals(candidate, name, StringComparison.OrdinalIgnoreCase));
        return index >= 0 ? index : throw new IndexOutOfRangeException(name);
    }
    internal static int CopyValues(object[] output, int count, Func<int, object> value)
    { count = Math.Min(count, output.Length); for (int i = 0; i < count; i++) output[i] = value(i); return count; }
    internal static long CopyBuffer<T>(T[] input, long offset, T[]? output, int index, int length)
    {
        if (output == null) return input.LongLength;
        ArgumentOutOfRangeException.ThrowIfNegative(offset);
        ArgumentOutOfRangeException.ThrowIfNegative(length);
        if (offset >= input.LongLength) return 0;
        int size = Math.Min(length, input.Length - (int)offset);
        Array.Copy(input, (int)offset, output, index, size);
        return size;
    }
    internal static object CommonValue(object value) => value switch
    {
        INullable { IsNull: true } => DBNull.Value,
        SqlBoolean v => v.Value, SqlByte v => v.Value, SqlInt16 v => v.Value, SqlInt32 v => v.Value, SqlInt64 v => v.Value,
        SqlSingle v => v.Value, SqlDouble v => v.Value, SqlDecimal v => v.Value, SqlMoney v => v.Value,
        SqlString v => v.Value, SqlChars v => new string(v.Value), SqlBinary v => v.Value, SqlBytes v => v.Value,
        SqlDateTime v => v.Value, SqlGuid v => v.Value, SqlXml v => v.Value, _ => value
    };
    internal static object ProviderValue(object value, SqlDbType type)
    {
        if (value is SqlChars chars && type is SqlDbType.NChar or SqlDbType.NVarChar or SqlDbType.NText)
            return chars.IsNull ? SqlString.Null : new SqlString(new string(chars.Value));
        if (value is SqlBytes bytes && type is SqlDbType.Binary or SqlDbType.VarBinary or SqlDbType.Image or SqlDbType.Timestamp)
            return bytes.IsNull ? SqlBinary.Null : new SqlBinary(bytes.Value);
        if (value is INullable) return value;
        bool isNull = value is DBNull;
        return type switch
        {
            SqlDbType.Bit => isNull ? SqlBoolean.Null : new SqlBoolean((bool)value), SqlDbType.TinyInt => isNull ? SqlByte.Null : new SqlByte((byte)value),
            SqlDbType.SmallInt => isNull ? SqlInt16.Null : new SqlInt16((short)value), SqlDbType.Int => isNull ? SqlInt32.Null : new SqlInt32((int)value),
            SqlDbType.BigInt => isNull ? SqlInt64.Null : new SqlInt64((long)value), SqlDbType.Real => isNull ? SqlSingle.Null : new SqlSingle((float)value),
            SqlDbType.Float => isNull ? SqlDouble.Null : new SqlDouble((double)value), SqlDbType.Decimal => isNull ? SqlDecimal.Null : new SqlDecimal((decimal)value),
            SqlDbType.Money or SqlDbType.SmallMoney => isNull ? SqlMoney.Null : new SqlMoney((decimal)value),
            SqlDbType.NChar or SqlDbType.NVarChar or SqlDbType.NText or SqlDbType.VarChar or SqlDbType.Char or SqlDbType.Text => isNull ? SqlString.Null : new SqlString((string)value),
            SqlDbType.Binary or SqlDbType.VarBinary or SqlDbType.Image or SqlDbType.Timestamp => isNull ? SqlBinary.Null : new SqlBinary((byte[])value),
            SqlDbType.DateTime or SqlDbType.SmallDateTime => isNull ? SqlDateTime.Null : new SqlDateTime((DateTime)value),
            SqlDbType.UniqueIdentifier => isNull ? SqlGuid.Null : new SqlGuid((Guid)value), SqlDbType.Xml when isNull => SqlXml.Null,
            _ => value
        };
    }
    internal static Type FieldType(SqlDbType type) => type switch
    {
        SqlDbType.Bit => typeof(bool), SqlDbType.TinyInt => typeof(byte), SqlDbType.SmallInt => typeof(short), SqlDbType.Int => typeof(int), SqlDbType.BigInt => typeof(long),
        SqlDbType.Real => typeof(float), SqlDbType.Float => typeof(double), SqlDbType.Decimal or SqlDbType.Money or SqlDbType.SmallMoney => typeof(decimal),
        SqlDbType.NChar or SqlDbType.NVarChar or SqlDbType.NText or SqlDbType.VarChar or SqlDbType.Char or SqlDbType.Text or SqlDbType.Xml => typeof(string),
        SqlDbType.Binary or SqlDbType.VarBinary or SqlDbType.Image or SqlDbType.Timestamp => typeof(byte[]),
        SqlDbType.Date or SqlDbType.DateTime or SqlDbType.DateTime2 or SqlDbType.SmallDateTime => typeof(DateTime),
        SqlDbType.DateTimeOffset => typeof(DateTimeOffset), SqlDbType.Time => typeof(TimeSpan), SqlDbType.UniqueIdentifier => typeof(Guid), _ => typeof(object)
    };
    internal static SqlDbType InferSqlType(object? value) => value switch
    {
        bool or SqlBoolean => SqlDbType.Bit, byte or SqlByte => SqlDbType.TinyInt, short or SqlInt16 => SqlDbType.SmallInt, int or SqlInt32 => SqlDbType.Int,
        long or SqlInt64 => SqlDbType.BigInt, float or SqlSingle => SqlDbType.Real, double or SqlDouble => SqlDbType.Float, decimal or SqlDecimal => SqlDbType.Decimal,
        SqlMoney => SqlDbType.Money, string or SqlString or SqlChars => SqlDbType.NVarChar, byte[] or SqlBinary or SqlBytes => SqlDbType.VarBinary,
        DateTime or SqlDateTime => SqlDbType.DateTime, DateTimeOffset => SqlDbType.DateTimeOffset, TimeSpan => SqlDbType.Time,
        Guid or SqlGuid => SqlDbType.UniqueIdentifier, SqlXml => SqlDbType.Xml, _ => SqlDbType.NVarChar
    };
}
