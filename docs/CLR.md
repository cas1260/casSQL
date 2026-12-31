# CLR (rotinas em C#) no casSQL

## O que é
Funções, procedures, agregados, gatilhos e tipos escalares escritos em C#, guardados no banco como assembly e usados pelo T-SQL.

O código roda num processo separado e isolado: sem arquivos, sem rede, sem criar processos. Se o sistema não puder isolar, o CLR recusa funcionar e informa o motivo; o resto do servidor não é afetado.

**Atenção: confiar num assembly permite que o código dele rode no servidor. Confira a origem antes.**

Só roda assembly cujo resumo SHA2_512 um `sysadmin` incluiu na lista de confiança do servidor. `clr strict security` é fixo em 1.

## Requisitos
- **.NET 10 Runtime**, instalado à parte no servidor: <https://dotnet.microsoft.com/download/dotnet/10.0>. O servidor casSQL funciona sem ele.
- Procurado em `%ProgramFiles%\dotnet` (Windows) e em `/usr/share/dotnet`, `/usr/lib/dotnet` e `/usr/local/share/dotnet` (Linux), nunca pelo `PATH`. Outro local: informe em `config.json`.
- Linux: x64 ou arm64, kernel com Landlock ABI 3 ou mais nova e seccomp.
- Docker: use a imagem própria (`docker build --target clr`). A imagem comum não traz o CLR.
- **macOS:** o auxiliar roda sob `sandbox-exec`. Antes de receber qualquer assembly, ele confirma no sistema que o isolamento está ativo e que rede, dados, logs e o processo do servidor estão bloqueados; se algo falhar, o CLR é recusado (6522). Provado no macOS 27.3.1 em chip Apple, com o .NET 10.0.16.
- **Serviço do Windows:** use a conta `LocalSystem`, a que o instalador usa. Em conta que não é de administrador, pode falhar com erro 6522, porque o casSQL cria uma área de trabalho isolada para o auxiliar.
- No macOS, a busca usa caminhos fixos da Microsoft (`/usr/local/share/dotnet` e `x64` dentro dele) e do Homebrew (`opt/dotnet@10/libexec` e `opt/dotnet/libexec` sob `/opt/homebrew` ou `/usr/local`). Prefira o runtime oficial da Microsoft.

## Passo a passo do zero
### 1. Escrever o código
`Exemplo.csproj`:

```xml
<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <TargetFramework>net48</TargetFramework>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Microsoft.NETFramework.ReferenceAssemblies" Version="1.0.3" PrivateAssets="all" />
  </ItemGroup>
</Project>
```

`Rotinas.cs`:

```csharp
using System.Data.SqlClient;
using System.Data.SqlTypes;
using Microsoft.SqlServer.Server;

namespace Exemplo
{
    public static class Rotinas
    {
        [SqlFunction]
        public static SqlString Saudacao(SqlString nome) =>
            nome.IsNull ? SqlString.Null : new SqlString("Olá, " + nome.Value);

        [SqlProcedure]
        public static void ContarClientes()
        {
            using (var conexao = new SqlConnection("context connection=true"))
            using (var comando = new SqlCommand("SELECT COUNT(*) FROM dbo.clientes", conexao))
            {
                conexao.Open();
                SqlContext.Pipe.Send("Clientes: " + (int)comando.ExecuteScalar());
            }
        }
    }
}
```

### 2. Compilar
```
dotnet build -c Release
```

Compile para `net48`: o mesmo `.dll` é o formato aceito pelo SQL Server. A carga de `net48` no .NET 10 é a forma prevista.

### 3. Registrar o assembly
Copie `bin\Release\net48\Exemplo.dll` para o servidor. O caminho em `FROM` é lido lá, e só um `sysadmin` pode usá-lo.

```sql
CREATE DATABASE ClrDemo;
GO
USE ClrDemo;
GO
CREATE TABLE dbo.clientes (id int NOT NULL PRIMARY KEY);
INSERT INTO dbo.clientes (id) VALUES (1), (2);
GO
CREATE ASSEMBLY Exemplo FROM 'C:\clr\Exemplo.dll' WITH PERMISSION_SET = SAFE;
```

- Também aceita `FROM 0x...` ou `FROM @bytes`, até 20 MiB. Dependências são procuradas na pasta do arquivo.
- `EXTERNAL_ACCESS` e `UNSAFE` são guardados e exibidos, mas **não dão acesso a arquivo nem a rede**.
- Para atualizar ou remover: `ALTER ASSEMBLY` e `DROP ASSEMBLY`.

### 4. Confiar no hash
```sql
SELECT a.name, HASHBYTES('SHA2_512', f.content) AS hash
FROM sys.assemblies a
JOIN sys.assembly_files f ON f.assembly_id = a.assembly_id AND f.file_id = 1;
```

Confira se é o arquivo que você compilou ou recebeu de fonte conhecida e inclua o hash (troque `0x...` pelo valor obtido):

```sql
EXEC sys.sp_add_trusted_assembly @hash = 0x..., @description = N'Exemplo, compilado pela equipe';
```

No casStudio, o menu do assembly tem "Exibir Hash e Confiança" e "Gerar Script de Confiança".

Para retirar a confiança: `EXEC sys.sp_drop_trusted_assembly @hash = 0x...;`. Um assembly recompilado tem outro hash e precisa ser incluído de novo.

### 5. Ligar, criar as rotinas e chamar
```sql
EXEC sp_configure 'clr enabled', 1;
RECONFIGURE;
GO
CREATE FUNCTION dbo.saudacao(@nome nvarchar(100)) RETURNS nvarchar(200)
AS EXTERNAL NAME Exemplo.[Exemplo.Rotinas].Saudacao;
GO
CREATE PROCEDURE dbo.contar_clientes
AS EXTERNAL NAME Exemplo.[Exemplo.Rotinas].ContarClientes;
GO
SELECT dbo.saudacao(N'Maria');
EXEC dbo.contar_clientes;
```

Com o CLR desligado é possível criar os objetos, mas não executar (erro 6263).

## Outras rotinas
- Função de tabela: `RETURNS TABLE (c1 int, c2 nvarchar(50))`, com `FillRowMethodName` no C#.
- Agregado: `CREATE AGGREGATE dbo.a(@v int) RETURNS int EXTERNAL NAME asm.[N.Classe];`
- Gatilho: `CREATE TRIGGER ... AS EXTERNAL NAME`. `SqlTriggerContext` e `SqlContext.Pipe` funcionam nele.

**Conexão de contexto** (`context connection=true`): usa a mesma sessão, transação e permissões de quem chamou. Em função, só aceita `SELECT` e exige `[SqlFunction(DataAccess = DataAccessKind.Read)]`. Conexão comum pela rede não funciona.

## Tipo definido pelo usuário: `Ponto`

1. No projeto .NET Framework 4.8 acima, adicione `Ponto.cs`. O exemplo completo também está em [`tools/cassql-clr/tests/Exemplo.cs`](../tools/cassql-clr/tests/Exemplo.cs).

```csharp
using System;
using System.Data.SqlTypes;
using System.Globalization;
using Microsoft.SqlServer.Server;

[Serializable]
[SqlUserDefinedType(Format.Native, IsByteOrdered = true)]
public struct Ponto : INullable
{
    private bool nulo;
    public int X { get; set; }
    public int Y;
    public bool IsNull => nulo;
    public static Ponto Null => new Ponto { nulo = true };

    public static Ponto Parse(SqlString texto)
    {
        if (texto.IsNull) return Null;
        var partes = texto.Value.Split(',');
        if (partes.Length != 2) throw new FormatException("Use X,Y.");
        return De(int.Parse(partes[0], CultureInfo.InvariantCulture),
                  int.Parse(partes[1], CultureInfo.InvariantCulture));
    }

    public static Ponto De(int x, int y) => new Ponto { X = x, Y = y };
    public override string ToString() => IsNull ? "NULL" : FormattableString.Invariant($"{X},{Y}");

    [SqlMethod(IsMutator = true)]
    public void Mover(int dx) => X = checked(X + dx);
}
```

2. Compile com `dotnet build -c Release`, registre o assembly `Exemplo`, confie no hash e ligue `clr enabled`, conforme as etapas anteriores. Use o mesmo banco em que registrou o assembly.
3. Registre o tipo e use-o em T-SQL:

```sql
CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto];
CREATE TABLE dbo.Pontos (id int PRIMARY KEY, posicao dbo.Ponto NULL);
INSERT dbo.Pontos VALUES (1, N'-1,3'), (2, dbo.Ponto::De(4, 5)), (3, NULL);
UPDATE dbo.Pontos SET posicao.Mover(2) WHERE id = 1;
SELECT CAST(posicao AS nvarchar(40)) AS texto, posicao.X AS x,
       CONVERT(varbinary(max), posicao) AS bytes
FROM dbo.Pontos ORDER BY posicao;
```

- Tipo público e concreto, com `SqlUserDefinedType`, `INullable`, `Null` estático, `Parse(SqlString)` estático e `ToString()`. Classe precisa de construtor público sem argumentos; `Native` em classe exige layout sequencial.
- `Native` calcula o tamanho pelo layout e normaliza os bytes; não declare `MaxByteSize`. `UserDefined` exige `IBinarySerialize` e `MaxByteSize` de 1 a 8.000 ou `-1`. `IsFixedLength` exige que todos os valores tenham o tamanho declarado. O limite de cada quadro do auxiliar é 64 MiB, sujeito também ao limite de memória.
- `ValidationMethodName`, quando definido, deve apontar para um método de instância sem parâmetros que retorna `bool`. Na entrada binária o auxiliar confere tamanho e desserialização, chama o validador e exige representação canônica para tipos ordenáveis. Para validar o domínio de texto ou de modificações, confira-o também no próprio `Parse`, nos setters e nos modificadores.
- `IsByteOrdered = true` habilita comparação, ordenação, agrupamento e chaves por bytes. O autor do tipo deve garantir que essa ordem corresponda ao significado dos valores. Modificadores precisam retornar `void` e ser marcados com `[SqlMethod(IsMutator = true)]`.
- `MIN` e `MAX`, inclusive com `OVER`, preservam o tipo CLR e exigem `IsByteOrdered = true`.
- `CREATE TYPE` exige `CREATE TYPE` no banco, `ALTER` no schema e `REFERENCES` no assembly. Operações CLR com o tipo exigem `EXECUTE`, por exemplo: `GRANT EXECUTE ON TYPE::dbo.Ponto TO leitor;`.
- Remova os dependentes antes de `DROP TYPE` e o tipo antes de `DROP ASSEMBLY`. A substituição de imagem com tipo ligado é recusada: mudar o código poderia tornar ilegíveis os bytes persistidos.
- Diferença do SQL Server: `ALTER SCHEMA ... TRANSFER TYPE::` de tipo C# em uso é recusado com 3732, porque a coluna guarda o nome do tipo.
- `ALTER TABLE ... ADD` aceita colunas CLR com `DEFAULT`. Em coluna anulável, use `WITH VALUES` para preencher as linhas existentes. `ALTER COLUMN` permite mudar a nulidade mantendo o mesmo tipo.
- `sp_executesql`, `sp_prepare`/`sp_execute` e `sp_prepexec` aceitam parâmetros CLR. O tipo enviado pelo cliente precisa corresponder ao tipo declarado em `@params`.
- `OUTPUT ... INTO` aceita colunas CLR. `CREATE TYPE ... AS TABLE` aceita colunas CLR em variáveis de tabela e em parâmetros `READONLY` passados pelo próprio T-SQL ou pela rede (TVP).
- Não aceitos: conexão de contexto em membros; conversão entre tipos CLR distintos; `ALTER COLUMN` para trocar o tipo CLR. Ledger e Raft recusam UDT CLR.
- `CAST` ou `CONVERT` de UDT CLR para `xml` retorna 40517. O casSQL não serializa o UDT como XML.
- Atribuir um tipo em C# a outro tipo exige `CAST` ou `CONVERT`; sem isso, o erro é 206 ou 257, e 16922 no `FETCH`.

### Tipo CLR em rotinas C#
Função escalar, procedure (inclusive `OUTPUT`), função de tabela (parâmetros e colunas) e agregado aceitam parâmetro e retorno de tipo criado com `CREATE TYPE ... EXTERNAL NAME`. O tipo e a rotina precisam ser do **mesmo assembly**, no mesmo banco. Quem usa o tipo precisa de `EXECUTE` nele, além da permissão na rotina.

No mesmo projeto do `Ponto`:

```csharp
using System.Data.SqlTypes;

public static class RotinasPonto
{
    public static Ponto Deslocar(Ponto p, SqlInt32 dx) =>
        p.IsNull || dx.IsNull ? Ponto.Null : Ponto.De(p.X + dx.Value, p.Y);
}
```

```sql
CREATE FUNCTION dbo.Deslocar(@p dbo.Ponto, @dx int) RETURNS dbo.Ponto
AS EXTERNAL NAME Exemplo.[RotinasPonto].Deslocar;
GO
GRANT EXECUTE ON TYPE::dbo.Ponto TO leitor;
GRANT EXECUTE ON dbo.Deslocar TO leitor;
SELECT dbo.Deslocar(N'1,2', 3).X;
```

## Configuração
Em `config.json`, tudo é opcional. Os valores abaixo, exceto o caminho, são os padrões:

```json
"clr": { "dotnet": "/caminho/absoluto/dotnet", "heap_mib": 256, "memory_mib": 768, "timeout_seconds": 300 }
```

Faixas: `heap_mib` de 32 a 4096; `memory_mib` de 128 a 8192, pelo menos 96 acima de `heap_mib`; `timeout_seconds` de 1 a 3600, por chamada.

No macOS, o sistema não impõe teto de memória ao auxiliar. O servidor mede o consumo a cada 5 ms durante a chamada e encerra o auxiliar que passar de `memory_mib` (6532) ou de 128 threads (6522). Até ser encerrado, o código pode ultrapassar o limite: nas provas com 128 MiB, o excedente chegou a 71 MiB. Se o servidor cair, o auxiliar termina sozinho em milésimos de segundo.

## Tipos T-SQL
- Aceitos: `bit`, inteiros, `real`, `float`, `decimal`, `money`, `nchar`, `nvarchar`, `binary`, `varbinary`, `date`, `time`, `datetime`, `datetime2`, `datetimeoffset`, `uniqueidentifier`, `xml`.
- Recusados no `CREATE`: `char`, `varchar`, `text`, `sql_variant`, `json`, `vector`.
- Valor devolvido que não cabe no tipo declarado dá erro 6522; nunca é cortado.

## Problemas comuns
| Erro | Causa | O que fazer |
| --- | --- | --- |
| 6263 | CLR desligado | ligar `clr enabled` |
| 10343 | assembly sem confiança | conferir a origem e incluir o hash |
| 6505 | classe não encontrada | revisar `[Namespace.Classe]` em `EXTERNAL NAME` |
| 6506 | método não encontrado | revisar o nome do método |
| 6573 | método não estático | declarar como `static` |
| 6551, 6552 | tipos não casam | alinhar tipos do T-SQL e do C# |
| 6522 | exceção no C# ou processo encerrado | ler a mensagem; revisar o código e os limites |
| 6532 | limite de memória do processo, ou resultados de uma chamada acima de `memory_mib` | devolver menos dados ou ajustar a configuração |
| 10300 | dependência ausente | deixar o `.dll` na pasta do arquivo principal |
| 6590 | assembly em uso | remover antes os objetos que o usam |

## Permissões
- `CREATE ASSEMBLY` no banco para registrar (`FROM` com caminho: só `sysadmin`); `CREATE AGGREGATE` no banco para agregado.
- `REFERENCES` no assembly para criar rotina; `EXECUTE` para usar (função de tabela: `SELECT`).
- Lista de confiança: só `sysadmin`.
- Assemblies que dependem um do outro precisam ter o mesmo dono (erro 6218). Usuário que é dono de assembly não pode ser removido (erro 15138).

## Backup e versões
- Depois de `RESTORE`, assembly que tinha outro dono passa para `dbo`, com aviso.
- A lista de confiança é do servidor e **não vai no backup**. Após `RESTORE` em outro servidor, o aviso lista os hashes que faltam. Confira a origem antes de incluí-los.
- Pasta de dados com assembly ou confiança gravada não abre em versão anterior à 0.2.4. Para voltar, use um backup feito antes.

## Limites
- Cada chamada tem prazo e limite de memória; há no máximo 8 processos CLR no servidor. `KILL` e cancelamento encerram o processo.
- Função de tabela guarda o resultado inteiro na memória.
- Código C# não acessa a rede. No Linux, a tentativa pode encerrar o processo auxiliar em vez de gerar uma exceção: o comando falha com o erro 6522, e o servidor continua atendendo.
- Funções escalares elegíveis no `SELECT`, no `WHERE` ou em agregados como `SUM(dbo.f(x))` vão ao C# em lotes de até 1.000 linhas. `STRING_AGG` e os agregados JSON continuam avaliando os argumentos linha por linha.
- Não funcionam: `OVER` com agregado CLR (erro 40517), `SqlGeography`, `SqlGeometry`, `SqlHierarchyId`, `DllImport` de biblioteca própria, C++/CLI misto, `BinaryFormatter`, WCF e `AppDomain.CreateDomain`.
- Raft 0.2.4, sem sharding: `CREATE/ALTER ASSEMBLY` com hexadecimal `SAFE`, confiança, configuração e registro de procedures e funções CLR são comandos replicados. O texto do comando aceita até 15 MiB, cerca de 7,5 MiB de DLL.
- Chamadas diretas `EXEC dbo.procedure`, `SELECT dbo.funcao(...)`, `SELECT * FROM dbo.funcao(...)` e as respectivas fontes de `INSERT` materializam valores só no líder. O resultado tipado segue no log; seguidores e replay não carregam o .NET para aplicar. Use fora de transação explícita; conexão de contexto, gatilho, agregado, tipo de coluna em C# e imagem de arquivo ficam fora do subconjunto. Veja [formato e atualização do cluster](CLUSTER_RECURSOS_024.md).
- Desde a 0.2.7, com o T-SQL ampliado ativo, a chamada em C# também é aceita em transação, procedure, gatilho T-SQL e qualquer consulta da porta `rw`. Conexão de contexto, gatilho, agregado e tipo de coluna em C# continuam recusados.
