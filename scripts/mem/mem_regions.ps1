param(
    [string]$Name = 'media_talk_rust',
    [int]$ProcId = 0,
    [int]$Top = 20
)

# Private working set breakdown WITHOUT VMMap.
#
# VirtualQueryEx walks the address space -> region type:
#   MEM_IMAGE   (0x1000000)  exe/dll
#   MEM_MAPPED  (0x40000)    file mapping / shared memory
#   MEM_PRIVATE (0x20000)    heap, VirtualAlloc, stacks, driver
#
# QueryWorkingSetEx gives per-page Valid + Shared bits, so we can count
# only *private resident* pages -- exactly what Task Manager's "memory"
# column shows.

Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Runtime.InteropServices;

public static class MemRegion
{
    [StructLayout(LayoutKind.Sequential)]
    public struct MBI
    {
        public IntPtr BaseAddress;
        public IntPtr AllocationBase;
        public uint AllocationProtect;
        public ushort PartitionId;
        public ushort Pad0;
        public IntPtr RegionSize;
        public uint State;
        public uint Protect;
        public uint Type;
        public uint Pad1;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct WSEX
    {
        public IntPtr VirtualAddress;
        public UIntPtr VirtualAttributes;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern UIntPtr VirtualQueryEx(IntPtr hProcess, IntPtr lpAddress,
        out MBI lpBuffer, UIntPtr dwLength);

    [DllImport("psapi.dll", SetLastError = true)]
    public static extern bool QueryWorkingSetEx(IntPtr hProcess,
        [In, Out] WSEX[] pv, int cb);

    public static long[] CountPages(IntPtr hProcess, long baseAddr, long size, out long shared)
    {
        long residentPrivate = 0;
        shared = 0;
        long pages = (size + 4095) / 4096;
        const int CHUNK = 4096;
        for (long p = 0; p < pages; p += CHUNK)
        {
            int n = (int)Math.Min(CHUNK, pages - p);
            var arr = new WSEX[n];
            for (int k = 0; k < n; k++)
                arr[k].VirtualAddress = new IntPtr(baseAddr + (p + k) * 4096);
            if (!QueryWorkingSetEx(hProcess, arr, n * Marshal.SizeOf(typeof(WSEX))))
                continue;
            for (int k = 0; k < n; k++)
            {
                ulong a = arr[k].VirtualAttributes.ToUInt64();
                if ((a & 1UL) == 0) continue;          // not resident
                if (((a >> 15) & 1UL) != 0) shared++;  // Shared bit
                else residentPrivate++;
            }
        }
        return new long[] { residentPrivate * 4096, shared * 4096 };
    }

    public static string[] Scan(IntPtr hProcess)
    {
        var lines = new List<string>();
        long addr = 0;
        int guard = 0;
        while (guard++ < 2000000)
        {
            MBI mbi;
            UIntPtr r = VirtualQueryEx(hProcess, new IntPtr(addr), out mbi,
                (UIntPtr)Marshal.SizeOf(typeof(MBI)));
            if (r == UIntPtr.Zero) break;

            long baseAddr = mbi.BaseAddress.ToInt64();
            long size = mbi.RegionSize.ToInt64();
            if (size <= 0) break;

            if (mbi.State == 0x1000) // MEM_COMMIT
            {
                long shared;
                long priv = CountPages(hProcess, baseAddr, size, out shared)[0];
                if (priv > 0)
                {
                    lines.Add(baseAddr.ToString() + "\t" + size.ToString() + "\t" +
                              mbi.Type.ToString() + "\t" + mbi.Protect.ToString() + "\t" +
                              priv.ToString());
                }
            }

            long next = baseAddr + size;
            if (next <= addr) break;
            addr = next;
        }
        return lines.ToArray();
    }
}
"@

$p = if ($ProcId -gt 0) { Get-Process -Id $ProcId -ErrorAction Stop }
     else { Get-Process -Name $Name -ErrorAction Stop | Select-Object -First 1 }

"process : $($p.ProcessName) (pid $($p.Id))"
"ws      : $([math]::Round($p.WorkingSet64 / 1MB, 1)) MB"
"private : $([math]::Round($p.PrivateMemorySize64 / 1MB, 1)) MB commit"
"threads : $($p.Threads.Count)   handles: $($p.HandleCount)"
""

$raw = [MemRegion]::Scan($p.Handle)
$types = @{ 0x1000000 = 'Image'; 0x40000 = 'Mapped'; 0x20000 = 'Private' }
$agg = @{}
$regions = @()

foreach ($line in $raw) {
    $f = $line.Split("`t")
    $type = [int]$f[2]
    $name = if ($types.ContainsKey($type)) { $types[$type] } else { "Type0x$($type.ToString('X'))" }
    $priv = [int64]$f[4]
    if (-not $agg.ContainsKey($name)) { $agg[$name] = 0L }
    $agg[$name] += $priv
    $regions += [pscustomobject]@{
        base_mb   = [math]::Round(([int64]$f[0]) / 1MB, 2)
        size_mb   = [math]::Round(([int64]$f[1]) / 1MB, 2)
        type      = $name
        protect   = ('0x{0:X}' -f [int]$f[3])
        priv_mb   = [math]::Round($priv / 1MB, 2)
    }
}

$sum = ($agg.Values | Measure-Object -Sum).Sum
"private resident total : $([math]::Round($sum / 1MB, 1)) MB  (this is the Task Manager number)"
""
$agg.GetEnumerator() | Sort-Object Value -Descending | ForEach-Object {
    [pscustomobject]@{
        category = $_.Key
        priv_resident_mb = [math]::Round($_.Value / 1MB, 1)
        pct = if ($sum -gt 0) { [math]::Round(100.0 * $_.Value / $sum, 1) } else { 0 }
    }
} | Format-Table -AutoSize

# Size buckets are stable across runs; base addresses are not.
# Compare these numbers between calls, not the region addresses.
$buckets = @(
    @{ name = '>=16MB';  lo = 16.0 },
    @{ name = '8-16MB';  lo = 8.0 },
    @{ name = '4-8MB';   lo = 4.0 },
    @{ name = '2-4MB';   lo = 2.0 },
    @{ name = '1-2MB';   lo = 1.0 },
    @{ name = '0.5-1MB'; lo = 0.5 },
    @{ name = '<0.5MB';  lo = 0.0 }
)
foreach ($b in $buckets) { $b.count = 0; $b.mb = 0.0 }
foreach ($r in $regions) {
    foreach ($b in $buckets) {
        if ($r.size_mb -ge $b.lo) {
            $b.count++
            $b.mb += $r.priv_mb
            break
        }
    }
}
"private resident by region size:"
$buckets | ForEach-Object {
    [pscustomobject]@{
        bucket = $_.name
        regions = $_.count
        priv_mb = [math]::Round($_.mb, 1)
    }
} | Format-Table -AutoSize

"top private-resident regions:"
$regions | Sort-Object priv_mb -Descending | Select-Object -First $Top | Format-Table -AutoSize
