using System.Net;
using System.Net.Sockets;
using System.Runtime.InteropServices;

static partial class Sandbox
{
    private const string LibSystem = "/usr/lib/libSystem.B.dylib";

    private static void ProveMacNetwork()
    {
        // A porta fechada também é evidência de rede liberada (ECONNREFUSED).
        var loopback = new IPEndPoint(IPAddress.Loopback, 9);
        using var tcp = new Socket(AddressFamily.InterNetwork, SocketType.Stream, ProtocolType.Tcp);
        using var udp = new Socket(AddressFamily.InterNetwork, SocketType.Dgram, ProtocolType.Udp);
        Denied("conectar TCP", () => tcp.Connect(loopback));
        Denied("associar endereço UDP", () => udp.Bind(new IPEndPoint(IPAddress.Loopback, 0)));
        Denied("enviar UDP", () => udp.SendTo([1], loopback));

        static void Denied(string operation, Action action)
        {
            try { action(); }
            catch (SocketException error) when (error.NativeErrorCode is 1 or 13) { return; }
            catch (SocketException error)
            {
                throw new InvalidOperationException($"CLR indisponível no macOS: {operation} não foi bloqueado pelo sandbox (errno {error.NativeErrorCode}).", error);
            }
            throw new InvalidOperationException($"CLR indisponível no macOS: o sandbox permite {operation}.");
        }
    }

    private static void WatchParent(int parent)
    {
        if (GetParentPid() != parent)
            throw new InvalidOperationException("CLR indisponível no macOS: o PID do servidor não confere.");

        var ready = new TaskCompletionSource<bool>(TaskCreationOptions.RunContinuationsAsynchronously);
        new Thread(() =>
        {
            if (GetParentPid() != parent) ExitImmediately(1);
            ready.SetResult(true);
            while (true)
            {
                Pause(5000);
                if (GetParentPid() != parent) ExitImmediately(1);
            }
        }) { IsBackground = true, Name = "cassql-clr-pai" }.Start();
        ready.Task.GetAwaiter().GetResult();
    }

    [DllImport(LibSystem, EntryPoint = "sandbox_check")]
    private static extern int SandboxCheck(int pid, nint operation, int filter);

    [DllImport(LibSystem, EntryPoint = "getppid")]
    private static extern int GetParentPid();

    [DllImport(LibSystem, EntryPoint = "usleep")]
    private static extern int Pause(uint microseconds);

    [DllImport(LibSystem, EntryPoint = "_exit")]
    private static extern void ExitImmediately(int code);
}
