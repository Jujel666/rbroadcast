# Logs CPU/GPU/memory of rbroadcast + dota2 every N seconds to CSV until Ctrl+C.
# Looks for slow degradation over a match: leaks (memory/handles), thermal/power
# throttling (GPU clocks/temp), CPU growth in rbroadcast.
param([int]$Interval = 5)

$ErrorActionPreference = 'SilentlyContinue'
$root = Split-Path -Parent $PSScriptRoot
$dir = Join-Path $root 'perflogs'
New-Item -ItemType Directory -Force $dir | Out-Null
$csv = Join-Path $dir ("perf_{0}.csv" -f (Get-Date -Format 'yyyyMMdd_HHmmss'))
$cores = [Environment]::ProcessorCount
$names = @('rbroadcast', 'dota2')
$prevCpu = @{}
$prevT = Get-Date
$nvsmi = (Get-Command nvidia-smi).Source
$prevSys = $null
Add-Type @'
using System.Runtime.InteropServices;
namespace PerfLog {
public static class Native {
    [DllImport("kernel32.dll")] public static extern bool GetSystemTimes(out long idle, out long kernel, out long user);
    [StructLayout(LayoutKind.Sequential)] public struct MEMSTAT {
        public uint len; public uint load; public ulong total; public ulong avail;
        public ulong totalPage; public ulong availPage; public ulong totalVirt; public ulong availVirt; public ulong availExt;
    }
    [DllImport("kernel32.dll")] public static extern bool GlobalMemoryStatusEx(ref MEMSTAT m);
}
}
'@

Write-Host "Logging to $csv  (every $Interval s, Ctrl+C to stop)"

while ($true) {
    $now = Get-Date
    $dt = ($now - $prevT).TotalSeconds
    $prevT = $now
    $row = [ordered]@{ time = $now.ToString('HH:mm:ss') }

    # --- system ---
    # English counter names for Processor/Memory don't exist on a localized Windows -> WinAPI.
    $idle = 0L; $kern = 0L; $user = 0L
    [void][PerfLog.Native]::GetSystemTimes([ref]$idle, [ref]$kern, [ref]$user)
    if ($prevSys) {
        $total = ($kern - $prevSys[1]) + ($user - $prevSys[2])
        $row.sys_cpu = if ($total -gt 0) { [math]::Round(100 * (1 - ($idle - $prevSys[0]) / $total), 1) } else { 0 }
    } else { $row.sys_cpu = 0 }
    $prevSys = @($idle, $kern, $user)
    $ms = New-Object PerfLog.Native+MEMSTAT
    $ms.len = [System.Runtime.InteropServices.Marshal]::SizeOf($ms)
    [void][PerfLog.Native]::GlobalMemoryStatusEx([ref]$ms)
    $row.avail_mb = [int]($ms.avail / 1MB)
    $c = Get-Counter -Counter @(
        '\GPU Engine(*engtype_3D)\Utilization Percentage',
        '\GPU Engine(*engtype_Compute*)\Utilization Percentage',
        '\GPU Process Memory(*)\Dedicated Usage'
    ) -MaxSamples 1
    $s = $c.CounterSamples
    $gpu3d = $s | Where-Object { $_.Path -like '*gpu engine*engtype_3d*' }
    $gpuCompute = $s | Where-Object { $_.Path -like '*gpu engine*engtype_compute*' }
    $gpuMem = $s | Where-Object { $_.Path -like '*gpu process memory*' }
    $row.gpu3d_total = [math]::Round(($gpu3d | Measure-Object CookedValue -Sum).Sum, 1)

    # --- per process ---
    foreach ($n in $names) {
        $p = Get-Process $n | Sort-Object WorkingSet64 -Descending | Select-Object -First 1
        if ($p) {
            $cpu = $p.TotalProcessorTime.TotalSeconds
            $key = "$n$($p.Id)"
            $cpuCores = if ($prevCpu.ContainsKey($key) -and $dt -gt 0) { ($cpu - $prevCpu[$key]) / $dt } else { 0 }
            $prevCpu[$key] = $cpu
            $pidTag = "pid_$($p.Id)_"
            $row["${n}_cpu_cores"] = [math]::Round($cpuCores, 2)
            $row["${n}_ws_mb"] = [int]($p.WorkingSet64 / 1MB)
            $row["${n}_priv_mb"] = [int]($p.PrivateMemorySize64 / 1MB)
            $row["${n}_handles"] = $p.HandleCount
            $row["${n}_threads"] = $p.Threads.Count
            $row["${n}_gpu3d"] = [math]::Round((($gpu3d | Where-Object { $_.InstanceName -like "$pidTag*" }) | Measure-Object CookedValue -Sum).Sum, 1)
            $row["${n}_gpucomp"] = [math]::Round((($gpuCompute | Where-Object { $_.InstanceName -like "$pidTag*" }) | Measure-Object CookedValue -Sum).Sum, 1)
            $row["${n}_vram_mb"] = [int]((($gpuMem | Where-Object { $_.InstanceName -like "$pidTag*" }) | Measure-Object CookedValue -Sum).Sum / 1MB)
        } else {
            foreach ($k in 'cpu_cores', 'ws_mb', 'priv_mb', 'handles', 'threads', 'gpu3d', 'gpucomp', 'vram_mb') { $row["${n}_$k"] = '' }
        }
    }

    # --- NVIDIA: clocks/temp/power/throttle ---
    if ($nvsmi) {
        $q = & $nvsmi --query-gpu=utilization.gpu,temperature.gpu,power.draw,clocks.gr,clocks.mem,memory.used,clocks_throttle_reasons.active --format=csv,noheader,nounits
        $f = ($q -split ',') | ForEach-Object { $_.Trim() }
        $row.nv_util = $f[0]; $row.nv_temp = $f[1]; $row.nv_power_w = $f[2]
        $row.nv_clk_gr = $f[3]; $row.nv_clk_mem = $f[4]; $row.nv_vram_mb = $f[5]; $row.nv_throttle = $f[6]
    }

    $obj = [pscustomobject]$row
    if (-not (Test-Path $csv)) { $obj | Export-Csv $csv -NoTypeInformation -Encoding UTF8 }
    else { $obj | Export-Csv $csv -NoTypeInformation -Encoding UTF8 -Append }
    Write-Host ("{0}  sys {1}%  rb {2} cores / {3} MB  dota {4} cores  gpu {5}%  {6}C {7}MHz" -f `
        $row.time, $row.sys_cpu, $row.rbroadcast_cpu_cores, $row.rbroadcast_priv_mb, $row.dota2_cpu_cores, $row.nv_util, $row.nv_temp, $row.nv_clk_gr)

    $spent = ((Get-Date) - $now).TotalSeconds
    if ($spent -lt $Interval) { Start-Sleep -Milliseconds ([int](($Interval - $spent) * 1000)) }
}
