<#
.SYNOPSIS
  Baixa o WinSW, o wrapper que roda o casSQL como servico do Windows.

.DESCRIPTION
  `cassql.exe` e um binario de console e nao implementa o protocolo
  StartServiceCtrlDispatcher do Service Control Manager. O WinSW faz essa ponte.

  O download vem do release oficial em github.com/winsw/winsw e so e aceito se o
  SHA256 bater com o valor fixado abaixo. Atualize as duas constantes juntas ao
  subir de versao.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$OutputDir,
    [switch]$Force
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$WinSWVersion = "2.14.2"
$WinSWSha256 = "362b15af2f8914e56f79b47f464b3ed3b51e11c7aba13a3d33cb536e7e0cdb69"
$WinSWUrl = "https://github.com/winsw/winsw/releases/download/v$WinSWVersion/WinSW.NET462.exe"

New-Item -ItemType Directory -Force -Path $OutputDir | Out-Null
$Target = Join-Path $OutputDir "WinSW.NET462.exe"

if ((Test-Path $Target) -and -not $Force) {
    $existing = (Get-FileHash $Target -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($existing -eq $WinSWSha256) {
        Write-Host "  WinSW $WinSWVersion ja presente e verificado."
        return
    }
    Write-Warning "WinSW existente com hash inesperado; baixando novamente."
}

Write-Host "  Baixando WinSW $WinSWVersion..."
$Temp = "$Target.download"
try {
    Invoke-WebRequest -Uri $WinSWUrl -OutFile $Temp -UseBasicParsing -TimeoutSec 300

    $actual = (Get-FileHash $Temp -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $WinSWSha256) {
        throw @"
SHA256 do WinSW nao corresponde ao valor fixado. Download rejeitado.
  esperado: $WinSWSha256
  obtido:   $actual
  url:      $WinSWUrl
"@
    }

    Move-Item $Temp $Target -Force
    Write-Host ("  WinSW verificado: {0:N0} bytes" -f (Get-Item $Target).Length)
} finally {
    Remove-Item $Temp -Force -ErrorAction SilentlyContinue
}
