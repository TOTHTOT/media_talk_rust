param(
    [string]$Name = 'media_talk_rust',
    [int]$ProcId = 0,
    [int]$Top = 40,
    [string]$Csv = ''
)

# Per-module resident memory (working set) for a live process.
#
# EnumProcessModulesEx -> module base + image size.
# QueryWorkingSetEx    -> per-page Valid bit, so we can count resident pages.
#
# NOTE: DLL code pages are shared. "resident" here means "part of this
# process working set that belongs to this module", not private memory.
# Use it to answer "which DLLs are actually paged in", not "who owns 113MB".

Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

public static class MemMod
{
    // Win11 GetModuleInformation wants cb=24 on x64; 16 returns
    // ERROR_INSUFFICIENT_BUFFER (122).
    [StructLayout(LayoutKind.Sequential)]
    public struct MODULEINFO
    {
        public IntPtr lpBaseOfDll;
        public uint SizeOfImage;
        public uint EntryPoint;
        public uint Reserved;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct WSEX
    {
        public IntPtr VirtualAddress;
        public UIntPtr VirtualAttributes;
    }

    [DllImport("psapi.dll", SetLastError = true)]
    public static extern bool EnumProcessModulesEx(IntPtr hProcess, IntPtr[] lphModule,
        int cb, out int lpcbNeeded, int dwFilterFlag);

    [DllImport("psapi.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern uint GetModuleFileNameEx(IntPtr hProcess, IntPtr hModule,
        StringBuilder lpFilename, int nSize);

    [DllImport("psapi.dll", SetLastError = true)]
    public static extern bool GetModuleInformation(IntPtr hProcess, IntPtr hModule,
        out MODULEINFO lpmodinfo, int cb);

    [DllImport("psapi.dll", SetLastError = true)]
    public static extern bool QueryWorkingSetEx(IntPtr hProcess,
        [In, Out] WSEX[] pv, int cb);

    public static string[] Snapshot(IntPtr hProcess)
    {
        var lines = new List<string>();
        IntPtr[] mods = new IntPtr[4096];
        int needed;
        if (!EnumProcessModulesEx(hProcess, mods, mods.Length * IntPtr.Size, out needed, 0x03))
            throw new Win32Exception(Marshal.GetLastWin32Error());
        int count = needed / IntPtr.Size;

        long totalImage = 0;
        long totalResident = 0;

        for (int i = 0; i < count; i++)
        {
            MODULEINFO mi;
            int miSize = Marshal.SizeOf(typeof(MODULEINFO));
            if (!GetModuleInformation(hProcess, mods[i], out mi, miSize))
                continue;

            var sb = new StringBuilder(1024);
            GetModuleFileNameEx(hProcess, mods[i], sb, sb.Capacity);

            long size = mi.SizeOfImage;
            long resident = 0;
            long pages = (size + 4095) / 4096;
            const int CHUNK = 4096;
            for (long p = 0; p < pages; p += CHUNK)
            {
                int n = (int)Math.Min(CHUNK, pages - p);
                var arr = new WSEX[n];
                for (int k = 0; k < n; k++)
                    arr[k].VirtualAddress = new IntPtr(mi.lpBaseOfDll.ToInt64() + (p + k) * 4096);
                if (!QueryWorkingSetEx(hProcess, arr, n * Marshal.SizeOf(typeof(WSEX))))
                    continue;
                for (int k = 0; k < n; k++)
                {
                    if ((arr[k].VirtualAttributes.ToUInt64() & 1UL) != 0)
                        resident += 4096;
                }
            }

            totalImage += size;
            totalResident += resident;
            lines.Add(sb.ToString() + "\t" + size.ToString() + "\t" + resident.ToString());
        }

        lines.Add("__TOTAL__\t" + totalImage.ToString() + "\t" + totalResident.ToString());
        return lines.ToArray();
    }
}
"@

$p = if ($ProcId -gt 0) { Get-Process -Id $ProcId -ErrorAction Stop }
     else { Get-Process -Name $Name -ErrorAction Stop | Select-Object -First 1 }

"process : $($p.ProcessName) (pid $($p.Id))"
"ws      : $([math]::Round($p.WorkingSet64 / 1MB, 1)) MB   (private + shared)"
"private : $([math]::Round($p.PrivateMemorySize64 / 1MB, 1)) MB   (commit charge)"
"virtual : $([math]::Round($p.VirtualMemorySize64 / 1MB, 1)) MB"
"threads : $($p.Threads.Count)   handles: $($p.HandleCount)"
""

$raw = [MemMod]::Snapshot($p.Handle)
$rows = @()
$totalImage = 0L
$totalResident = 0L
foreach ($line in $raw) {
    $parts = $line.Split("`t")
    if ($parts[0] -eq '__TOTAL__') {
        $totalImage = [int64]$parts[1]
        $totalResident = [int64]$parts[2]
        continue
    }
    $rows += [pscustomobject]@{
        module      = [System.IO.Path]::GetFileName($parts[0])
        path        = $parts[0]
        image_mb    = [math]::Round([int64]$parts[1] / 1MB, 2)
        resident_mb = [math]::Round([int64]$parts[2] / 1MB, 2)
    }
}

$wsMb = $p.WorkingSet64 / 1MB
"modules: $($rows.Count)   image mapped: $([math]::Round($totalImage/1MB,1)) MB   image resident: $([math]::Round($totalResident/1MB,1)) MB"
"ws - image resident = $([math]::Round($wsMb - $totalResident/1MB,1)) MB  (heap + private data + stacks + driver)"
""
$rows | Sort-Object resident_mb -Descending | Select-Object -First $Top module, image_mb, resident_mb | Format-Table -AutoSize

if ($Csv) {
    $rows | Sort-Object resident_mb -Descending | Export-Csv -Encoding UTF8 -NoTypeInformation $Csv
    "csv: $Csv"
}
