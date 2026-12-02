param(
    [string]$Name = 'media_talk_rust',
    [int]$Seconds = 300,
    [int]$IntervalSec = 2,
    [string]$Out = 'temp/mem_watch.csv'
)

# Sample process memory over time.
#   ws_priv_mb = private working set  (Task Manager "Memory" column)
#   commit_mb  = PrivateMemorySize64  (commit charge; includes trimmed pages)
#   ws_mb      = total working set    (includes shared DLL code pages)
#
# Use it to tell a real decommit (commit drops too) from a working-set trim
# (only ws drops).

$deadline = (Get-Date).AddSeconds($Seconds)
$first = $null
$last = $null
$minCommit = [double]::MaxValue
$maxCommit = 0.0

"time,pid,ws_priv_mb,commit_mb,ws_mb,threads,handles" | Set-Content -Encoding UTF8 $Out

while ((Get-Date) -lt $deadline) {
    $p = Get-Process -Name $Name -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $p) { "process '$Name' exited"; break }

    $wsPriv = $null
    try {
        $c = Get-CimInstance Win32_PerfFormattedData_PerfProc_Process -Filter "Name='$Name'" -ErrorAction Stop
        if ($c) { $wsPriv = [math]::Round($c.WorkingSetPrivate / 1MB, 1) }
    } catch { }

    $row = [pscustomobject]@{
        time     = (Get-Date).ToString('HH:mm:ss')
        pid      = $p.Id
        ws_priv  = $wsPriv
        commit   = [math]::Round($p.PrivateMemorySize64 / 1MB, 1)
        ws       = [math]::Round($p.WorkingSet64 / 1MB, 1)
        threads  = $p.Threads.Count
        handles  = $p.HandleCount
    }
    if ($null -eq $first) { $first = $row }
    $last = $row
    $minCommit = [math]::Min($minCommit, $row.commit)
    $maxCommit = [math]::Max($maxCommit, $row.commit)

    "$($row.time),$($row.pid),$($row.ws_priv),$($row.commit),$($row.ws),$($row.threads),$($row.handles)" |
        Add-Content -Encoding UTF8 $Out
    Start-Sleep -Seconds $IntervalSec
}

if ($last) {
    ""
    "csv           : $Out"
    "first         : ws_priv=$($first.ws_priv) commit=$($first.commit) threads=$($first.threads) handles=$($first.handles)"
    "last          : ws_priv=$($last.ws_priv) commit=$($last.commit) threads=$($last.threads) handles=$($last.handles)"
    "commit range  : $([math]::Round($minCommit,1)) .. $([math]::Round($maxCommit,1)) MB"
    if ($last.ws_priv -and $first.ws_priv) {
        "ws_priv delta : $([math]::Round($last.ws_priv - $first.ws_priv,1)) MB"
    }
    "commit delta  : $([math]::Round($last.commit - $first.commit,1)) MB"
}
