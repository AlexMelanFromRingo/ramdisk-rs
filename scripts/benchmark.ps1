# Замер скорости. Сравнивает указанные папки одинаковыми операциями.
# Пример: ./scripts/benchmark.ps1 R:\, C:\Temp
param([Parameter(Mandatory)][string[]]$Path, [int]$SizeMB = 512, [double]$Seconds = 2)

$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Diagnostics;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

public static class RamdiskBench {
    [DllImport("kernel32", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern SafeFileHandle CreateFileW(string name, uint access, uint share, IntPtr security, uint mode, uint flags, IntPtr template);
    [DllImport("kernel32", SetLastError = true)]
    static extern bool ReadFile(SafeFileHandle file, IntPtr buffer, int size, out int done, IntPtr overlapped);
    [DllImport("kernel32", SetLastError = true)]
    static extern bool WriteFile(SafeFileHandle file, IntPtr buffer, int size, out int done, IntPtr overlapped);
    [DllImport("kernel32", SetLastError = true)]
    static extern bool SetFilePointerEx(SafeFileHandle file, long offset, IntPtr position, uint method);
    [DllImport("kernel32", SetLastError = true)]
    static extern IntPtr VirtualAlloc(IntPtr address, IntPtr size, uint type, uint protect);

    // Возвращает МиБ/с. direct отключает кэш Windows.
    public static double Run(string path, long size, int block, bool random, bool write, bool direct, double seconds) {
        IntPtr buffer = VirtualAlloc(IntPtr.Zero, (IntPtr)block, 0x3000, 4);
        byte[] noise = new byte[block];
        new Random(1).NextBytes(noise);
        Marshal.Copy(noise, 0, buffer, block);
        using (var file = CreateFileW(path, 0xC0000000, 3, IntPtr.Zero, 4, direct ? 0x20000000u : 0u, IntPtr.Zero)) {
            if (file.IsInvalid) throw new Win32Exception();
            var order = new Random(2);
            long blocks = size / block, count = 0;
            var clock = Stopwatch.StartNew();
            while (seconds > 0 ? clock.Elapsed.TotalSeconds < seconds : count < blocks) {
                long place = random ? (long)(order.NextDouble() * blocks) : count % blocks;
                int done;
                if (!SetFilePointerEx(file, place * block, IntPtr.Zero, 0)) throw new Win32Exception();
                bool ok = write ? WriteFile(file, buffer, block, out done, IntPtr.Zero) : ReadFile(file, buffer, block, out done, IntPtr.Zero);
                if (!ok || done != block) throw new Win32Exception();
                count++;
            }
            return count * (double)block / 1048576 / clock.Elapsed.TotalSeconds;
        }
    }
}
'@

foreach ($folder in $Path) {
    $work = Join-Path $folder "ramdisk-bench-$PID"
    New-Item -ItemType Directory $work | Out-Null
    try {
        $file = Join-Path $work 'data.bin'
        $size = $SizeMB * 1MB
        $result = [ordered]@{ Path = $folder }
        [RamdiskBench]::Run($file, $size, 1MB, $false, $true, $false, 0) | Out-Null
        foreach ($mode in @(@('direct', $true), @('cached', $false))) {
            $result["$($mode[0]) read 1M"] = [RamdiskBench]::Run($file, $size, 1MB, $false, $false, $mode[1], $Seconds)
            $result["$($mode[0]) write 1M"] = [RamdiskBench]::Run($file, $size, 1MB, $false, $true, $mode[1], $Seconds)
            $result["$($mode[0]) read 4K"] = [RamdiskBench]::Run($file, $size, 4KB, $true, $false, $mode[1], $Seconds)
            $result["$($mode[0]) write 4K"] = [RamdiskBench]::Run($file, $size, 4KB, $true, $true, $mode[1], $Seconds)
        }
        $clock = [Diagnostics.Stopwatch]::StartNew()
        foreach ($i in 1..2000) { [IO.File]::WriteAllText("$work\$i.txt", "file $i") }
        $result['create files/s'] = 2000 / $clock.Elapsed.TotalSeconds
        $clock.Restart()
        foreach ($i in 1..2000) { [IO.File]::ReadAllText("$work\$i.txt") | Out-Null }
        $result['read files/s'] = 2000 / $clock.Elapsed.TotalSeconds
        foreach ($key in @($result.Keys)) { if ($key -ne 'Path') { $result[$key] = [math]::Round($result[$key]) } }
        [pscustomobject]$result | Format-List | Out-String | Write-Host
    }
    finally { Remove-Item $work -Recurse -Force }
}
