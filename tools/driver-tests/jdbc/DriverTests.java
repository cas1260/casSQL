import com.microsoft.sqlserver.jdbc.SQLServerConnectionPoolDataSource;
import com.microsoft.sqlserver.jdbc.SQLServerDataSource;
import java.math.BigDecimal;
import java.nio.charset.StandardCharsets;
import java.sql.Connection;
import java.sql.ResultSet;
import java.sql.SQLException;
import java.util.ArrayList;
import java.util.List;
import java.util.UUID;
import java.util.regex.Pattern;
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
            if (brokerELedger(args[0], separador, porta, senha) > 0) {
                System.exit(1);
            }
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

    // Os dois recursos não valem em tempdb: usa um banco descartável.
    private static int brokerELedger(String destino, int separador, int porta, String senha) throws SQLException {
        var fonte = new SQLServerDataSource();
        fonte.setServerName(destino.substring(0, separador).replace("[", "").replace("]", ""));
        fonte.setPortNumber(porta);
        fonte.setDatabaseName("master");
        fonte.setEncrypt("false");
        fonte.setTrustServerCertificate(true);
        fonte.setLoginTimeout(5);
        String banco = "drv_" + UUID.randomUUID().toString().replace("-", "");
        int erros = 0;
        try (Connection admin = fonte.getConnection("sa", senha)) {
            linhas(admin, "CREATE DATABASE " + banco);
            fonte.setDatabaseName(banco);
            try (Connection conexao = fonte.getConnection("sa", senha)) {
                try {
                    broker(conexao);
                    System.out.println("JDBC 13.6.3: Service Broker aprovado");
                } catch (SQLException erro) {
                    erros++;
                    System.err.println("JDBC 13.6.3: Service Broker FALHOU: " + erro.getMessage().replace(senha, "[oculto]"));
                }
                try {
                    ledger(conexao);
                    System.out.println("JDBC 13.6.3: Ledger aprovado");
                } catch (SQLException erro) {
                    erros++;
                    System.err.println("JDBC 13.6.3: Ledger FALHOU: " + erro.getMessage().replace(senha, "[oculto]"));
                }
            } finally {
                linhas(admin, "DROP DATABASE " + banco);
            }
        }
        return erros;
    }

    private static void broker(Connection c) throws SQLException {
        for (String ddl : new String[] {
                "CREATE MESSAGE TYPE [//drv/Texto] VALIDATION = NONE",
                "CREATE CONTRACT [//drv/Contrato] ([//drv/Texto] SENT BY INITIATOR)",
                "CREATE QUEUE dbo.FilaDestino",
                "CREATE QUEUE dbo.FilaOrigem",
                "CREATE SERVICE [//drv/Origem] ON QUEUE dbo.FilaOrigem",
                "CREATE SERVICE [//drv/Destino] ON QUEUE dbo.FilaDestino ([//drv/Contrato])" }) {
            linhas(c, ddl);
        }
        String texto = "Ação: coração, maçã e pingüim às três";
        linhas(c, """
                DECLARE @h uniqueidentifier;
                BEGIN DIALOG @h FROM SERVICE [//drv/Origem] TO SERVICE '//drv/Destino'
                    ON CONTRACT [//drv/Contrato] WITH ENCRYPTION = OFF;
                SEND ON CONVERSATION @h MESSAGE TYPE [//drv/Texto] (?);
                """, texto);

        String receber = "WAITFOR (RECEIVE TOP (1) conversation_handle, message_sequence_number, message_body FROM dbo.FilaDestino), TIMEOUT ";
        try (var comando = c.createStatement()) {
            comando.setQueryTimeout(10);
            try (var r = comando.executeQuery(receber + "3000")) {
                var meta = r.getMetaData();
                String tipos = meta.getColumnTypeName(1) + "," + meta.getColumnTypeName(2) + "," + meta.getColumnTypeName(3);
                conferir("uniqueidentifier,bigint,varbinary".equals(tipos), "Tipos do RECEIVE: " + tipos);
                conferir(r.next(), "RECEIVE sem linha");
                UUID.fromString(r.getString(1));
                conferir(r.getLong(2) == 0, "message_sequence_number: " + r.getLong(2));
                String corpo = new String(r.getBytes(3), StandardCharsets.UTF_16LE);
                conferir(texto.equals(corpo), "Corpo recebido: " + corpo);
                conferir(!r.next(), "RECEIVE com linha a mais");
            }
        }
        long inicio = System.nanoTime();
        int quantas = linhas(c, receber + "1000").size();
        long ms = (System.nanoTime() - inicio) / 1_000_000;
        conferir(quantas == 0 && ms >= 900 && ms < 4000, "WAITFOR vazio: " + quantas + " linhas em " + ms + " ms");
    }

    private static void ledger(Connection c) throws SQLException {
        linhas(c, "CREATE TABLE dbo.contas (id int NOT NULL PRIMARY KEY, saldo decimal(12,2) NOT NULL) WITH (LEDGER = ON (LEDGER_VIEW = dbo.contas_livro))");
        String inserir = "INSERT INTO dbo.contas (id, saldo) VALUES (?, ?)";
        linhas(c, inserir, 1, new BigDecimal("100.00"));
        linhas(c, inserir, 2, new BigDecimal("50.00"));
        linhas(c, "UPDATE dbo.contas SET saldo = ? WHERE id = ?", new BigDecimal("80.00"), 1);
        linhas(c, "DELETE FROM dbo.contas WHERE id = ?", 2);
        var livro = linhas(c, "SELECT CONCAT(ledger_operation_type_desc, ' ', id, ' ', saldo) FROM dbo.contas_livro")
                .stream().map(l -> (String) l[0]).sorted().toList();
        var esperado = List.of("DELETE 1 100.00", "DELETE 2 50.00", "INSERT 1 100.00", "INSERT 1 80.00", "INSERT 2 50.00");
        conferir(esperado.equals(livro), "Visão do Ledger: " + livro);

        var gerado = linhas(c, "EXEC sys.sp_generate_database_ledger_digest");
        conferir(gerado.size() == 1 && gerado.get(0)[0] instanceof String, "Digest não veio como texto");
        String digest = (String) gerado.get(0)[0];
        String verificar = "EXEC sys.sp_verify_database_ledger ?";
        conferir(linhas(c, verificar, digest).size() == 1, "Verificação sem resultado");

        // Um digest com o resumo trocado precisa ser acusado.
        var achado = Pattern.compile("\"hash\"\\s*:\\s*\"(?:0x)?([0-9A-Fa-f])").matcher(digest);
        conferir(achado.find(), "Campo hash não encontrado no digest: " + digest);
        var falso = new StringBuilder(digest);
        falso.setCharAt(achado.start(1), achado.group(1).equals("0") ? '1' : '0');
        boolean acusou = false;
        try {
            linhas(c, verificar, falso.toString());
        } catch (SQLException erro) {
            acusou = true;
        }
        conferir(acusou, "A verificação aceitou um digest alterado");
    }

    // Percorre todos os resultados (erros tardios do lote aparecem) e diz qual SQL falhou.
    private static List<Object[]> linhas(Connection conexao, String sql, Object... valores) throws SQLException {
        try (var comando = conexao.prepareStatement(sql)) {
            comando.setQueryTimeout(30);
            for (int i = 0; i < valores.length; i++) {
                comando.setObject(i + 1, valores[i]);
            }
            var linhas = new ArrayList<Object[]>();
            boolean conjunto = comando.execute();
            while (conjunto || comando.getUpdateCount() != -1) {
                if (conjunto) {
                    try (var r = comando.getResultSet()) {
                        while (r.next()) {
                            var linha = new Object[r.getMetaData().getColumnCount()];
                            for (int i = 0; i < linha.length; i++) {
                                linha[i] = r.getObject(i + 1);
                            }
                            linhas.add(linha);
                        }
                    }
                }
                conjunto = comando.getMoreResults();
            }
            return linhas;
        } catch (SQLException erro) {
            throw new SQLException(erro.getMessage() + " | SQL: " + sql, erro);
        }
    }

    private static void conferir(boolean condicao, String mensagem) throws SQLException {
        if (!condicao) {
            throw new SQLException(mensagem);
        }
    }
}
