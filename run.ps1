param(
    [string]$Listen = "127.0.0.1",
    [int]$Port = 1433,
    [string]$DataDir = (Join-Path $PSScriptRoot "casdata")
)

$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

if ([string]::IsNullOrWhiteSpace($env:CASSQL_SA_PASSWORD)) {
    [Console]::Error.WriteLine(@"
ERRO: A variavel de ambiente CASSQL_SA_PASSWORD nao esta definida.
Por seguranca, o casSQL nao utiliza mais senha fixa no script de inicializacao.

Defina uma senha forte antes de executar este script, por exemplo:
  `$env:CASSQL_SA_PASSWORD = "SuaSenhaForte!2026"
  .\run.ps1

Parametros opcionais:
  .\run.ps1 -Listen 127.0.0.1 -Port 1433 -DataDir ".\casdata"
"@)
    exit 1
}

$cargo = (Get-Command cargo -ErrorAction SilentlyContinue).Source
if (-not $cargo) { $cargo = "$env:USERPROFILE\.cargo\bin\cargo.exe" }
if (-not (Test-Path $cargo)) {
    [Console]::Error.WriteLine("ERRO: Cargo nao encontrado no PATH nem em '$env:USERPROFILE\.cargo\bin\cargo.exe'. Instale o toolchain Rust em https://rustup.rs/.")
    exit 1
}

& $cargo build --release --locked -p cassql-server
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "Iniciando casSQL em ${Listen}:${Port} (data-dir: $DataDir)..."
& "$PSScriptRoot\target\release\cassql.exe" `
    --data-dir $DataDir `
    --listen $Listen `
    --port $Port
