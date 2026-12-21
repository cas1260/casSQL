using System.Net;
using System.Net.Sockets;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using Microsoft.IdentityModel.JsonWebTokens;
using Microsoft.IdentityModel.Tokens;

internal static class FedAuthFixture
{
    internal static string Origin()
    {
        if (!int.TryParse(Environment.GetEnvironmentVariable("CASSQL_TEST_OIDC_PORT"), out var port)
            || port is < 1 or > 65535)
            throw new InvalidOperationException("Porta OIDC de teste ausente.");
        return $"http://127.0.0.1:{port}";
    }

    internal static async Task<JsonElement> Acquire(string scenario, CancellationToken cancel)
    {
        using var http = new HttpClient(new HttpClientHandler { UseProxy = false, AllowAutoRedirect = false });
        return JsonSerializer.Deserialize<JsonElement>(await http.GetStringAsync(
            $"{Origin()}/tokens/{Uri.EscapeDataString(scenario)}", cancel));
    }

    internal static async Task<int> Serve()
    {
        using var listener = new TcpListener(IPAddress.Loopback, 0);
        listener.Start();
        var port = ((IPEndPoint)listener.LocalEndpoint).Port;
        var origin = $"http://127.0.0.1:{port}";
        var tenant = Guid.NewGuid();
        var audience = Guid.NewGuid();
        var enabled = Guid.NewGuid();
        var application = Guid.NewGuid();
        var disabled = Guid.NewGuid();
        var issuer = $"{origin}/{tenant:D}/v2.0";
        using var rsa = RSA.Create(2048);
        using var otherRsa = RSA.Create(2048);
        var key = new RsaSecurityKey(rsa) { KeyId = "local" };
        var unrelated = new RsaSecurityKey(otherRsa) { KeyId = key.KeyId };
        // `kid` ausente do JWKS: força o caminho de renovação do cache.
        var unknown = new RsaSecurityKey(otherRsa) { KeyId = "desconhecida" };
        var jwk = JsonWebKeyConverter.ConvertFromRSASecurityKey(new RsaSecurityKey(rsa.ExportParameters(false)) { KeyId = key.KeyId });
        var client = Guid.NewGuid().ToString("D");
        var handler = new JsonWebTokenHandler();

        var downloads = 0;
        object? Response(string target)
        {
            if (target == $"/{tenant:D}/v2.0/.well-known/openid-configuration")
                return new { issuer, jwks_uri = $"{origin}/keys" };
            if (target == "/keys")
            {
                Interlocked.Increment(ref downloads);
                return new { keys = new[] { new { kty = jwk.Kty, kid = jwk.Kid, n = jwk.N, e = jwk.E, alg = "RS256", use = "sig" } } };
            }
            // Quantas vezes o JWKS foi baixado: prova o limite de renovação do cache.
            if (target == "/stats")
                return new { downloads = Volatile.Read(ref downloads) };
            if (target is not ("/tokens/valid" or "/tokens/app" or "/tokens/expired" or "/tokens/signature"
                or "/tokens/tenant" or "/tokens/audience" or "/tokens/issuer" or "/tokens/disabled" or "/tokens/unbound"
                or "/tokens/unknownkey"))
                return null;

            var time = DateTime.UtcNow;
            var principal = target switch {
                "/tokens/app" => application,
                "/tokens/disabled" => disabled,
                "/tokens/unbound" => Guid.NewGuid(),
                _ => enabled,
            };
            var claims = new Dictionary<string, object> {
                ["tid"] = (target == "/tokens/tenant" ? Guid.NewGuid() : tenant).ToString("D"),
                ["oid"] = principal.ToString("D"),
                ["ver"] = "2.0", ["azp"] = client,
            };
            if (target == "/tokens/app") claims["idtyp"] = "app";
            else claims["scp"] = "user_impersonation";

            var token = handler.CreateToken(new SecurityTokenDescriptor {
                Issuer = target == "/tokens/issuer" ? $"{origin}/outro-emissor" : issuer,
                Audience = (target == "/tokens/audience" ? Guid.NewGuid() : audience).ToString("D"),
                Claims = claims,
                IssuedAt = time.AddMinutes(-10), NotBefore = time.AddMinutes(-10),
                Expires = target == "/tokens/expired" ? time.AddMinutes(-1) : time.AddMinutes(5),
                SigningCredentials = new SigningCredentials(target switch {
                    "/tokens/signature" => unrelated,
                    "/tokens/unknownkey" => unknown,
                    _ => key,
                }, SecurityAlgorithms.RsaSha256),
            });
            // A validade do envelope permite que o cliente encaminhe o JWT vencido ao servidor.
            return new { token, expires_at = new DateTimeOffset(time.AddMinutes(5)).ToUnixTimeSeconds(), cacheable = false };
        }

        Console.WriteLine(JsonSerializer.Serialize(new { port, tenant, audience, enabled, application, disabled }));
        Console.Out.Flush();
        while (true)
        {
            using var connection = await listener.AcceptTcpClientAsync();
            using var deadline = new CancellationTokenSource(TimeSpan.FromSeconds(5));
            try
            {
                using var stream = connection.GetStream();
                using var reader = new StreamReader(stream, Encoding.ASCII, leaveOpen: true);
                var request = (await reader.ReadLineAsync(deadline.Token))?.Split(' ');
                string? line;
                do { line = await reader.ReadLineAsync(deadline.Token); } while (!string.IsNullOrEmpty(line));
                var body = request is ["GET", var target, _] ? Response(target) : null;
                var payload = JsonSerializer.SerializeToUtf8Bytes(body);
                var status = body is null ? "404 Not Found" : "200 OK";
                var header = Encoding.ASCII.GetBytes($"HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {payload.Length}\r\nConnection: close\r\n\r\n");
                await stream.WriteAsync(header, deadline.Token);
                await stream.WriteAsync(payload, deadline.Token);
            }
            catch (IOException) { }
            catch (OperationCanceledException) { }
        }
    }
}
