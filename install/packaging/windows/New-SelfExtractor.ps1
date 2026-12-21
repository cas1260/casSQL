<#
.SYNOPSIS
  Converte um ZIP num instalador .exe autoextraivel para Windows.

.DESCRIPTION
  Compila um pequeno executavel C# (via o compilador do .NET Framework presente em
  qualquer Windows) com o ZIP embutido como recurso. Ao executar, ele extrai os
  arquivos, registra o diretorio no PATH da maquina e abre a interface grafica do
  cassql-installer.

  Modos de uso do .exe gerado:
    casSQL-setup.exe                 instalacao interativa
    casSQL-setup.exe /S              silenciosa (sem interface)
    casSQL-setup.exe /D=C:\caminho   diretorio de destino
    casSQL-setup.exe /EXTRACT=C:\x   apenas extrai, nao instala

  ponytail: self-extractor em vez de MSI/Inno. Teto: nao aparece em "Adicionar ou
  remover programas" e nao tem rollback transacional. Instale o Inno Setup 6 e
  rode build-windows.ps1 novamente para obter o instalador nativo completo.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$PayloadZip,
    [Parameter(Mandatory)][string]$OutputExe,
    [Parameter(Mandatory)][string]$Version
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

if (-not (Test-Path $PayloadZip)) { throw "ZIP de payload nao encontrado: $PayloadZip" }

$Csc = Get-ChildItem "$env:WINDIR\Microsoft.NET\Framework64\v4.0.30319\csc.exe",
                     "$env:WINDIR\Microsoft.NET\Framework\v4.0.30319\csc.exe" `
                     -ErrorAction SilentlyContinue | Select-Object -First 1
if (-not $Csc) { throw "csc.exe (.NET Framework 4.x) nao encontrado; nao e possivel gerar o .exe." }

$Work = Join-Path ([System.IO.Path]::GetTempPath()) ("cassql-sfx-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $Work | Out-Null
try {
    Copy-Item $PayloadZip (Join-Path $Work "payload.zip")

    $Source = @'
using System;
using System.Diagnostics;
using System.IO;
using System.IO.Compression;
using System.Reflection;
using System.Security.Principal;

internal static class Setup
{
    private const string ProductName = "casSQL";
    private const string Version = "__VERSION__";

    private static bool silent;

    private static int Main(string[] args)
    {
        string destination = null;
        string extractOnly = null;

        foreach (string arg in args)
        {
            if (arg.Equals("/S", StringComparison.OrdinalIgnoreCase)) silent = true;
            else if (arg.StartsWith("/D=", StringComparison.OrdinalIgnoreCase)) destination = arg.Substring(3);
            else if (arg.StartsWith("/EXTRACT=", StringComparison.OrdinalIgnoreCase)) extractOnly = arg.Substring(9);
            else if (arg == "/?" || arg.Equals("/HELP", StringComparison.OrdinalIgnoreCase))
            {
                Report(ProductName + " " + Version + " - instalador\n\n" +
                       "  /S              instalacao silenciosa\n" +
                       "  /D=<caminho>    diretorio de destino\n" +
                       "  /EXTRACT=<dir>  apenas extrai os arquivos\n");
                return 0;
            }
            else
            {
                Report("Opcao desconhecida: " + arg + "\nUse /? para ajuda.");
                return 2;
            }
        }

        try
        {
            if (extractOnly != null)
            {
                Extract(extractOnly);
                Report("Arquivos extraidos em:\n" + Path.GetFullPath(extractOnly));
                return 0;
            }

            if (destination == null)
            {
                destination = Path.Combine(
                    Environment.GetFolderPath(Environment.SpecialFolder.ProgramFiles), ProductName);
            }

            if (!IsElevated() && IsProtectedPath(destination))
            {
                Report("Este instalador precisa ser executado como administrador para gravar em:\n" +
                       destination + "\n\nClique com o botao direito e escolha \"Executar como administrador\",\n" +
                       "ou use /D=<caminho> para instalar numa pasta do seu usuario.");
                return 5;
            }

            Extract(destination);
            string binDir = Path.Combine(destination, "bin");
            AddToMachinePath(binDir);

            string installer = Path.Combine(binDir, "cassql-installer.exe");
            string studio = Path.Combine(binDir, "casstudio.exe");
            if (File.Exists(studio)) CreateStartMenuShortcut("cas Management Studio", studio);
            string message =
                ProductName + " " + Version + " instalado em:\n" + destination + "\n\n" +
                "Proximo passo: definir a senha do login `sa` e registrar o servico.\n\n" +
                "  Interface grafica:  \"" + installer + "\" gui\n" +
                "  Linha de comando:   \"" + installer + "\" install --generate-password\n\n" +
                "Administracao e consultas: cas Management Studio (menu Iniciar)\n" +
                "  \"" + studio + "\"\n\n" +
                "O servico nao foi iniciado: a senha do `sa` precisa ser definida antes.";
            Report(message);

            if (!silent && File.Exists(installer))
            {
                Process.Start(new ProcessStartInfo(installer, "gui") { UseShellExecute = true });
            }
            return 0;
        }
        catch (Exception ex)
        {
            Report("Falha na instalacao:\n" + ex.Message);
            return 1;
        }
    }

    private static void Extract(string destination)
    {
        Directory.CreateDirectory(destination);
        using (Stream payload = Assembly.GetExecutingAssembly()
                   .GetManifestResourceStream("cassql.payload.zip"))
        {
            if (payload == null) throw new InvalidOperationException("payload ausente no executavel");
            using (ZipArchive zip = new ZipArchive(payload, ZipArchiveMode.Read))
            {
                foreach (ZipArchiveEntry entry in zip.Entries)
                {
                    string target = Path.GetFullPath(Path.Combine(destination, entry.FullName));
                    // Proteger contra entradas com ".." apontando fora do destino (zip slip).
                    string root = Path.GetFullPath(destination);
                    if (!target.StartsWith(root, StringComparison.OrdinalIgnoreCase))
                        throw new IOException("entrada invalida no pacote: " + entry.FullName);

                    if (string.IsNullOrEmpty(entry.Name))
                    {
                        Directory.CreateDirectory(target);
                        continue;
                    }
                    Directory.CreateDirectory(Path.GetDirectoryName(target));
                    entry.ExtractToFile(target, true);
                }
            }
        }
    }

    // Atalho .lnk no menu Iniciar (todos os usuarios se elevado). Falha aqui nao aborta a instalacao.
    private static void CreateStartMenuShortcut(string name, string target)
    {
        try
        {
            string dir = Environment.GetFolderPath(IsElevated()
                ? Environment.SpecialFolder.CommonPrograms
                : Environment.SpecialFolder.Programs);
            Type shellType = Type.GetTypeFromProgID("WScript.Shell");
            object shell = Activator.CreateInstance(shellType);
            object lnk = shellType.InvokeMember("CreateShortcut", BindingFlags.InvokeMethod, null, shell,
                new object[] { Path.Combine(dir, name + ".lnk") });
            Type lnkType = lnk.GetType();
            lnkType.InvokeMember("TargetPath", BindingFlags.SetProperty, null, lnk, new object[] { target });
            lnkType.InvokeMember("WorkingDirectory", BindingFlags.SetProperty, null, lnk,
                new object[] { Path.GetDirectoryName(target) });
            lnkType.InvokeMember("Save", BindingFlags.InvokeMethod, null, lnk, null);
        }
        catch (Exception) { }
    }

    private static void AddToMachinePath(string binDir)
    {
        try
        {
            EnvironmentVariableTarget scope = IsElevated()
                ? EnvironmentVariableTarget.Machine
                : EnvironmentVariableTarget.User;
            string current = Environment.GetEnvironmentVariable("Path", scope) ?? "";
            foreach (string part in current.Split(';'))
            {
                if (part.Trim().TrimEnd('\\').Equals(binDir.TrimEnd('\\'),
                        StringComparison.OrdinalIgnoreCase))
                    return;
            }
            string updated = current.Length == 0 || current.EndsWith(";")
                ? current + binDir
                : current + ";" + binDir;
            Environment.SetEnvironmentVariable("Path", updated, scope);
        }
        catch (Exception)
        {
            // PATH e conveniencia: a instalacao segue valida com os caminhos completos.
        }
    }

    private static bool IsElevated()
    {
        try
        {
            using (WindowsIdentity id = WindowsIdentity.GetCurrent())
            {
                return new WindowsPrincipal(id).IsInRole(WindowsBuiltInRole.Administrator);
            }
        }
        catch (Exception) { return false; }
    }

    private static bool IsProtectedPath(string path)
    {
        string full = Path.GetFullPath(path);
        foreach (Environment.SpecialFolder folder in new[] {
                     Environment.SpecialFolder.ProgramFiles,
                     Environment.SpecialFolder.ProgramFilesX86,
                     Environment.SpecialFolder.Windows })
        {
            string root = Environment.GetFolderPath(folder);
            if (root.Length > 0 && full.StartsWith(root, StringComparison.OrdinalIgnoreCase))
                return true;
        }
        return false;
    }

    private static void Report(string message)
    {
        Console.WriteLine(message);
        if (silent) return;
        try
        {
            Type mb = Type.GetType("System.Windows.Forms.MessageBox, System.Windows.Forms");
            if (mb != null)
            {
                mb.GetMethod("Show", new[] { typeof(string), typeof(string) })
                  .Invoke(null, new object[] { message, ProductName + " " + Version });
            }
        }
        catch (Exception) { }
    }
}
'@.Replace("__VERSION__", $Version)

    $SourceFile = Join-Path $Work "setup.cs"
    Set-Content -Path $SourceFile -Value $Source -Encoding UTF8

    Push-Location $Work
    try {
        $cscArgs = @(
            "/nologo", "/target:exe", "/platform:x64", "/optimize+",
            "/reference:System.IO.Compression.dll",
            "/reference:System.IO.Compression.FileSystem.dll",
            "/reference:System.Windows.Forms.dll",
            "/resource:payload.zip,cassql.payload.zip",
            "/out:$OutputExe",
            "setup.cs"
        )
        $stdout = & $Csc.FullName @cscArgs 2>&1
        if ($LASTEXITCODE -ne 0) { throw "csc.exe falhou:`n$($stdout -join "`n")" }
    } finally {
        Pop-Location
    }

    if (-not (Test-Path $OutputExe)) { throw "o .exe nao foi gerado em $OutputExe" }
    Write-Host "  self-extractor: $OutputExe"
} finally {
    Remove-Item $Work -Recurse -Force -ErrorAction SilentlyContinue
}
