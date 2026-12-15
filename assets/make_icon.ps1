param(
    [string]$Out = "C:\Users\lm\Doubao\chats\2026-12-11\new-chat\vdrop\assets\vdrop.ico"
)
Add-Type -AssemblyName System.Drawing

# 与界面里标题区一致：18x18 圆角方块，半径 5，主色 #2F6BE4，白色 V
$Sizes = 16, 20, 24, 32, 40, 48, 64, 128, 256
$R = 47, 107, 228
$script:pngs = @{}

function New-IconBitmap([int]$s) {
    $bmp = New-Object System.Drawing.Bitmap($s, $s, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $g.TextRenderingHint = [System.Drawing.Text.TextRenderingHint]::AntiAliasGridFit
    $g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
    $g.Clear([System.Drawing.Color]::Transparent)

    $rr = if ($s -le 20) { [single]([double]$s * 0.22) } else { [single]([double]$s * 0.28) }   # 小尺寸圆角收一点，留出 V 的空间
    $pad = [single]([double]$s * 0.03)         # 留一点外边距，避免贴边被裁
    $d = [single]([double]$s - 2 * $pad)
    $path = New-Object System.Drawing.Drawing2D.GraphicsPath
    $path.AddArc($pad, $pad, 2 * $rr, 2 * $rr, 180, 90)
    $path.AddArc($pad + $d - 2 * $rr, $pad, 2 * $rr, 2 * $rr, 270, 90)
    $path.AddArc($pad + $d - 2 * $rr, $pad + $d - 2 * $rr, 2 * $rr, 2 * $rr, 0, 90)
    $path.AddArc($pad, $pad + $d - 2 * $rr, 2 * $rr, 2 * $rr, 90, 90)
    $path.CloseFigure()

    $brush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(255, $R[0], $R[1], $R[2]))
    $g.FillPath($brush, $path)

    # 白色 V：小尺寸用折线描边保证清晰，大尺寸用与界面相同的字体
    if ($s -le 24) {
        $pen = New-Object System.Drawing.Pen([System.Drawing.Color]::White, [single]([double]$s * 0.145))
        $pen.LineJoin = [System.Drawing.Drawing2D.LineJoin]::Miter
        $pen.StartCap = [System.Drawing.Drawing2D.LineCap]::Flat
        $pen.EndCap = [System.Drawing.Drawing2D.LineCap]::Flat
        $pts = @(
            (New-Object System.Drawing.PointF([single]([double]$s * 0.30), [single]([double]$s * 0.28))),
            (New-Object System.Drawing.PointF([single]([double]$s * 0.50), [single]([double]$s * 0.73))),
            (New-Object System.Drawing.PointF([single]([double]$s * 0.70), [single]([double]$s * 0.28)))
        )
        $g.DrawLines($pen, [System.Drawing.PointF[]]$pts)
        $pen.Dispose()
    } else {
        $fs = [single]([double]$s * 0.64)
        $font = New-Object System.Drawing.Font("Microsoft YaHei UI", $fs, [System.Drawing.FontStyle]::Bold, [System.Drawing.GraphicsUnit]::Pixel)
        $sf = New-Object System.Drawing.StringFormat
        $sf.Alignment = [System.Drawing.StringAlignment]::Center
        $sf.LineAlignment = [System.Drawing.StringAlignment]::Center
        $sf.FormatFlags = [System.Drawing.StringFormatFlags]::NoClip
        $rect = New-Object System.Drawing.RectangleF(0, 0, $s, $s)
        $g.DrawString("V", $font, [System.Drawing.Brushes]::White, $rect, $sf)
        $font.Dispose()
    }

    $g.Dispose()
    $brush.Dispose()
    return $bmp
}

function Get-BmpBytes($bmp) {
    $s = $bmp.Width
    $ms = New-Object System.IO.MemoryStream
    $bw = New-Object System.IO.BinaryWriter($ms)
    # BITMAPINFOHEADER：高度写两倍（XOR + AND）
    $bw.Write([uint32]40)
    $bw.Write([int32]$s)
    $bw.Write([int32]($s * 2))
    $bw.Write([uint16]1)
    $bw.Write([uint16]32)
    $bw.Write([uint32]0)
    $bw.Write([uint32]($s * $s * 4))
    $bw.Write([int32]0); $bw.Write([int32]0)
    $bw.Write([uint32]0); $bw.Write([uint32]0)
    for ($y = $s - 1; $y -ge 0; $y--) {
        for ($x = 0; $x -lt $s; $x++) {
            $c = $bmp.GetPixel($x, $y)
            $bw.Write([byte]$c.B); $bw.Write([byte]$c.G); $bw.Write([byte]$c.R); $bw.Write([byte]$c.A)
        }
    }
    $maskRow = [int]([math]::Ceiling($s / 32.0) * 4)
    for ($y = 0; $y -lt $s; $y++) { for ($i = 0; $i -lt $maskRow; $i++) { $bw.Write([byte]0) } }
    $bw.Flush()
    $bytes = $ms.ToArray()
    $bw.Dispose(); $ms.Dispose()
    return , $bytes
}

$entries = @()
foreach ($s in $Sizes) {
    $bmp = New-IconBitmap $s
    if ($s -ge 128) {
        $ms = New-Object System.IO.MemoryStream
        $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
        $data = $ms.ToArray(); $ms.Dispose()
        $entries += [pscustomobject]@{ Size = $s; Data = $data; Png = $true }
    } else {
        $entries += [pscustomobject]@{ Size = $s; Data = (Get-BmpBytes $bmp); Png = $false }
    }
    $bmp.Dispose()
}

$dir = Split-Path -Parent $Out
if (-not (Test-Path $dir)) { New-Item -ItemType Directory -Path $dir -Force | Out-Null }

$fs = [System.IO.File]::Create($Out)
$bw = New-Object System.IO.BinaryWriter($fs)
$bw.Write([uint16]0); $bw.Write([uint16]1); $bw.Write([uint16]$entries.Count)
$offset = 6 + 16 * $entries.Count
foreach ($e in $entries) {
    $dim = if ($e.Size -ge 256) { 0 } else { $e.Size }
    $bw.Write([byte]$dim); $bw.Write([byte]$dim)
    $bw.Write([byte]0); $bw.Write([byte]0)
    $bw.Write([uint16]1); $bw.Write([uint16]32)
    $bw.Write([uint32]$e.Data.Length)
    $bw.Write([uint32]$offset)
    $offset += $e.Data.Length
}
foreach ($e in $entries) { $bw.Write($e.Data) }
$bw.Flush(); $bw.Dispose(); $fs.Dispose()

"输出: $Out"
"大小: " + (Get-Item $Out).Length + " 字节"
