using System.Security.Cryptography;
using System.Text.Json;
using Azure.Core;
using Azure.Identity;
using Microsoft.Identity.Client;
using Microsoft.IdentityModel.JsonWebTokens;
using Microsoft.IdentityModel.Protocols;
using Microsoft.IdentityModel.Protocols.OpenIdConnect;
using Microsoft.IdentityModel.Tokens;

#if CASSQL_FEDAUTH_FIXTURE
if (args is ["serve"])
    return await FedAuthFixture.Serve();
#endif

const int maxMessageBytes = 128 * 1024;
var bytes = new byte[maxMessageBytes + 1];
try
{
    using var input = Console.OpenStandardInput();
    int length = await input.ReadAtLeastAsync(bytes, bytes.Length, false);
    if (length > maxMessageBytes)
        throw new ArgumentException();

    using var document = JsonDocument.Parse(bytes.AsMemory(0, length));
    var request = document.RootElement;
    var tenant = ReadId(request, "tenant");
    var authority = $"https://login.microsoftonline.com/{tenant:D}";
    using var deadline = new CancellationTokenSource(TimeSpan.FromMinutes(10));
    object result = Read(request, "operation") switch
    {
#if CASSQL_FEDAUTH_FIXTURE
        "acquire" => await FedAuthFixture.Acquire(Read(request, "user"), deadline.Token),
#else
        "acquire" => await Acquire(request, authority, tenant, deadline.Token),
#endif
        "validate" => await Validate(request, authority, tenant, deadline.Token),
        _ => throw new ArgumentException(),
    };
    await JsonSerializer.SerializeAsync(Console.OpenStandardOutput(), result, cancellationToken: deadline.Token);
    return 0;
}
catch (Exception error)
{
    // Não devolve payloads, mensagens de bibliotecas ou dados da conta ao processo pai.
    var code = error switch
    {
        OperationCanceledException => "cancelled",
        MsalUiRequiredException => "interaction_required",
        CredentialUnavailableException or PlatformNotSupportedException => "unavailable",
        _ => "rejected",
    };
    await JsonSerializer.SerializeAsync(Console.OpenStandardOutput(), new { error = code });
    return 1;
}
finally
{
    CryptographicOperations.ZeroMemory(bytes);
}

#if !CASSQL_FEDAUTH_FIXTURE
static async Task<object> Acquire(JsonElement request, string authority, Guid tenant, CancellationToken cancel)
{
    var method = Read(request, "method");
    var resource = Read(request, "resource").TrimEnd('/');
    if (!Uri.TryCreate(resource, UriKind.Absolute, out var uri)
        || uri.Scheme is not ("api" or "https") || string.IsNullOrEmpty(uri.Host)
        || uri.UserInfo.Length != 0 || uri.Query.Length != 0 || uri.Fragment.Length != 0)
        throw new ArgumentException();

    string[] scopes = [$"{resource}/.default"];
    var user = Optional(request, "user");
    if (method is "entra_managed_identity" or "entra_default")
    {
        var managedId = method == "entra_managed_identity" && user is not null ? ParseId(user).ToString("D") : null;
        TokenCredential credential = method == "entra_managed_identity"
            ? new ManagedIdentityCredential(managedId is null
                ? ManagedIdentityId.SystemAssigned : ManagedIdentityId.FromUserAssignedClientId(managedId))
            : new DefaultAzureCredential(new DefaultAzureCredentialOptions
            {
                TenantId = tenant.ToString("D"),
                ExcludeInteractiveBrowserCredential = true,
            });
        var token = await credential.GetTokenAsync(new TokenRequestContext(scopes), cancel);
        return TokenResult(token.Token, token.ExpiresOn);
    }

    AuthenticationResult result;
    if (method == "entra_service_principal")
    {
        var client = ConfidentialClientApplicationBuilder.Create(ParseId(user).ToString("D"))
            .WithAuthority(authority).WithClientSecret(Read(request, "secret")).Build();
        result = await client.AcquireTokenForClient(scopes).ExecuteAsync(cancel);
    }
    else
    {
        var client = PublicClientApplicationBuilder.Create(ReadId(request, "client_id").ToString("D"))
            .WithAuthority(authority).WithRedirectUri("http://localhost").Build();
        switch (method)
        {
            case "entra_interactive":
                var interactive = client.AcquireTokenInteractive(scopes).WithUseEmbeddedWebView(false);
                if (user is not null)
                    interactive = interactive.WithLoginHint(user);
                result = await interactive.ExecuteAsync(cancel);
                break;
            // Estes modos são explícitos. Uma recusa do Entra encerra o fluxo.
#pragma warning disable CS0618
            case "entra_password" when Environment.GetEnvironmentVariable("CASSQL_ENTRA_ALLOW_ROPC") == "1":
                result = await client.AcquireTokenByUsernamePassword(scopes, Read(request, "user"), Read(request, "secret"))
                    .ExecuteAsync(cancel);
                break;
            case "entra_integrated" when OperatingSystem.IsWindows():
                var integrated = client.AcquireTokenByIntegratedWindowsAuth(scopes);
                if (user is not null)
                    integrated = integrated.WithUsername(user);
                result = await integrated.ExecuteAsync(cancel);
                break;
#pragma warning restore CS0618
            default:
                throw new PlatformNotSupportedException();
        }
    }
    var cacheable = method == "entra_interactive" && user is not null
        && string.Equals(user, result.Account?.Username, StringComparison.OrdinalIgnoreCase);
    return TokenResult(result.AccessToken, result.ExpiresOn, cacheable);
}
#endif

static async Task<object> Validate(JsonElement request, string authority, Guid tenant, CancellationToken cancel)
{
    var audience = ReadId(request, "audience").ToString("D");
    var token = Read(request, "token");
#if CASSQL_FEDAUTH_FIXTURE
    using var http = new HttpClient(new HttpClientHandler { AllowAutoRedirect = false, UseProxy = false });
    authority = $"{FedAuthFixture.Origin()}/{tenant:D}";
    var retriever = new HttpDocumentRetriever(http) { RequireHttps = false };
#else
    using var http = new HttpClient(new HttpClientHandler { AllowAutoRedirect = false });
    var retriever = new HttpDocumentRetriever(http) { RequireHttps = true };
#endif
    var issuer = $"{authority}/v2.0";
    var metadataUrl = $"{issuer}/.well-known/openid-configuration";
    // Diretório do cache informado pelo servidor; sem ele, cada logon consulta o emissor.
    var cache = Optional(request, "cache_dir") is { } dir && Path.IsPathFullyQualified(dir)
        ? new OidcCache(dir, metadataUrl) : null;

    async Task<OpenIdConnectConfiguration> Download()
    {
        var metadata = await OpenIdConnectConfigurationRetriever.GetAsync(metadataUrl, retriever, cancel);
        if (!StringComparer.Ordinal.Equals(metadata.Issuer, issuer) || metadata.SigningKeys.Count == 0)
            throw new SecurityTokenException();
        cache?.Store(metadata);
        return metadata;
    }

    async Task<TokenValidationResult> Check(OpenIdConnectConfiguration metadata) =>
        await new JsonWebTokenHandler { MapInboundClaims = false, MaximumTokenSizeInBytes = 64 * 1024 }
            .ValidateTokenAsync(token, new TokenValidationParameters
            {
                ValidIssuer = issuer,
                ValidAudience = audience,
                ValidAlgorithms = [SecurityAlgorithms.RsaSha256],
                IssuerSigningKeys = metadata.SigningKeys,
                ValidateIssuerSigningKey = true,
                ValidateIssuer = true,
                ValidateAudience = true,
                IgnoreTrailingSlashWhenValidatingAudience = false,
                ValidateLifetime = true,
                RequireExpirationTime = true,
                RequireSignedTokens = true,
                // Tolera pequena diferença de relógio com o Entra; o casSQL encerra a sessão em `exp`.
                ClockSkew = TimeSpan.FromMinutes(2),
            });

    var cached = cache?.Load(issuer);
    var validated = await Check(cached ?? await Download());
    // Rotação de chaves: só busca de novo quando a chave do token não está no cache, com intervalo mínimo.
    if (cached is not null && validated.Exception is SecurityTokenSignatureKeyNotFoundException && cache!.TryReserveRefresh())
        validated = await Check(await Download());
    cancel.ThrowIfCancellationRequested();
    if (!validated.IsValid || validated.SecurityToken is not JsonWebToken jwt
        || !jwt.TryGetPayloadValue<string>("tid", out var tokenTenant) || ParseId(tokenTenant) != tenant
        || !jwt.TryGetPayloadValue<string>("oid", out var tokenObject)
        || !jwt.TryGetPayloadValue<string>("ver", out var version) || version != "2.0"
        || !jwt.TryGetPayloadValue<string>("azp", out var client)
        || !Guid.TryParseExact(client, "D", out var clientId) || clientId == Guid.Empty)
        throw new SecurityTokenException();

    // Para aplicações, habilite a claim opcional idtyp nos access tokens do recurso.
    var application = jwt.TryGetPayloadValue<string>("idtyp", out var idType) && idType == "app";
    var delegated = jwt.TryGetPayloadValue<string>("scp", out var scope) && scope is not null
        && scope.Split(' ', StringSplitOptions.RemoveEmptyEntries).Contains("user_impersonation", StringComparer.Ordinal);
    if (!(application ^ delegated))
        throw new SecurityTokenException();

    return new { tenant_id = tenant, object_id = ParseId(tokenObject), expires_at = new DateTimeOffset(jwt.ValidTo).ToUnixTimeSeconds() };
}

#if !CASSQL_FEDAUTH_FIXTURE
static object TokenResult(string token, DateTimeOffset expires, bool cacheable = false) =>
    new { token, expires_at = expires.ToUnixTimeSeconds(), cacheable };
#endif

static string Read(JsonElement request, string name) => Optional(request, name) ?? throw new ArgumentException();

static string? Optional(JsonElement request, string name) =>
    request.TryGetProperty(name, out var field) && field.ValueKind == JsonValueKind.String
        && field.GetString() is { Length: > 0 } value ? value : null;

static Guid ReadId(JsonElement request, string name) => ParseId(Read(request, name));

static Guid ParseId(string? value) => Guid.TryParseExact(value, "D", out var id) && id != Guid.Empty
    ? id : throw new ArgumentException();

/// Metadata OIDC (emissor e JWKS) em arquivo, por URL. Documento ilegível ou vencido é ignorado e baixado de novo.
sealed class OidcCache(string directory, string metadataUrl)
{
    static readonly TimeSpan Lifetime = TimeSpan.FromHours(12);
    static readonly TimeSpan RefreshInterval = TimeSpan.FromMinutes(5);

    readonly string path = Path.Combine(directory,
        Convert.ToHexStringLower(SHA256.HashData(System.Text.Encoding.UTF8.GetBytes(metadataUrl))) + ".json");

    sealed record Entry(DateTimeOffset Fetched, string Issuer, string Keys);

    public OpenIdConnectConfiguration? Load(string issuer)
    {
        try
        {
            if (new FileInfo(path) is not { Exists: true, Length: < 512 * 1024 }) return null;
            var entry = JsonSerializer.Deserialize<Entry>(File.ReadAllText(path));
            if (entry is null || !StringComparer.Ordinal.Equals(entry.Issuer, issuer))
                return null;
            var age = DateTimeOffset.UtcNow - entry.Fetched;
            if (age < TimeSpan.Zero || age > Lifetime)
                return null;
            var metadata = new OpenIdConnectConfiguration { Issuer = entry.Issuer };
            foreach (var key in new JsonWebKeySet(entry.Keys).GetSigningKeys())
                metadata.SigningKeys.Add(key);
            return metadata.SigningKeys.Count == 0 ? null : metadata;
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException or JsonException or ArgumentException)
        {
            return null;
        }
    }

    public void Store(OpenIdConnectConfiguration metadata)
    {
        // JWKS publicado, com x5c, para aplicar a mesma validação do download. Nunca grava material privado.
        if (metadata.JsonWebKeySet is not { Keys.Count: > 0 } set || set.Keys.Any(key => key.HasPrivateKey)) return;
        var keys = JsonSerializer.Serialize(new { keys = set.Keys.Select(Public) },
            new JsonSerializerOptions { DefaultIgnoreCondition = System.Text.Json.Serialization.JsonIgnoreCondition.WhenWritingNull });
        var temporary = $"{path}.{Environment.ProcessId}.{Guid.NewGuid():N}.tmp";
        try
        {
            Directory.CreateDirectory(directory);
            File.WriteAllText(temporary, JsonSerializer.Serialize(new Entry(DateTimeOffset.UtcNow, metadata.Issuer, keys)));
            File.Move(temporary, path, overwrite: true);
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException)
        {
            // Sem cache, o próximo logon consulta o emissor de novo; o documento anterior é preservado.
            try { File.Delete(temporary); } catch (Exception cleanup) when (cleanup is IOException or UnauthorizedAccessException) { }
        }
    }

    /// Reserva uma renovação forçada por emissor, entre processos e antes da rede. A reserva vale o intervalo inteiro,
    /// mesmo se o download falhar: um `kid` inventado não gera mais de uma busca por intervalo.
    /// Leitura e gravação do instante ocorrem sob trava exclusiva do arquivo; quem não obtém a trava não busca.
    public bool TryReserveRefresh()
    {
        try
        {
            Directory.CreateDirectory(directory);
            using var reservation = new FileStream(path + ".refresh", FileMode.OpenOrCreate, FileAccess.ReadWrite, FileShare.None);
            using var reader = new StreamReader(reservation, leaveOpen: true);
            var now = DateTimeOffset.UtcNow.ToUnixTimeMilliseconds();
            if (long.TryParse(reader.ReadToEnd().Trim(), out var reserved)
                && now - reserved >= 0 && now - reserved < (long)RefreshInterval.TotalMilliseconds)
                return false;
            reservation.SetLength(0);
            using var writer = new StreamWriter(reservation, leaveOpen: true);
            writer.Write(now.ToString(System.Globalization.CultureInfo.InvariantCulture));
            writer.Flush();
            reservation.Flush(flushToDisk: true);
            return true;
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException)
        {
            // Outro processo detém a trava, ou o diretório não aceita escrita: sem nova busca neste logon.
            return false;
        }
    }
    static object Public(JsonWebKey key) => new
    {
        kty = key.Kty, kid = key.Kid, use = key.Use, alg = key.Alg, n = key.N, e = key.E,
        x5c = key.X5c.Count > 0 ? key.X5c : null, x5t = key.X5t, crv = key.Crv, x = key.X, y = key.Y,
    };
}
