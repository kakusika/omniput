# Renders LICENSE as the RTF the installer's license page shows, so the
# license text has a single source.
param(
    [Parameter(Mandatory = $true)][string]$Source,
    [Parameter(Mandatory = $true)][string]$Destination
)

$ErrorActionPreference = "Stop"

$text = Get-Content -Raw -Encoding UTF8 -Path $Source
$builder = [System.Text.StringBuilder]::new()
foreach ($ch in $text.ToCharArray()) {
    switch ($ch) {
        '\' { [void]$builder.Append('\\') }
        '{' { [void]$builder.Append('\{') }
        '}' { [void]$builder.Append('\}') }
        "`r" { }
        "`n" { [void]$builder.Append("\par`r`n") }
        default {
            if ([int]$ch -gt 127) {
                # RTF \uN takes a signed 16-bit value, followed by an ASCII fallback.
                $code = [int]$ch
                if ($code -gt 32767) { $code -= 65536 }
                [void]$builder.Append("\u$code?")
            } else {
                [void]$builder.Append($ch)
            }
        }
    }
}

$rtf = "{\rtf1\ansi\deff0{\fonttbl{\f0 Consolas;}}\f0\fs16`r`n" + $builder.ToString() + "`r`n}"
Set-Content -Path $Destination -Value $rtf -Encoding Ascii -NoNewline
