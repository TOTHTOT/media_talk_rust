param(
    [string]$Name = 'media_talk_rust',
    [int]$ProcId = 0,
    [int]$Top = 40
)

# Per-thread breakdown: name (if the runtime set one), the module that owns
# the thread start address, and stack commit/reserve read from the TEB.
#
# Heap memory is process-wide; it has no thread owner. What a thread really
# "owns" is its stack + TLS + allocator cache. This script measures the stack.

Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public static class ThreadInfo
{
    [StructLayout(LayoutKind.Sequential)]
    public struct THREADENTRY32
    {
        public uint dwSize;
        public uint cntUsage;
        public uint th32ThreadID;
        public uint th32OwnerProcessID;
        public int tpBasePri;
        public int tpDeltaPri;
        public uint dwFlags;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct TBI
    {
        public int ExitStatus;
        public int Pad;
        public IntPtr TebBaseAddress;
        public IntPtr UniqueProcess;
        public IntPtr UniqueThread;
        public IntPtr AffinityMask;
        public int Priority;
        public int BasePriority;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern IntPtr CreateToolhelp32Snapshot(uint flags, uint pid);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool Thread32First(IntPtr h, ref THREADENTRY32 te);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool Thread32Next(IntPtr h, ref THREADENTRY32 te);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern IntPtr OpenThread(uint access, bool inherit, uint tid);
    [DllImport("kernel32.dll")]
    public static extern bool CloseHandle(IntPtr h);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool GetThreadDescription(IntPtr h, out IntPtr desc);
    [DllImport("kernel32.dll")]
    public static extern IntPtr LocalFree(IntPtr p);
    [DllImport("ntdll.dll")]
    public static extern int NtQueryInformationThread(IntPtr h, int cls, ref TBI info, int len, out int ret);
    [DllImport("ntdll.dll")]
    public static extern int NtQueryInformationThread(IntPtr h, int cls, ref IntPtr info, int len, out int ret);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool ReadProcessMemory(IntPtr h, IntPtr addr, byte[] buf, int size, out int read);

    static ulong ReadU64(IntPtr proc, IntPtr addr)
    {
        byte[] buf = new byte[8];
        int got;
        if (!ReadProcessMemory(proc, addr, buf, 8, out got)) return 0;
        return BitConverter.ToUInt64(buf, 0);
    }

    public static string[] Snapshot(uint pid, IntPtr proc)
    {
        var lines = new List<string>();
        IntPtr snap = CreateToolhelp32Snapshot(0x00000004, pid);
        if (snap == new IntPtr(-1)) return lines.ToArray();

        var te = new THREADENTRY32();
        te.dwSize = (uint)Marshal.SizeOf(typeof(THREADENTRY32));
        bool ok = Thread32First(snap, ref te);
        while (ok)
        {
            if (te.th32OwnerProcessID == pid)
            {
                IntPtr h = OpenThread(0x0040 | 0x0800, false, te.th32ThreadID);
                if (h != IntPtr.Zero)
                {
                    string name = "";
                    IntPtr pdesc;
                    if (GetThreadDescription(h, out pdesc) && pdesc != IntPtr.Zero)
                    {
                        name = Marshal.PtrToStringUni(pdesc);
                        LocalFree(pdesc);
                    }

                    var tbi = new TBI();
                    int ret;
                    ulong stackBase = 0, stackLimit = 0, dealloc = 0;
                    if (NtQueryInformationThread(h, 0, ref tbi, Marshal.SizeOf(typeof(TBI)), out ret) == 0)
                    {
                        stackBase = ReadU64(proc, new IntPtr(tbi.TebBaseAddress.ToInt64() + 0x08));
                        stackLimit = ReadU64(proc, new IntPtr(tbi.TebBaseAddress.ToInt64() + 0x10));
                        dealloc = ReadU64(proc, new IntPtr(tbi.TebBaseAddress.ToInt64() + 0x1478));
                    }

                    // ThreadQuerySetWin32StartAddress = 9, writes a single PVOID
                    IntPtr start = IntPtr.Zero;
                    NtQueryInformationThread(h, 9, ref start, IntPtr.Size, out ret);

                    long commit = (long)stackBase - (long)stackLimit;
                    long reserve = (long)stackBase - (long)dealloc;
                    if (commit < 0) commit = 0;
                    if (reserve < 0) reserve = 0;

                    lines.Add(te.th32ThreadID + "\t" + name.Replace("\t", " ") + "\t" +
                              start.ToInt64() + "\t" + commit + "\t" + reserve);
                    CloseHandle(h);
                }
            }
            ok = Thread32Next(snap, ref te);
        }
        CloseHandle(snap);
        return lines.ToArray();
    }
}
"@

$p = if ($ProcId -gt 0) { Get-Process -Id $ProcId -ErrorAction Stop }
     else { Get-Process -Name $Name -ErrorAction Stop | Select-Object -First 1 }

"process: $($p.ProcessName) (pid $($p.Id))  threads=$($p.Threads.Count)"

$mods = @()
foreach ($m in $p.Modules) {
    $mods += [pscustomobject]@{
        name = $m.ModuleName
        base = $m.BaseAddress.ToInt64()
        end  = $m.BaseAddress.ToInt64() + $m.ModuleMemorySize
    }
}

$rows = @()
foreach ($line in [ThreadInfo]::Snapshot([uint32]$p.Id, $p.Handle)) {
    $f = $line.Split("`t")
    $start = [int64]$f[2]
    $owner = '?'
    foreach ($m in $mods) {
        if ($start -ge $m.base -and $start -lt $m.end) { $owner = $m.name; break }
    }
    $rows += [pscustomobject]@{
        tid        = [int]$f[0]
        name       = $f[1]
        start_in   = $owner
        stack_kb   = [math]::Round([int64]$f[3] / 1KB, 1)
        reserve_kb = [math]::Round([int64]$f[4] / 1KB, 0)
    }
}

"thread stack total: $([math]::Round((($rows | Measure-Object stack_kb -Sum).Sum)/1KB,2)) MB committed, $([math]::Round((($rows | Measure-Object reserve_kb -Sum).Sum)/1KB,1)) MB reserved"
""
$rows | Sort-Object stack_kb -Descending | Select-Object -First $Top tid, name, start_in, stack_kb, reserve_kb | Format-Table -AutoSize
