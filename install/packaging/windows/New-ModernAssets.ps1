<#
.SYNOPSIS
  Gera os ativos do instalador casSQL no visual Windows 11 (Fluent, minimalista).

.DESCRIPTION
  Mesma estrutura do layout anterior (faixa no topo, barra lateral com etapas,
  caixa de conteudo), mas com a linguagem visual do Windows 11:

    - Superficies claras: #F3F3F3 (janela), #FFFFFF (cartao), #FAFAFA (barra lateral)
    - Acento azul do Windows 11: #0067C0, com hover #005FB8
    - Texto: #1A1A1A primario, #616161 secundario
    - Bordas de 1 px #E5E5E5, sem relevo 3D
    - Icones monocromaticos de traco fino, como o Segoe Fluent Icons
    - Marcadores de etapa: circulo preenchido (ativo), contorno (pendente),
      visto (concluida)

  Saida no diretorio indicado:
    bar.bmp               1 px de #F3F3F3, esticado para preencher areas
    sidebar.bmp           1 px de #FAFAFA
    card.bmp              1 px de #FFFFFF
    divider.bmp           1 px de #E5E5E5
    accent.bmp            1 px de #0067C0
    logo.bmp              marca "casSQL" + disco, para a faixa do topo
    wordmark.bmp          "casSQL" discreto para o pe da barra lateral
    step-<n>-<estado>.bmp 6 etapas x 3 estados (pending/active/done)
    hero.bmp              ilustracao do cartao (servidor + base de dados)
    icon.ico              icone do instalador e do servidor
    studio.ico            icone do cas Management Studio (atalhos, arquivos .sql)
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$OutputDir
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest
Add-Type -AssemblyName System.Drawing

New-Item -ItemType Directory -Force -Path $OutputDir | Out-Null

# Paleta Fluent / Windows 11.
$Pal = @{
    Window    = [System.Drawing.Color]::FromArgb(0xF3, 0xF3, 0xF3)
    Card      = [System.Drawing.Color]::FromArgb(0xFF, 0xFF, 0xFF)
    Sidebar   = [System.Drawing.Color]::FromArgb(0xFA, 0xFA, 0xFA)
    Divider   = [System.Drawing.Color]::FromArgb(0xE5, 0xE5, 0xE5)
    Accent    = [System.Drawing.Color]::FromArgb(0x00, 0x67, 0xC0)
    AccentDk  = [System.Drawing.Color]::FromArgb(0x00, 0x5F, 0xB8)
    AccentLt  = [System.Drawing.Color]::FromArgb(0xCF, 0xE4, 0xFA)
    TextPri   = [System.Drawing.Color]::FromArgb(0x1A, 0x1A, 0x1A)
    TextSec   = [System.Drawing.Color]::FromArgb(0x61, 0x61, 0x61)
    TextMute  = [System.Drawing.Color]::FromArgb(0x8A, 0x8A, 0x8A)
    Success   = [System.Drawing.Color]::FromArgb(0x0F, 0x7B, 0x0F)
    White     = [System.Drawing.Color]::White
}

function New-Canvas([int]$w, [int]$h, [System.Drawing.Color]$bg) {
    $bmp = New-Object System.Drawing.Bitmap($w, $h, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $g.TextRenderingHint = [System.Drawing.Text.TextRenderingHint]::ClearTypeGridFit
    $g.Clear($bg)
    return @{ Bitmap = $bmp; Graphics = $g }
}

function Save-Bmp24($bmp, [string]$path, [System.Drawing.Color]$bg) {
    $flat = New-Object System.Drawing.Bitmap($bmp.Width, $bmp.Height,
        [System.Drawing.Imaging.PixelFormat]::Format24bppRgb)
    $g = [System.Drawing.Graphics]::FromImage($flat)
    $g.Clear($bg)
    $g.DrawImageUnscaled($bmp, 0, 0)
    $g.Dispose()
    $flat.Save($path, [System.Drawing.Imaging.ImageFormat]::Bmp)
    $flat.Dispose()
}

# Retangulo de 1 px de uma cor, para o instalador esticar como superficie.
function New-Swatch([System.Drawing.Color]$color, [string]$name) {
    $c = New-Canvas 2 2 $color
    $c.Graphics.Dispose()
    Save-Bmp24 $c.Bitmap (Join-Path $OutputDir $name) $color
    $c.Bitmap.Dispose()
}

function Draw-Text([System.Drawing.Graphics]$g, [string]$text, [string]$font,
                   [single]$size, [System.Drawing.FontStyle]$style,
                   [System.Drawing.Color]$color, [single]$x, [single]$y) {
    $f = New-Object System.Drawing.Font($font, $size, $style, [System.Drawing.GraphicsUnit]::Pixel)
    $b = New-Object System.Drawing.SolidBrush($color)
    $g.DrawString($text, $f, $b, $x, $y)
    $f.Dispose(); $b.Dispose()
}

function New-RoundRect([single]$x, [single]$y, [single]$w, [single]$h, [single]$r) {
    $p = New-Object System.Drawing.Drawing2D.GraphicsPath
    $d = $r * 2
    $p.AddArc($x, $y, $d, $d, 180, 90)
    $p.AddArc($x + $w - $d, $y, $d, $d, 270, 90)
    $p.AddArc($x + $w - $d, $y + $h - $d, $d, $d, 0, 90)
    $p.AddArc($x, $y + $h - $d, $d, $d, 90, 90)
    $p.CloseFigure()
    return $p
}

# Cilindro de base de dados, em traco fino e com o azul de acento.
function Draw-Database([System.Drawing.Graphics]$g, [single]$x, [single]$y,
                       [single]$w, [single]$h, [System.Drawing.Color]$color,
                       [single]$stroke) {
    $ellH = $h * 0.26
    $pen = New-Object System.Drawing.Pen($color, $stroke)
    $pen.LineJoin = [System.Drawing.Drawing2D.LineJoin]::Round
    $g.DrawEllipse($pen, $x, $y, $w, $ellH)
    $g.DrawArc($pen, $x, $y + $h - $ellH, $w, $ellH, 0, 180)
    $g.DrawLine($pen, $x, $y + $ellH / 2, $x, $y + $h - $ellH / 2)
    $g.DrawLine($pen, $x + $w, $y + $ellH / 2, $x + $w, $y + $h - $ellH / 2)
    $g.DrawArc($pen, $x, $y + ($h - $ellH) * 0.5, $w, $ellH, 0, 180)
    $pen.Dispose()
}

# Cilindro preenchido, para o logo.
function Draw-DatabaseSolid([System.Drawing.Graphics]$g, [single]$x, [single]$y,
                            [single]$w, [single]$h) {
    $ellH = $h * 0.28
    $body = New-Object System.Drawing.SolidBrush($Pal.Accent)
    $g.FillRectangle($body, $x, $y + $ellH / 2, $w, $h - $ellH)
    $g.FillEllipse($body, $x, $y + $h - $ellH, $w, $ellH)
    $body.Dispose()
    $top = New-Object System.Drawing.SolidBrush(
        [System.Drawing.Color]::FromArgb(0x4C, 0x9A, 0xE8))
    $g.FillEllipse($top, $x, $y, $w, $ellH)
    $top.Dispose()
}

# --------------------------------------------------------------------------
# Superficies de cor
# --------------------------------------------------------------------------
New-Swatch $Pal.Window  "bar.bmp"
New-Swatch $Pal.Sidebar "sidebar.bmp"
New-Swatch $Pal.Card    "card.bmp"
New-Swatch $Pal.Divider "divider.bmp"
New-Swatch $Pal.Accent  "accent.bmp"
New-Swatch $Pal.White   "white.bmp"

# --------------------------------------------------------------------------
# logo.bmp: faixa do topo, fundo claro, disco + "casSQL" + "Setup"
# --------------------------------------------------------------------------
$c = New-Canvas 420 56 $Pal.Window
$g = $c.Graphics
Draw-DatabaseSolid $g 8 14 22 28
Draw-Text $g "casSQL" "Segoe UI Variable Display" 26 ([System.Drawing.FontStyle]::Bold) $Pal.TextPri 42 12
Draw-Text $g "Setup" "Segoe UI Variable Display" 26 ([System.Drawing.FontStyle]::Regular) $Pal.TextSec 142 12
$g.Dispose()
Save-Bmp24 $c.Bitmap (Join-Path $OutputDir "logo.bmp") $Pal.Window
$c.Bitmap.Dispose()

# --------------------------------------------------------------------------
# wordmark.bmp: marca discreta no pe da barra lateral
# --------------------------------------------------------------------------
$c = New-Canvas 160 30 $Pal.Sidebar
$g = $c.Graphics
Draw-DatabaseSolid $g 2 7 14 17
Draw-Text $g "casSQL" "Segoe UI" 15 ([System.Drawing.FontStyle]::Bold) $Pal.TextMute 22 5
$g.Dispose()
Save-Bmp24 $c.Bitmap (Join-Path $OutputDir "wordmark.bmp") $Pal.Sidebar
$c.Bitmap.Dispose()

# --------------------------------------------------------------------------
# Marcadores de etapa: 20x20, tres estados, fundo da barra lateral
# --------------------------------------------------------------------------
function New-StepMarker([int]$index, [string]$state, [string]$path) {
    $c = New-Canvas 20 20 $Pal.Sidebar
    $g = $c.Graphics
    switch ($state) {
        "done" {
            $b = New-Object System.Drawing.SolidBrush($Pal.Accent)
            $g.FillEllipse($b, 2, 2, 15, 15)
            $b.Dispose()
            $p = New-Object System.Drawing.Pen($Pal.White, 2)
            $p.StartCap = [System.Drawing.Drawing2D.LineCap]::Round
            $p.EndCap = [System.Drawing.Drawing2D.LineCap]::Round
            $g.DrawLines($p, [System.Drawing.PointF[]]@(
                (New-Object System.Drawing.PointF(6, 10)),
                (New-Object System.Drawing.PointF(8.6, 13)),
                (New-Object System.Drawing.PointF(13.5, 6.5))))
            $p.Dispose()
        }
        "active" {
            $ring = New-Object System.Drawing.Pen($Pal.Accent, 2)
            $g.DrawEllipse($ring, 2, 2, 15, 15)
            $ring.Dispose()
            $b = New-Object System.Drawing.SolidBrush($Pal.Accent)
            $g.FillEllipse($b, 6, 6, 7, 7)
            $b.Dispose()
        }
        default {
            $ring = New-Object System.Drawing.Pen($Pal.Divider, 2)
            $g.DrawEllipse($ring, 2, 2, 15, 15)
            $ring.Dispose()
            $n = New-Object System.Drawing.SolidBrush($Pal.TextMute)
            $f = New-Object System.Drawing.Font("Segoe UI", 9,
                [System.Drawing.FontStyle]::Regular, [System.Drawing.GraphicsUnit]::Pixel)
            $fmt = New-Object System.Drawing.StringFormat
            $fmt.Alignment = [System.Drawing.StringAlignment]::Center
            $fmt.LineAlignment = [System.Drawing.StringAlignment]::Center
            $g.DrawString([string]$index, $f, $n,
                (New-Object System.Drawing.RectangleF(2, 2.5, 16, 16)), $fmt)
            $fmt.Dispose(); $f.Dispose(); $n.Dispose()
        }
    }
    $g.Dispose()
    Save-Bmp24 $c.Bitmap $path $Pal.Sidebar
    $c.Bitmap.Dispose()
}

for ($i = 1; $i -le 6; $i++) {
    foreach ($st in @("pending", "active", "done")) {
        New-StepMarker $i $st (Join-Path $OutputDir "step-$i-$st.bmp")
    }
}

# --------------------------------------------------------------------------
# hero.bmp: ilustracao do cartao, traco fino sobre branco
# --------------------------------------------------------------------------
$c = New-Canvas 112 112 $Pal.Card
$g = $c.Graphics
# Cartao do servidor, cantos arredondados.
$path = New-RoundRect 14 10 84 54 6
$fill = New-Object System.Drawing.SolidBrush(
    [System.Drawing.Color]::FromArgb(0xEF, 0xF6, 0xFC))
$g.FillPath($fill, $path)
$fill.Dispose()
$pen = New-Object System.Drawing.Pen($Pal.Accent, 1.6)
$g.DrawPath($pen, $path)
$path.Dispose()
# Linhas de tabela dentro do cartao.
$thin = New-Object System.Drawing.Pen($Pal.Accent, 1.2)
$g.DrawLine($thin, 24, 26, 88, 26)
$g.DrawLine($thin, 24, 37, 72, 37)
$g.DrawLine($thin, 24, 48, 80, 48)
$g.DrawLine($pen, 24, 20, 88, 20)
$thin.Dispose()
$pen.Dispose()
# Base de dados, em traco, sobreposta ao canto.
Draw-Database $g 56 58 42 44 $Pal.Accent 1.8
$g.Dispose()
Save-Bmp24 $c.Bitmap (Join-Path $OutputDir "hero.bmp") $Pal.Card
$c.Bitmap.Dispose()

# --------------------------------------------------------------------------
# icon.ico: quadrado arredondado com gradiente de acento e o disco
# --------------------------------------------------------------------------
function New-IconBitmap([int]$size) {
    $bmp = New-Object System.Drawing.Bitmap($size, $size,
        [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $g.Clear([System.Drawing.Color]::Transparent)

    $inset = [Math]::Max(1, [int]($size * 0.05))
    $box = $size - ($inset * 2)
    $radius = [Math]::Max(2, [int]($size * 0.21))
    $path = New-RoundRect $inset $inset $box $box $radius
    $rect = New-Object System.Drawing.Rectangle($inset, $inset, $box, $box)
    $grad = New-Object System.Drawing.Drawing2D.LinearGradientBrush(
        $rect,
        [System.Drawing.Color]::FromArgb(0x33, 0x8F, 0xE0),
        $Pal.AccentDk, 125.0)
    $g.FillPath($grad, $path)
    $grad.Dispose()
    $path.Dispose()

    if ($size -ge 24) {
        $w = $size * 0.46
        $h = $size * 0.50
        $x = ($size - $w) / 2
        $y = ($size - $h) / 2
        $ellH = $h * 0.28
        $white = New-Object System.Drawing.SolidBrush($Pal.White)
        $g.FillRectangle($white, $x, $y + $ellH / 2, $w, $h - $ellH)
        $g.FillEllipse($white, $x, $y + $h - $ellH, $w, $ellH)
        $white.Dispose()
        $soft = New-Object System.Drawing.SolidBrush(
            [System.Drawing.Color]::FromArgb(0xD6, 0xE8, 0xF8))
        $g.FillEllipse($soft, $x, $y, $w, $ellH)
        $soft.Dispose()
    } else {
        $white = New-Object System.Drawing.SolidBrush($Pal.White)
        $g.FillEllipse($white, $size * 0.3, $size * 0.3, $size * 0.4, $size * 0.4)
        $white.Dispose()
    }
    $g.Dispose()
    return $bmp
}

# Icone do cas Management Studio: mesmo quadrado de acento, com uma janela de
# consulta (barra de titulo + linhas de grade) sobre o disco. Precisa ser
# distinto do icone do servidor: os dois aparecem lado a lado no menu Iniciar.
function New-StudioIconBitmap([int]$size) {
    $bmp = New-Object System.Drawing.Bitmap($size, $size,
        [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $g.Clear([System.Drawing.Color]::Transparent)

    $inset = [Math]::Max(1, [int]($size * 0.05))
    $box = $size - ($inset * 2)
    $radius = [Math]::Max(2, [int]($size * 0.21))
    $path = New-RoundRect $inset $inset $box $box $radius
    $rect = New-Object System.Drawing.Rectangle($inset, $inset, $box, $box)
    $grad = New-Object System.Drawing.Drawing2D.LinearGradientBrush(
        $rect,
        [System.Drawing.Color]::FromArgb(0x2B, 0x3A, 0x55),
        [System.Drawing.Color]::FromArgb(0x14, 0x1C, 0x2C), 125.0)
    $g.FillPath($grad, $path)
    $grad.Dispose()
    $path.Dispose()

    # Janela de consulta.
    $wx = $size * 0.20; $wy = $size * 0.22; $ww = $size * 0.60; $wh = $size * 0.46
    $white = New-Object System.Drawing.SolidBrush($Pal.White)
    $g.FillRectangle($white, $wx, $wy, $ww, $wh)
    $white.Dispose()
    $bar = New-Object System.Drawing.SolidBrush(
        [System.Drawing.Color]::FromArgb(0x4C, 0x9A, 0xE8))
    $g.FillRectangle($bar, $wx, $wy, $ww, [Math]::Max(1, $wh * 0.22))
    $bar.Dispose()
    if ($size -ge 32) {
        $pen = New-Object System.Drawing.Pen(
            [System.Drawing.Color]::FromArgb(0xB8, 0xC4, 0xD4), [single]([Math]::Max(1, $size / 48)))
        foreach ($f in 0.45, 0.62, 0.79) {
            $ly = $wy + $wh * $f
            $g.DrawLine($pen, $wx + $ww * 0.10, $ly, $wx + $ww * 0.90, $ly)
        }
        $pen.Dispose()
    }

    # Disco de acento no canto inferior direito.
    $dw = $size * 0.34; $dh = $size * 0.34
    $dx = $size * 0.56; $dy = $size * 0.56
    $ellH = $dh * 0.30
    $acc = New-Object System.Drawing.SolidBrush($Pal.Accent)
    $g.FillRectangle($acc, $dx, $dy + $ellH / 2, $dw, $dh - $ellH)
    $g.FillEllipse($acc, $dx, $dy + $dh - $ellH, $dw, $ellH)
    $acc.Dispose()
    $top = New-Object System.Drawing.SolidBrush(
        [System.Drawing.Color]::FromArgb(0x7F, 0xB8, 0xF0))
    $g.FillEllipse($top, $dx, $dy, $dw, $ellH)
    $top.Dispose()

    $g.Dispose()
    return $bmp
}

# Grava um .ico multi-resolucao (payload PNG, aceito desde o Windows Vista).
function Write-Ico([scriptblock]$Render, [string]$Path) {
    $pngs = @()
    foreach ($s in @(16, 20, 24, 32, 48, 64, 128, 256)) {
        $bmp = & $Render $s
        $ms = New-Object System.IO.MemoryStream
        $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
        $pngs += ,@{ Size = $s; Bytes = $ms.ToArray() }
        $ms.Dispose(); $bmp.Dispose()
    }
    $fs = [System.IO.File]::Create($Path)
    try {
        $bw = New-Object System.IO.BinaryWriter($fs)
        $bw.Write([uint16]0); $bw.Write([uint16]1); $bw.Write([uint16]$pngs.Count)
        $offset = 6 + (16 * $pngs.Count)
        foreach ($p in $pngs) {
            $dim = if ($p.Size -ge 256) { 0 } else { $p.Size }
            $bw.Write([byte]$dim); $bw.Write([byte]$dim)
            $bw.Write([byte]0); $bw.Write([byte]0)
            $bw.Write([uint16]1); $bw.Write([uint16]32)
            $bw.Write([uint32]$p.Bytes.Length); $bw.Write([uint32]$offset)
            $offset += $p.Bytes.Length
        }
        foreach ($p in $pngs) { $bw.Write($p.Bytes) }
        $bw.Flush()
    } finally { $fs.Dispose() }
}

Write-Ico { param($s) New-IconBitmap $s }       (Join-Path $OutputDir "icon.ico")
Write-Ico { param($s) New-StudioIconBitmap $s } (Join-Path $OutputDir "studio.ico")

# Nomes que as diretivas Wizard*ImageFile do Inno esperam.
Copy-Item (Join-Path $OutputDir "logo.bmp") (Join-Path $OutputDir "wizard-large.bmp") -Force
Copy-Item (Join-Path $OutputDir "hero.bmp") (Join-Path $OutputDir "wizard-small.bmp") -Force

Get-ChildItem $OutputDir -File | Sort-Object Name | ForEach-Object {
    Write-Host ("  {0,-24} {1,8:N0} bytes" -f $_.Name, $_.Length)
}
