using System.ComponentModel;
using System.Runtime.InteropServices;

static partial class Sandbox
{
    public static void Enter(string[] args)
    {
        if (args.Length != 8 || !int.TryParse(args[3], out int parent) || parent <= 0 ||
            !ulong.TryParse(args[6], out ulong memory) || memory == 0)
            throw new InvalidOperationException("Parâmetros de isolamento do CLR inválidos.");
        if (OperatingSystem.IsLinux())
        {
            if (args[0] == "linux-init") Linux(args, memory);
            if (args[0] == "linux-worker" && Prctl(39, 0, 0, 0, 0) == 1 && Prctl(21, 0, 0, 0, 0) == 2) return;
        }
        else if (OperatingSystem.IsWindows() && args[0] == "windows" && IsAppContainer() && IsProcessInJob(GetCurrentProcess(), 0, out bool inJob) && inJob) return;
        else if (OperatingSystem.IsMacOS() && args[0] == "macos")
        {
            // Operação nula consulta se o kernel aplicou um perfil, sem depender do ambiente.
            if (SandboxCheck(Environment.ProcessId, 0, 0) != 1)
                throw new PlatformNotSupportedException("CLR indisponível no macOS: o sistema não confirmou o sandbox.");
            if (GetParentPid() != parent)
                throw new InvalidOperationException("CLR indisponível no macOS: o PID do servidor não confere.");
            Prove(args);
            WatchParent(parent);
            return;
        }
        throw new InvalidOperationException("Barreira do sistema operacional indisponível para o CLR.");
    }

    public static void Prove(string[] args)
    {
        foreach (string name in new[] { "security.json", "catalog.json", "casdata.db" })
        {
            try
            {
                using var file = File.OpenRead(Path.Combine(args[4], name));
                throw new InvalidOperationException($"Isolamento do CLR permite abrir {name}.");
            }
            catch (UnauthorizedAccessException) { }
            catch (FileNotFoundException) { }
            catch (DirectoryNotFoundException) when (OperatingSystem.IsMacOS()) { }
        }
        try
        {
            using var file = File.OpenRead(Path.Combine(args[5], "cassql.log"));
            throw new InvalidOperationException("Isolamento do CLR permite abrir cassql.log.");
        }
        catch (UnauthorizedAccessException) { }
        catch (FileNotFoundException) { }
        catch (DirectoryNotFoundException) when (OperatingSystem.IsMacOS()) { }
        int parent = int.Parse(args[3]);
        if (OperatingSystem.IsMacOS())
        {
            if (Kill(parent, 0) == 0) throw new InvalidOperationException("Isolamento do CLR permite sinalizar o servidor.");
            if (Marshal.GetLastPInvokeError() is not (1 or 13)) throw Native("Prova de acesso ao processo do servidor");
            ProveMacNetwork();
            return;
        }
        if (OperatingSystem.IsWindows())
        {
            foreach (uint access in new uint[] { 0x0001, 0x0010, 0x0040 })
            {
                nint server = OpenProcess(access, false, parent);
                if (server != 0) { CloseHandle(server); throw new InvalidOperationException("Isolamento do CLR permite abrir o processo do servidor."); }
                if (Marshal.GetLastPInvokeError() != 5) throw Native("Prova de acesso ao processo do servidor");
            }
            try
            {
                using var socket = new System.Net.Sockets.Socket(System.Net.Sockets.AddressFamily.InterNetwork, System.Net.Sockets.SocketType.Stream, System.Net.Sockets.ProtocolType.Tcp);
                // No AppContainer a conexão é descartada; o servidor escuta, então uma permitida completa na hora.
                using var limit = new CancellationTokenSource(1000);
                socket.ConnectAsync(System.Net.IPAddress.Loopback, int.Parse(args[7]), limit.Token).AsTask().GetAwaiter().GetResult();
                throw new InvalidOperationException("Isolamento do CLR permite uma conexão TCP.");
            }
            catch (System.Net.Sockets.SocketException error) when (error.SocketErrorCode is System.Net.Sockets.SocketError.AccessDenied or System.Net.Sockets.SocketError.TimedOut) { }
            catch (OperationCanceledException) { }
            return;
        }
        int fd = Socket(2, 1, 0);
        if (fd >= 0) { Close(fd); throw new InvalidOperationException("Isolamento do CLR permite abrir um socket."); }
        if (Marshal.GetLastPInvokeError() is not (1 or 13)) throw Native("Prova de acesso à rede");
        if (Kill(parent, 0) == 0) throw new InvalidOperationException("Isolamento do CLR permite sinalizar o servidor.");
        if (Marshal.GetLastPInvokeError() is not (1 or 13)) throw Native("Prova de acesso ao processo do servidor");
    }

    private static bool IsAppContainer()
    {
        if (!OpenProcessToken(GetCurrentProcess(), 8, out nint token)) return false;
        try { return GetTokenInformation(token, 29, out int value, sizeof(int), out _) && value != 0; }
        finally { CloseHandle(token); }
    }

    private static Exception Native(string operation) => new Win32Exception(Marshal.GetLastPInvokeError(), operation + " falhou no isolamento CLR (" + Marshal.GetLastPInvokeError() + ").");

    [DllImport("kernel32", SetLastError = true)] private static extern nint OpenProcess(uint access, bool inherit, int pid);
    [DllImport("kernel32")] private static extern nint GetCurrentProcess();
    [DllImport("kernel32")] private static extern bool CloseHandle(nint handle);
    [DllImport("kernel32", SetLastError = true)] private static extern bool IsProcessInJob(nint process, nint job, [MarshalAs(UnmanagedType.Bool)] out bool result);
    [DllImport("advapi32", SetLastError = true)] private static extern bool OpenProcessToken(nint process, uint access, out nint token);
    [DllImport("advapi32", SetLastError = true)] private static extern bool GetTokenInformation(nint token, int kind, out int result, int length, out int written);
    [DllImport("libc", EntryPoint = "socket", SetLastError = true)] private static extern int Socket(int domain, int type, int protocol);
    [DllImport("libc", EntryPoint = "kill", SetLastError = true)] private static extern int Kill(int pid, int signal);
    [DllImport("libc", EntryPoint = "close", SetLastError = true)] private static extern int Close(int fd);
    [DllImport("libc", EntryPoint = "prctl", SetLastError = true)] private static extern int Prctl(int option, nuint a, nuint b, nuint c, nuint d);
}
