# Проверка на настоящем диске: подключает RAM-диск и работает с ним
# обычными средствами Windows. Для winfsp нужен установленный WinFsp,
# для iscsi нужны права администратора.
param(
    [Parameter(Mandatory)][string]$Exe,
    [ValidateSet('winfsp', 'iscsi')][string]$Backend = 'winfsp',
    [switch]$NoCache,
    [string]$Drive = 'R:'
)

$ErrorActionPreference = 'Stop'
$Exe = (Resolve-Path $Exe).Path
$work = Join-Path ([IO.Path]::GetTempPath()) "ramdisk-smoke-$PID"
$image = Join-Path $work 'disk.img'
$script:disk = $null

function Assert($Condition, [string]$Message) {
    if (-not $Condition) { throw "FAIL: $Message" }
    Write-Host "  ok  $Message"
}

function Start-Disk([string[]]$Extra = @()) {
    $arguments = @('mount', '--size', '256M', '--drive', $Drive, '--backend', $Backend,
        '--image', ('"{0}"' -f $image)) + $Extra
    if ($NoCache) { $arguments += '--no-cache' }
    # Буква могла остаться от прежнего процесса, поэтому готовность видна
    # только по выводу программы.
    $output = Join-Path $work 'output.txt'
    $script:disk = Start-Process $Exe -ArgumentList $arguments -PassThru -NoNewWindow -RedirectStandardOutput $output
    foreach ($attempt in 1..1800) {
        if ($script:disk.HasExited) { throw 'FAIL: ramdisk exited during startup' }
        if ((Get-Content $output -Raw) -match "unmount $Drive") { return }
        Start-Sleep -Milliseconds 100
    }
    throw 'FAIL: drive did not appear'
}

function Stop-Disk {
    & $Exe unmount $Drive
    Assert ($LASTEXITCODE -eq 0) 'unmount succeeds'
    Assert ($script:disk.WaitForExit(30000)) 'process exits'
    Assert (-not (Test-Path "$Drive\")) 'drive disappears'
}

function Get-Memory {
    $script:disk.Refresh()
    $script:disk.PrivateMemorySize64
}

function Get-Free { [IO.DriveInfo]::new($Drive).AvailableFreeSpace }

New-Item -ItemType Directory $work | Out-Null
try {
    Start-Disk
    $free = Get-Free
    $empty = Get-Memory

    Write-Host 'Files'
    $bytes = [byte[]]::new(20MB)
    [Random]::new(1).NextBytes($bytes)
    $source = Join-Path $work 'source.bin'
    [IO.File]::WriteAllBytes($source, $bytes)
    $hash = (Get-FileHash $source).Hash
    Copy-Item $source "$Drive\Data.bin"
    Assert ((Get-FileHash "$Drive\data.BIN").Hash -eq $hash) 'copy is identical, case is ignored'
    Assert ((Get-Free) -le $free - 20MB) 'free space decreases'

    Set-Content "$Drive\log.txt" 'one'
    Add-Content "$Drive\log.txt" 'two'
    Assert ((Get-Content "$Drive\log.txt").Count -eq 2) 'append works'

    Write-Host 'Directories'
    New-Item -ItemType Directory "$Drive\many\inner" | Out-Null
    foreach ($i in 1..1000) { [IO.File]::WriteAllText("$Drive\many\inner\$i.txt", "$i") }
    Assert (@(Get-ChildItem "$Drive\many\inner").Count -eq 1000) 'lists 1000 files'
    $found = [IO.Directory]::GetFiles("$Drive\", 'DATA.BIN')
    Assert ($found.Count -eq 1 -and $found[0] -ceq "$Drive\Data.bin") 'search by name keeps the original case'
    Assert ([IO.Directory]::GetFiles("$Drive\many\inner", 'missing.txt').Count -eq 0) 'search finds nothing for a missing name'
    Rename-Item "$Drive\many" 'renamed'
    Assert ((Get-Content "$Drive\renamed\inner\777.txt") -eq '777') 'renamed directory keeps files'

    Write-Host 'Programs and permissions'
    Copy-Item $Exe "$Drive\copy.exe"
    & "$Drive\copy.exe" --version | Out-Null
    Assert ($LASTEXITCODE -eq 0) 'program runs from the drive'
    & icacls "$Drive\log.txt" /grant '*S-1-5-32-545:(R)' | Out-Null
    Assert ($LASTEXITCODE -eq 0) 'permissions can be changed'
    Assert ((& icacls "$Drive\log.txt" | Out-String) -match 'BUILTIN\\Users') 'permissions are stored'

    Write-Host 'Limits'
    $failed = $false
    try { [IO.File]::WriteAllBytes("$Drive\huge.bin", [byte[]]::new(300MB)) } catch { $failed = $true }
    Assert $failed 'overflow is reported'
    Remove-Item "$Drive\huge.bin" -ErrorAction SilentlyContinue
    Assert ((Get-FileHash "$Drive\Data.bin").Hash -eq $hash) 'overflow does not damage files'

    Write-Host 'Memory'
    foreach ($i in 1..5) { Copy-Item $source "$Drive\memory$i.bin" }
    # Windows передаёт данные программе с задержкой, поэтому всё считается от
    # пустого диска: к концу ожидания в памяти лежат и остальные файлы (21 МБ).
    foreach ($attempt in 1..150) {
        if ((Get-Memory) -ge $empty + 120MB) { break }
        Start-Sleep -Milliseconds 200
    }
    $used = [int](((Get-Memory) - $empty) / 1MB)
    Assert ($used -ge 120) "files take memory ($used MB)"
    Remove-Item "$Drive\memory*.bin"
    foreach ($attempt in 1..150) {
        if ((Get-Memory) -le $empty + 35MB) { break }
        Start-Sleep -Milliseconds 200
    }
    $left = [int](((Get-Memory) - $empty) / 1MB)
    Assert ($left -le 35) "memory is returned after deletion ($used MB before, $left MB after)"

    Write-Host 'Image'
    Copy-Item $source "$Drive\last.bin"
    Stop-Disk
    & $Exe inspect $image
    Assert ($LASTEXITCODE -eq 0) 'image is valid'
    Start-Disk
    Assert ((Get-FileHash "$Drive\Data.bin").Hash -eq $hash) 'data survives a restart'
    Assert ((Get-FileHash "$Drive\last.bin").Hash -eq $hash) 'data written just before unmount is saved'
    Assert ((& icacls "$Drive\log.txt" | Out-String) -match 'BUILTIN\\Users') 'permissions survive a restart'

    Write-Host 'Crash'
    Stop-Disk
    Start-Disk '--save-every', '3s'
    Copy-Item $source "$Drive\autosaved.bin"
    Start-Sleep -Seconds 8
    $script:disk.Kill()
    $script:disk.WaitForExit()
    $clock = [Diagnostics.Stopwatch]::StartNew()
    Start-Disk
    Write-Host ('  mounted again in {0:N1} s' -f $clock.Elapsed.TotalSeconds)
    Assert ((Get-FileHash "$Drive\autosaved.bin").Hash -eq $hash) 'autosaved file survives a crash'
    Assert ((Get-FileHash "$Drive\Data.bin").Hash -eq $hash) 'older files survive a crash'
    if ($Backend -eq 'iscsi') {
        Assert ((Repair-Volume -DriveLetter $Drive[0] -Scan) -eq 'NoErrorsFound') 'NTFS is consistent after a crash'
    }

    Write-Host 'Cleanup'
    Get-ChildItem "$Drive\" -Force | Where-Object Name -ne 'System Volume Information' |
        Remove-Item -Recurse -Force
    Start-Sleep -Seconds 2
    # NTFS не уменьшает свою таблицу файлов, поэтому небольшая разница допустима.
    $lost = $free - (Get-Free)
    Assert ($lost -le 4MB) "space is returned after deletion (difference: $lost bytes)"
    Stop-Disk
    Write-Host 'All checks passed'
}
finally {
    if ($script:disk -and -not $script:disk.HasExited) { $script:disk.Kill() }
    Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
}
