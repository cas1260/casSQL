using System.Runtime.InteropServices;

static partial class Sandbox
{
    private const uint OpenPath = 0x280000;
    private const ulong Execute = 1, ReadFile = 4, ReadDirectory = 8;
    private const ushort Load = 0x20, Equal = 0x15, GreaterEqual = 0x35, Bits = 0x45, Ret = 0x06;
    private const uint ReturnAllow = 0x7fff0000, ReturnErrno = 0x00050000, ReturnKill = 0x80000000;

    private static unsafe void Linux(string[] args, ulong memory)
    {
        bool arm = RuntimeInformation.ProcessArchitecture == Architecture.Arm64;
        if (!arm && RuntimeInformation.ProcessArchitecture != Architecture.X64)
            throw new PlatformNotSupportedException("Landlock/seccomp requer Linux x64 ou arm64.");
        File.WriteAllText("/proc/self/oom_score_adj", "1000");
        Limit data = new() { Current = memory, Maximum = memory };
        if (SetRlimit(2, ref data) != 0) throw Native("RLIMIT_DATA");
        if (Prctl(38, 1, 0, 0, 0) != 0 || Prctl(4, 0, 0, 0, 0) != 0) throw Native("no_new_privs/PR_SET_DUMPABLE");
        if (Syscall(436, 3, unchecked((nint)uint.MaxValue), 4, 0) != 0) throw Native("close_range(CLOSE_RANGE_CLOEXEC)");

        long abi = Syscall(444, 0, 0, 1, 0);
        if (abi < 3) throw new PlatformNotSupportedException("Landlock ABI 3 ou superior é obrigatório.");
        ulong rights = (1UL << 15) - 1;
        if (abi >= 5) rights |= 1UL << 15;
        int rules = (int)Syscall(444, (nint)(&rights), sizeof(ulong), 0, 0);
        if (rules < 0) throw Native("landlock_create_ruleset");
        try
        {
            string dotnet = args[1], helper = args[2];
            foreach (string path in new[] { Path.GetDirectoryName(dotnet)!, Path.GetDirectoryName(helper)! })
                Rule(rules, path, ReadDirectory | ReadFile | Execute);
            Rule(rules, $"/proc/{Environment.ProcessId}", ReadDirectory | ReadFile);
            foreach (string path in new[] { "/etc/ld.so.cache", "/etc/localtime", "/usr/share/zoneinfo/UTC", "/dev/null", "/dev/urandom" })
                if (File.Exists(path)) Rule(rules, path, ReadFile);
            string[] bases = arm ? ["/lib/aarch64-linux-gnu", "/usr/lib/aarch64-linux-gnu"] : ["/lib/x86_64-linux-gnu", "/usr/lib/x86_64-linux-gnu", "/lib64"];
            foreach (string root in bases.Concat(new[] { "/usr/lib64", "/usr/lib", "/lib" }))
            {
                foreach (string name in new[] { "ld-linux-x86-64.so.2", "ld-linux-aarch64.so.1", "libc.so.6", "libm.so.6", "libpthread.so.0", "libdl.so.2",
                    "librt.so.1", "libgcc_s.so.1", "libstdc++.so.6", "libz.so.1", "libssl.so.3", "libcrypto.so.3", "libicudata.so", "libicuuc.so", "libicui18n.so" })
                {
                    string path = Path.Combine(root, name);
                    if (File.Exists(path)) Rule(rules, path, ReadFile | Execute);
                }
                if (!Directory.Exists(root)) continue;
                foreach (string prefix in new[] { "libicudata.so.*", "libicuuc.so.*", "libicui18n.so.*" })
                    foreach (string path in Directory.EnumerateFiles(root, prefix)) Rule(rules, path, ReadFile | Execute);
            }
            if (Syscall(446, rules, 0, 0, 0) != 0) throw Native("landlock_restrict_self");
        }
        finally { Close(rules); }

        // RLIMIT_DATA mantém o espaço virtual reservado pelo .NET e limita as alocações graváveis.
        var filter = Filter(arm, (uint)Environment.ProcessId);
        args[0] = "linux-worker";
        string[] argv = [args[1], args[2], .. args];
        var variables = Environment.GetEnvironmentVariables().Cast<System.Collections.DictionaryEntry>()
            .Select(pair => $"{pair.Key}={pair.Value}");
        nint[] arguments = NativeStrings(argv), environment = NativeStrings(variables);
        fixed (Instruction* instructions = filter)
        fixed (nint* argumentPointers = arguments)
        fixed (nint* environmentPointers = environment)
        {
            ProgramFilter program = new() { Length = (ushort)filter.Length, Pointer = instructions };
            if (Prctl(22, 2, (nuint)(&program), 0, 0) != 0) throw Native("seccomp");
            Execve(arguments[0], argumentPointers, environmentPointers);
            throw Native("execve do auxiliar isolado");
        }
    }

    private static nint[] NativeStrings(IEnumerable<string> values) => values.Select(Marshal.StringToCoTaskMemUTF8).Append(0).ToArray();

    private static unsafe void Rule(int rules, string path, ulong access)
    {
        int fd = Open(path, OpenPath);
        if (fd < 0) throw Native("Abertura de regra Landlock");
        try
        {
            PathRule rule = new() { Access = access, Parent = fd };
            if (Syscall(445, rules, 1, (nint)(&rule), 0) != 0) throw Native("landlock_add_rule");
        }
        finally { Close(fd); }
    }

    // Duas etapas: o primeiro filtro aceita qualquer mmap para o .NET carregar as DLLs; Seal fecha a memória
    // compartilhada anônima (fora do RLIMIT_DATA) antes de o código do usuário rodar.
    public static unsafe void Seal()
    {
        if (!OperatingSystem.IsLinux()) return;
        bool arm = RuntimeInformation.ProcessArchitecture == Architecture.Arm64;
        nint seccomp = arm ? 277 : 317;
        var filter = Start(arm);
        filter.AddRange([new(Equal, 0, 1, (uint)seccomp), new(Ret, 0, 0, ReturnErrno | 1)]);
        // mmap: só MAP_SHARED|MAP_ANONYMOUS escapa de RLIMIT_DATA. Arquivo compartilhado só de leitura fica (o .NET exige).
        filter.AddRange([new(Equal, 0, 4, arm ? 222u : 9u), new(Load, 0, 0, 40),
            new(Bits, 0, 2, 0x01), new(Bits, 0, 1, 0x20),
            new(Ret, 0, 0, ReturnErrno | 1), new(Ret, 0, 0, ReturnAllow)]);
        var instructions = filter.ToArray();
        fixed (Instruction* pointer = instructions)
        {
            ProgramFilter program = new() { Length = (ushort)instructions.Length, Pointer = pointer };
            if (Syscall(seccomp, 1, 1, (nint)(&program), 0) != 0) throw Native("seccomp final");
        }
    }

    private static List<Instruction> Start(bool arm)
    {
        List<Instruction> filter = [new(Load, 0, 0, 4), new(Equal, 1, 0, arm ? 0xc00000b7u : 0xc000003eu), new(Ret, 0, 0, ReturnKill), new(Load, 0, 0, 0)];
        if (!arm) filter.AddRange([new(GreaterEqual, 0, 1, 0x4000_0000), new(Ret, 0, 0, ReturnKill)]);
        return filter;
    }

    private static Instruction[] Filter(bool arm, uint pid)
    {
        var filter = Start(arm);
        void Allow(int nr) { filter.Add(new(Equal, 0, 1, (uint)nr)); filter.Add(new(Ret, 0, 0, ReturnAllow)); }
        void Argument(int nr, uint arg, params uint[] allowed)
        {
            filter.Add(new(Equal, 0, (byte)(2 * allowed.Length + 2), (uint)nr));
            filter.Add(new(Load, 0, 0, 16 + arg * 8));
            foreach (uint value in allowed) { filter.Add(new(Equal, 0, 1, value)); filter.Add(new(Ret, 0, 0, ReturnAllow)); }
            filter.Add(new(Ret, 0, 0, ReturnErrno | 1));
        }
        void Flags(int nr, uint arg, uint mask, bool required)
        {
            filter.AddRange([new(Equal, 0, 4, (uint)nr), new(Load, 0, 0, 16 + arg * 8),
                new(Bits, (byte)(required ? 1 : 0), (byte)(required ? 0 : 1), mask),
                new(Ret, 0, 0, ReturnErrno | 1), new(Ret, 0, 0, ReturnAllow)]);
        }

        // Numeração Linux UAPI. Operações que alcançam outros processos ou que abrem canais externos ficam fora.
        int[] allowed = arm
            ? [17, 19, 20, 21, 22, 23, 48, 56, 57, 59, 61, 62, 63, 64, 65, 66, 67, 72, 73, 78, 79, 80,
                93, 94, 96, 98, 99, 101, 113, 114, 115, 120, 121, 123, 124, 127, 128, 132, 134, 135, 139, 160, 163,
                165, 168, 169, 172, 173, 174, 175, 176, 177, 178, 179, 214, 215, 216, 221, 226, 233,
                278, 283, 291, 293, 439, 449]
            : [0, 1, 3, 4, 5, 6, 7, 8, 10, 11, 12, 13, 14, 15, 17, 19, 20, 21, 24, 25, 28, 32, 35, 39,
                59, 60, 63, 79, 89, 96, 97, 98, 99, 102, 104, 107, 108, 110, 127, 130, 131, 158, 186, 202, 204,
                143, 145, 217, 218, 219, 228, 229, 230, 231, 257, 262, 267, 269, 270, 271, 273, 281, 290, 291, 293, 309,
                318, 324, 332, 334, 439, 449, 233];
        foreach (int nr in allowed) Allow(nr);
        Allow(arm ? 222 : 9); // mmap: Seal restringe as flags.
        Argument(arm ? 277 : 317, 0, 1); // seccomp: só o modo filtro, usado por Seal.
        Argument(arm ? 25 : 72, 1, 0, 1, 2, 3, 4, 1030, 1034); // fcntl: descritores, flags, tamanho de pipe.
        Argument(arm ? 29 : 16, 1, 0x5401, 0x5413, 0x541b, 0x5421); // ioctl: terminal/quantidade disponível/não bloqueante.
        Argument(arm ? 131 : 234, 0, pid); // tgkill
        Argument(arm ? 261 : 302, 0, 0, pid); // prlimit64
        Argument(arm ? 122 : 203, 0, 0); // sched_setaffinity: o .NET exige ao iniciar; só a própria thread.
        // .NET reaplica o descarte de dumps; nenhum prctl pode desfazer a barreira ou mudar outro processo.
        Argument(arm ? 167 : 157, 0, 3, 15, 16, 21, 39);
        Flags(arm ? 220 : 56, 0, 0x10000, required: true); // CLONE_THREAD
        filter.AddRange([new(Equal, 0, 1, 435), new(Ret, 0, 0, ReturnErrno | 38), new(Ret, 0, 0, ReturnErrno | 1)]);
        return filter.ToArray();
    }

    [StructLayout(LayoutKind.Sequential, Pack = 1)] private struct PathRule { public ulong Access; public int Parent; }
    [StructLayout(LayoutKind.Sequential)] private struct Limit { public ulong Current, Maximum; }
    [StructLayout(LayoutKind.Sequential)] private readonly record struct Instruction(ushort Code, byte True, byte False, uint K);
    [StructLayout(LayoutKind.Sequential)] private unsafe struct ProgramFilter { public ushort Length; public Instruction* Pointer; }
    [DllImport("libc", EntryPoint = "syscall", SetLastError = true)] private static extern long Syscall(long nr, nint a, nint b, nint c, nint d);
    [DllImport("libc", EntryPoint = "open", SetLastError = true)] private static extern int Open([MarshalAs(UnmanagedType.LPUTF8Str)] string path, uint flags);
    [DllImport("libc", EntryPoint = "setrlimit", SetLastError = true)] private static extern int SetRlimit(int resource, ref Limit limit);
    [DllImport("libc", EntryPoint = "execve", SetLastError = true)] private static extern unsafe int Execve(nint path, nint* args, nint* env);
}
