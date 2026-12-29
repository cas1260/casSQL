<#
.SYNOPSIS
  Gera os dois instaladores .exe para Windows x64: o completo do casSQL e o so do casStudio.

.DESCRIPTION
  Compila cassql, cassql-cli, cassql-installer e casstudio (cas Management Studio), monta o
  diretorio de staging e produz:
    dist/casSQL-<versao>-x86_64-setup.exe  (instalador grafico/silencioso)
    dist/casSQL-<versao>-x86_64.zip        (pacote portavel)
    dist/casStudio-<versao>-x86_64-setup.exe  (so o casStudio; exige o Inno Setup)
  mais os .sha256 correspondentes.

  Sem Inno Setup ou NSIS instalados, o .exe e um self-extractor PowerShell
  (payload ZIP em base64 anexado a um cabecalho .ps1 convertido em .exe
  via o compilador C# do .NET, presente em toda instalacao do Windows).
#>
[CmdletBinding()]
param(
    [string]$Version,
    [string]$OutputDir,
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$ScriptDir = if ($PSScriptRoot) { $PSScriptRoot } else { Split-Path -Parent $MyInvocation.MyCommand.Definition }
$RepoRoot = (Resolve-Path (Join-Path $ScriptDir "..\..")).Path
if (-not $OutputDir) { $OutputDir = Join-Path $RepoRoot "dist" }
$Target = "x86_64-pc-windows-msvc"

function Find-Tool([string]$Name) {
    $cmd = Get-Command $Name -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    return $null
}

function Get-CargoPath {
    $cargo = Find-Tool "cargo"
    if (-not $cargo) { $cargo = Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe" }
    if (-not (Test-Path $cargo)) { throw "Cargo nao encontrado. Instale o toolchain Rust em https://rustup.rs/." }
    return $cargo
}

function Get-ProjectVersion {
    $line = Select-String -Path (Join-Path $RepoRoot "Cargo.toml") -Pattern '^version\s*=\s*"([^"]+)"' |
        Select-Object -First 1
    if (-not $line) { throw "Nao foi possivel ler a versao de Cargo.toml." }
    return $line.Matches[0].Groups[1].Value
}

if (-not $Version) { $Version = Get-ProjectVersion }
$PkgName = "casSQL-$Version-x86_64"
$Stage = Join-Path $OutputDir "stage\$PkgName"
$ReleaseDir = Join-Path $RepoRoot "target\$Target\release"

# Auxiliar .NET do CLR: sem o SDK nao ha pacote.
$Dotnet = Find-Tool "dotnet"
if (-not $Dotnet -or -not (& $Dotnet --list-sdks | Select-String -Pattern '^10\.')) {
    throw "SDK do .NET 10 nao encontrado (auxiliar CLR, tools\cassql-clr). Instale em https://dotnet.microsoft.com/download/dotnet/10.0."
}
$ClrFiles = @("cassql-clr.dll", "cassql-clr.runtimeconfig.json", "shim/System.Data.dll")

if (-not $SkipBuild) {
    Write-Host "Compilando binarios release ($Target)..."
    & (Get-CargoPath) build --release --locked --target $Target `
        -p cassql-server -p cassql-cli -p cassql-installer -p casstudio
    if ($LASTEXITCODE -ne 0) { throw "Falha na compilacao (codigo $LASTEXITCODE)." }
}

$Binaries = @("cassql.exe", "cassql-cli.exe", "cassql-installer.exe", "casstudio.exe")
foreach ($b in $Binaries) {
    if (-not (Test-Path (Join-Path $ReleaseDir $b))) {
        throw "Binario ausente: $(Join-Path $ReleaseDir $b). Rode sem -SkipBuild."
    }
}

Write-Host "Montando staging em $Stage..."
if (Test-Path $Stage) { Remove-Item $Stage -Recurse -Force }
New-Item -ItemType Directory -Force -Path (Join-Path $Stage "bin") | Out-Null
foreach ($b in $Binaries) { Copy-Item (Join-Path $ReleaseDir $b) (Join-Path $Stage "bin\$b") }
Write-Host "Publicando o auxiliar CLR..."
& $Dotnet publish (Join-Path $RepoRoot "tools\cassql-clr\cassql-clr.csproj") -c Release --no-self-contained `
    -p:UseAppHost=false -p:DebugType=none -p:DebugSymbols=false "-p:PathMap=$RepoRoot=/cassql" `
    -o (Join-Path $Stage "bin\clr")
if ($LASTEXITCODE -ne 0) { throw "Falha ao publicar o auxiliar CLR (codigo $LASTEXITCODE)." }
Copy-Item (Join-Path $RepoRoot "LICENSE") (Join-Path $Stage "LICENSE")
Copy-Item (Join-Path $RepoRoot "config.example.json") (Join-Path $Stage "config.example.json")
# Os dois README tem o mesmo nome de arquivo; copiar com destino explicito evita
# que o do instalador sobrescreva o principal.
Copy-Item (Join-Path $RepoRoot "README.md") (Join-Path $Stage "README-casSQL.md")
Copy-Item (Join-Path $RepoRoot "README.en.md") (Join-Path $Stage "README-casSQL.en.md")
Copy-Item (Join-Path $RepoRoot "install\README.md") (Join-Path $Stage "README-installer.md")

# Atalho pos-instalacao: abre a interface grafica do instalador de servico.
@'
@echo off
rem Abre a interface grafica do instalador de servico do casSQL.
"%~dp0bin\cassql-installer.exe" gui
'@ | Set-Content (Join-Path $Stage "Configurar-Servico.cmd") -Encoding ascii

@'
@echo off
rem Abre o cas Management Studio (administracao e consultas do casSQL).
start "" "%~dp0bin\casstudio.exe" %*
'@ | Set-Content (Join-Path $Stage "casStudio.cmd") -Encoding ascii

New-Item -ItemType Directory -Force -Path $OutputDir | Out-Null
$ZipPath = Join-Path $OutputDir "$PkgName.zip"
Write-Host "Gerando $ZipPath..."
if (Test-Path $ZipPath) { Remove-Item $ZipPath -Force }
Compress-Archive -Path (Join-Path $Stage "*") -DestinationPath $ZipPath -Force

# --------------------------------------------------------------------------
# Instalador .exe
# --------------------------------------------------------------------------
$SetupPath = Join-Path $OutputDir "$PkgName-setup.exe"
$StudioName = "casStudio-$Version-x86_64-setup"
$StudioPath = Join-Path $OutputDir "$StudioName.exe"
# Um instalador de outra rodada nao pode passar por novo se esta falhar.
if (Test-Path $StudioPath) { Remove-Item $StudioPath -Force }
$Iscc = Find-Tool "iscc"
if (-not $Iscc) {
    $Candidate = "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe"
    if (Test-Path $Candidate) { $Iscc = $Candidate }
}

if ($Iscc) {
    Write-Host "Inno Setup encontrado; gerando instalador grafico nativo..."

    $Assets = Join-Path $OutputDir "stage\assets"
    # Limpa antes de gerar: bitmaps de uma versao anterior do tema ficavam no
    # diretorio e entravam no pacote sem serem usados.
    if (Test-Path $Assets) { Remove-Item $Assets -Recurse -Force }
    Write-Host "Gerando icone e bitmaps do wizard (visual Windows 11)..."
    & (Join-Path $ScriptDir "windows\New-ModernAssets.ps1") -OutputDir $Assets

    $Vendor = Join-Path $ScriptDir "windows\vendor"
    $WinSW = Join-Path $Vendor "WinSW.NET462.exe"
    if (-not (Test-Path $WinSW)) {
        Write-Host "Baixando o WinSW (wrapper de servico)..."
        & (Join-Path $ScriptDir "windows\Get-WinSW.ps1") -OutputDir $Vendor
    }

    # VersionInfoVersion exige quatro componentes numericos (x.y.z.w).
    $Version4 = $Version
    $numeric = ($Version -split '-')[0]
    $parts = @($numeric -split '\.')
    while ($parts.Count -lt 4) { $parts += "0" }
    $Version4 = ($parts[0..3] -join ".")

    # Encoding explicito via .NET. O Inno Setup 6 so le acentos de um .iss em UTF-8
    # COM BOM; sem BOM ele assume ANSI e "Licença" vira "LicenÃ§a". Get-Content e
    # Set-Content -Encoding UTF8 mudam de comportamento entre o PowerShell 5.1 e o 7
    # (o 5.1 le arquivo sem BOM como ANSI), entao os dois arquivos sao lidos como
    # UTF-8 e gravados com BOM, de forma identica em qualquer versao.
    $Utf8Bom = New-Object System.Text.UTF8Encoding($true)
    $Utf8 = New-Object System.Text.UTF8Encoding($false)
    $StageDir = Join-Path $OutputDir "stage"

    # O #include de modern-ui.iss resolve relativo ao .iss, nao ao template.
    [System.IO.File]::WriteAllText((Join-Path $StageDir "modern-ui.iss"),
        [System.IO.File]::ReadAllText((Join-Path $ScriptDir "windows\modern-ui.iss"), $Utf8),
        $Utf8Bom)

    # Nomes distintos de proposito: variaveis do PowerShell nao diferenciam
    # maiusculas, e "$iss" sobrescrevia o caminho "$Iss" com o conteudo do script.
    foreach ($Setup in @(@("cassql", "$PkgName-setup"), @("casstudio", $StudioName))) {
        $Iss = Join-Path $StageDir "$($Setup[0]).iss"
        $template = [System.IO.File]::ReadAllText(
            (Join-Path $ScriptDir "windows\$($Setup[0]).iss.template"), $Utf8)
        $issText = $template.
            Replace("@VERSION@", $Version).
            Replace("@VERSION4@", $Version4).
            Replace("@STAGE@", $Stage).
            Replace("@ASSETS@", (Resolve-Path $Assets).Path).
            Replace("@VENDOR@", (Resolve-Path $Vendor).Path).
            Replace("@OUTDIR@", (Resolve-Path $OutputDir).Path).
            Replace("@OUTNAME@", $Setup[1])
        if ($issText -match '@[A-Z0-9]+@') {
            throw "Marcador nao substituido em $($Setup[0]).iss: $($Matches[0])"
        }
        [System.IO.File]::WriteAllText($Iss, $issText, $Utf8Bom)
        & $Iscc "/Q" $Iss
        if ($LASTEXITCODE -ne 0) { throw "Inno Setup falhou em $($Setup[0]).iss (codigo $LASTEXITCODE)." }
    }
} else {
    Write-Host "Inno Setup ausente; gerando self-extractor .exe..."
    & (Join-Path $ScriptDir "windows\New-SelfExtractor.ps1") `
        -PayloadZip $ZipPath -OutputExe $SetupPath -Version $Version
    Write-Warning "Sem o Inno Setup nao ha instalador so do casStudio. Uma versao publicada precisa dos dois."
}

# O instalador .exe sai do mesmo staging (Inno Setup) ou deste .zip (self-extractor).
Add-Type -AssemblyName System.IO.Compression.FileSystem
$zip = [System.IO.Compression.ZipFile]::OpenRead((Resolve-Path $ZipPath).Path)
try { $entries = @($zip.Entries | ForEach-Object { $_.FullName.Replace('\', '/') }) } finally { $zip.Dispose() }
foreach ($f in $ClrFiles) {
    if ($entries -notcontains "bin/clr/$f") { throw "Pacote sem o auxiliar CLR: falta bin/clr/$f em $ZipPath." }
}

foreach ($f in @($ZipPath, $SetupPath, $StudioPath)) {
    if (Test-Path $f) {
        $h = (Get-FileHash -Path $f -Algorithm SHA256).Hash.ToLowerInvariant()
        "$h  $(Split-Path $f -Leaf)`n" | Out-File "$f.sha256" -Encoding ascii -NoNewline
    }
}

Write-Host "`nArtefatos em $((Resolve-Path $OutputDir).Path):"
Get-ChildItem $OutputDir -File | Where-Object { $_.Name -like "$PkgName*" -or $_.Name -like "$StudioName*" } |
    ForEach-Object { "  {0,-46} {1,10:N0} bytes" -f $_.Name, $_.Length }
