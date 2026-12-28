import com.microsoft.sqlserver.jdbc.SQLServerConnectionPoolDataSource;
import java.sql.Connection;
import java.sql.ResultSet;
import java.sql.SQLException;
import javax.sql.PooledConnection;

class DriverTests {
    public static void main(String[] args) {
        String senha = System.getenv("CASSQL_DRIVER_TEST_PASSWORD");
        try {
            if (args.length != 1 || !args[0].matches("(127\\.0\\.0\\.1|\\[::1\\]):[0-9]{4,5}")) {
                throw new IllegalArgumentException("Informe 127.0.0.1:porta ou [::1]:porta para o servidor descartável");
            }
            int separador = args[0].lastIndexOf(':');
            int porta = Integer.parseInt(args[0].substring(separador + 1));
            if (porta < 1024 || porta == 1433 || porta > 65535 || senha == null || senha.isEmpty()) {
                throw new IllegalArgumentException("Use porta alta e defina CASSQL_DRIVER_TEST_PASSWORD");
            }
            var fonte = new SQLServerConnectionPoolDataSource();
            fonte.setServerName(args[0].substring(0, separador).replace("[", "").replace("]", ""));
            fonte.setPortNumber(porta);
            fonte.setDatabaseName("tempdb");
            fonte.setEncrypt("false");
            fonte.setTrustServerCertificate(true);
            fonte.setLoginTimeout(5);
            fonte.setDisableStatementPooling(false);
            fonte.setStatementPoolingCacheSize(10);
            fonte.setEnablePrepareOnFirstPreparedStatementCall(true);

            PooledConnection pool = fonte.getPooledConnection("sa", senha);
            try {
                String spid;
                try (Connection primeira = pool.getConnection()) {
                    spid = consultar(primeira, "SELECT @@SPID");
                    parametro(primeira, 17);
                    try (var comando = primeira.createStatement()) {
                        comando.execute("USE master");
                    }
                    conferir("master".equals(consultar(primeira, "SELECT DB_NAME()")), "USE master não funcionou");
                }
                try (Connection segunda = pool.getConnection()) {
                    conferir(spid.equals(consultar(segunda, "SELECT @@SPID")), "O pool não reutilizou o SPID");
                    var banco = consultar(segunda, "SELECT DB_NAME()");
                    conferir("tempdb".equals(banco) && banco.equals(segunda.getCatalog()), "Banco do pool incorreto: " + banco);
                    parametro(segunda, 18);
                }
            } finally {
                pool.close();
            }
            System.out.println("JDBC 13.6.3: reset e comandos preparados aprovados");
        } catch (Exception erro) {
            var mensagem = erro.getMessage();
            System.err.println(senha == null || senha.isEmpty() ? mensagem : mensagem.replace(senha, "[oculto]"));
            System.exit(1);
        }
    }

    private static String consultar(Connection conexao, String sql) throws SQLException {
        try (var comando = conexao.createStatement()) {
            comando.setQueryTimeout(5);
            try (ResultSet resultado = comando.executeQuery(sql)) {
                conferir(resultado.next(), "Consulta sem resultado: " + sql);
                return resultado.getString(1);
            }
        }
    }

    private static void parametro(Connection conexao, int valor) throws SQLException {
        try (var comando = conexao.prepareStatement("SELECT CAST(? AS int)")) {
            comando.setQueryTimeout(5);
            comando.setInt(1, valor);
            try (var resultado = comando.executeQuery()) {
                conferir(resultado.next() && resultado.getInt(1) == valor, "Valor preparado incorreto");
            }
        }
    }

    private static void conferir(boolean condicao, String mensagem) throws SQLException {
        if (!condicao) {
            throw new SQLException(mensagem);
        }
    }
}
