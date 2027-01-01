# Устанавливает WinFsp без вопросов. Нужен для проверок в GitHub Actions.
$ErrorActionPreference = 'Stop'
$msi = Join-Path ([IO.Path]::GetTempPath()) 'winfsp.msi'
Invoke-WebRequest -Uri 'https://github.com/winfsp/winfsp/releases/download/v2.2/winfsp-2.2.26323.msi' -OutFile $msi
$signature = Get-AuthenticodeSignature $msi
if ($signature.Status -ne 'Valid') { throw "WinFsp signature: $($signature.Status)" }
$setup = Start-Process msiexec.exe -ArgumentList '/i', $msi, '/qn', '/norestart' -Wait -PassThru
if ($setup.ExitCode -ne 0) { throw "msiexec: $($setup.ExitCode)" }
