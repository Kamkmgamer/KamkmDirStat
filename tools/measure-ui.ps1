# By default, exercise Rune's CPU frame loop with fixture data after the first
# frame. Use -Live for compositor presentation timing in a separate window.
[CmdletBinding()]
param(
    [switch]$SkipBuild,
    [switch]$Live,
    [string]$Executable,
    [ValidateSet(60,120)][int]$Fps = 60,
    [ValidatePattern('^\d+x\d+$')][string]$Size = '1320x850',
    [ValidateRange(0.5, 3.0)][double]$Scale = 1,
    [ValidateRange(-1, 1000)][int]$MaxOverBudget = -1,
    [ValidateSet('settings','explorer','activity','activity-fast','history')]
    [string[]]$Scenes = @('settings','explorer','activity','activity-fast','history')
)

$ErrorActionPreference = 'Stop'
$root = Join-Path $PSScriptRoot '..\rune-app'
if (!$SkipBuild) {
    & cargo build --release --locked --manifest-path (Join-Path $root Cargo.toml) --features 'profile-instance,rune/tooling'
    if ($LASTEXITCODE) { throw 'Release build failed.' }
}
if (!$Executable) { $Executable = Join-Path $root 'target\release\kamkmdirstat.exe' }
$Executable = (Resolve-Path -LiteralPath $Executable).Path
$runId = [guid]::NewGuid().ToString('N').Substring(0,8)
$out = (New-Item -ItemType Directory -Path (Join-Path $root "target\frame-test-$PID-$runId")).FullName
$actions = @{
    settings = @('profile-Power saver','profile-Performance','profile-Custom','profile-Balanced',
        'settings-Explorer','settings-Updates','settings-Appearance','settings-General')
    # Cross the List/Grid threshold both ways, then use the layout buttons.
    explorer = @('browse-zoom-in','browse-zoom-out','browse-view-Grid','browse-view-List','browse-zoom-reset')
    'activity-fast' = @('chart-pause','chart-pause')
    history = @('hm-Network','hm-Memory','hm-CPU')
}
$envNames = @('APPDATA','LOCALAPPDATA','KAMKM_INSTANCE_SUFFIX','RUNE_LOGIN_ITEM','KAMKM_MODE','KAMKM_FRAME_TIMINGS','RUNE_CPU_FIRST')
$prev = @{}
foreach ($name in $envNames) { $prev[$name] = [Environment]::GetEnvironmentVariable($name) }
try {
    $env:APPDATA = $out
    $env:LOCALAPPDATA = $out
    $env:KAMKM_INSTANCE_SUFFIX = ".frame-test-$PID"
    $env:RUNE_LOGIN_ITEM = 'memory'
    $env:KAMKM_MODE = 'dark'
    if ($Live) {
        # Replay wheel input against a deterministic long list on the actual desktop.
        $env:KAMKM_FRAME_TIMINGS = '1'
        $env:RUNE_CPU_FIRST = 'off'
        $dir = (New-Item -ItemType Directory -Path (Join-Path $out 'fixture')).FullName
        1..600 | ForEach-Object {
            [IO.File]::WriteAllBytes((Join-Path $dir ('item-{0:D4}.txt' -f $_)), [byte[]]@())
        }
        $settingsDir = (New-Item -ItemType Directory -Path (Join-Path $out 'KamkmDirStat')).FullName
        $utf8 = [Text.UTF8Encoding]::new($false)
        [IO.File]::WriteAllText((Join-Path $settingsDir 'settings.json'), '{"close_to_tray":false}', $utf8)
        $dims = $Size -split 'x'
        $wheelX = [int]([math]::Round([int]$dims[0] * 0.42))
        $wheelY = [int]([math]::Round([int]$dims[1] * 0.45))
        $session = @{
            tab='Explorer'; processes=''; search=''; local_folder=''; updated=$false
            folders=@{
                tabs=@{items=@(@{path=$dir;back=@();forward=@()});active=0}
                filter='';sort='Name';descending=$false
            }
        }
        $inputFile = Join-Path $out 'folders.json'
        [IO.File]::WriteAllText($inputFile, ($session | ConvertTo-Json -Depth 8 -Compress), $utf8)
        # Leave time for the delayed hover animation after the warmup gesture.
        # Otherwise its last frames and the idle gap get counted as scrolling.
        $scrollStart = 2.5
        $rate = [double]$Fps
        $warmupSteps = [int]([math]::Round(0.25 * $rate))
        $scrollSteps = [int]([math]::Round(3.0 * $rate))
        $events = @(0..($warmupSteps - 1) | ForEach-Object {
            @{t=(0.6 + $_/$rate); type='wheel'; x=$wheelX; y=$wheelY; dy=-12}
        }) + @(0..($scrollSteps - 1) | ForEach-Object {
            @{t=($scrollStart + $_/$rate); type='wheel'; x=$wheelX; y=$wheelY; dy=-12}
        })
        $events += @{t=($scrollStart + 3.8);key='btn-appearance'}
        $events | ConvertTo-Json -Compress | Set-Content -Encoding ascii -LiteralPath (Join-Path $out 'scroll.json')
        $timings = Join-Path $out 'frames.log'
        $output = Join-Path $out 'replay.log'
        $replay = Start-Process -FilePath $Executable -PassThru -WorkingDirectory $out `
            -ArgumentList @('--window-script','scroll.json','--size',$Size,'--scale',$Scale.ToString([cultureinfo]::InvariantCulture),'--','--kamkm-resume') `
            -RedirectStandardInput $inputFile -RedirectStandardOutput $output -RedirectStandardError $timings
        try {
            # Keep the temporary benchmark window unobscured so Win32 occlusion does not throttle presentation.
            if (!('KamkmLiveBench.Win' -as [type])) {
                Add-Type -Namespace KamkmLiveBench -Name Win -MemberDefinition '
                [System.Runtime.InteropServices.DllImport("user32.dll")]
                public static extern bool SetWindowPos(System.IntPtr hWnd, System.IntPtr hWndInsertAfter, int X, int Y, int cx, int cy, uint uFlags);
                '
            }
            $raised = $false
            $deadline = [datetime]::UtcNow.AddSeconds(25)
            while (!$replay.HasExited -and [datetime]::UtcNow -lt $deadline) {
                if (!$raised) {
                    $replay.Refresh()
                    if ($replay.MainWindowHandle -ne [IntPtr]::Zero) {
                        [void][KamkmLiveBench.Win]::SetWindowPos($replay.MainWindowHandle, [IntPtr](-1), 0, 0, 0, 0, 0x0053)
                        $raised = $true
                    }
                }
                if (Select-String -Quiet -LiteralPath $output -Pattern 'rune-script-(done|error)') { break }
                Start-Sleep -Milliseconds 50
            }
            Start-Sleep -Milliseconds 300
        } finally {
            if (!$replay.HasExited) {
                [void]$replay.CloseMainWindow()
                if (!$replay.WaitForExit(3000)) {
                    Stop-Process -InputObject $replay
                    $replay.WaitForExit()
                }
            }
        }
        if (!(Select-String -Quiet -LiteralPath $output -Pattern 'rune-script-done')) {
            throw "Window replay failed. See $output and $timings"
        }
        # Idle intervals delimit the capture. A long stall also splits the
        # sequence, so demand at least 2.8 seconds of uninterrupted motion.
        $burst = @()
        $longest = @()
        $drawn = 0
        $dropped = 0
        foreach ($line in Get-Content -LiteralPath $timings) {
            if ($line -match '^frame \d+ cpu_ms ') { $drawn++ }
            if ($line -match '^frame \d+ dropped') { $dropped++ }
            if ($line -match 'present_gap_ms ([0-9.]+)') {
                $ms = [double]::Parse($Matches[1],[cultureinfo]::InvariantCulture)
                if ($ms -gt 400) {
                    if ($burst.Count -gt $longest.Count) { $longest = $burst }
                    $burst = @()
                } else { $burst += $ms }
            }
        }
        if ($burst.Count -gt $longest.Count) { $longest = $burst }
        Write-Output "Window reported $drawn submitted frames and $dropped dropped frames during the replay."
        $duration = ($longest | Measure-Object -Sum).Sum
        if ($duration -lt 2800) { throw "Insufficient presentation timestamps for continuous scrolling. See $timings" }
        $presented = 1000 * $longest.Count / $duration
        $limit = 1500.0 / $Fps
        $misses = @($longest | Where-Object { $_ -gt $limit }).Count
        Write-Output ('Explorer scrolling at {0:N2} presented FPS over {1:N2} seconds, {2} intervals over {3} ms' -f $presented,($duration/1000),$misses,$limit)
        Write-Output "Live frame log in $timings"
        if ($presented -lt ($Fps - 1.5) -or $misses -or $dropped -gt 0) { throw "Missed the $Fps Hz presentation target." }
        return
    }
    $failed = @()
    foreach ($scene in $Scenes) {
        $arguments = @('--scene',$scene,'--size',$Size,'--scale',$Scale.ToString([cultureinfo]::InvariantCulture),
            '--fps',"$Fps",'--at','2','--snap',"$scene.png")
        if ($actions.ContainsKey($scene)) {
            $events = @()
            $t = 0.15
            if ($scene -eq 'settings') {
                $events += @{t=0.05;type='drag';key='activity-slider';dx=320;dur=0.25}
                $events += @{t=0.39;type='drag';key='history-slider';dx=-320;dur=0.25}
                $t = 0.72
            }
            foreach ($key in $actions[$scene]) {
                $events += @{t=$t; key=$key}
                $t += if ($scene -eq 'settings') { 0.16 } else { 0.4 }
            }
            $events | ConvertTo-Json -Compress | Set-Content -Encoding ascii -LiteralPath (Join-Path $out "$scene.json")
            $arguments += '--script',"$scene.json"
        }
        $log = Join-Path $out "$scene.log"
        $process = Start-Process -WindowStyle Hidden -FilePath $Executable -ArgumentList $arguments -WorkingDirectory $out -PassThru -RedirectStandardError $log
        # Windows PowerShell needs to keep a process handle open to read the exit code.
        $null = $process.Handle
        if (!$process.WaitForExit(90000)) {
            if (!$process.HasExited) { Stop-Process -InputObject $process; $process.WaitForExit() }
            throw "Timed out running $scene. Check that the binary has rune/tooling enabled."
        }
        $process.WaitForExit()
        $report = Get-Content -Raw -LiteralPath $log
        if ($process.ExitCode -or !$report -or $report -notmatch 'over budget (\d+) of (\d+) frames after the first') {
            throw "No timing for $scene (exit code $($process.ExitCode)). See $log"
        }
        $over = [int]$Matches[1]
        $total = [int]$Matches[2]
        $budgetMs = 1000.0 / $Fps
        $allowedOver = if ($MaxOverBudget -ge 0) { $MaxOverBudget } else { [int][math]::Ceiling($total * 0.02) }
        $p99Exceeded = ($report -match 'p99\s+([0-9.]+)\s*ms') -and ([double]::Parse($Matches[1],[cultureinfo]::InvariantCulture) -gt $budgetMs)
        $scriptErr = $report -match '(?m)\b(unknown|not found)\b'
        if ($over -gt $allowedOver -or $p99Exceeded -or $total -lt (2 * $Fps) -or $scriptErr) { $failed += $scene }
        Write-Output $scene
        $report -split '\r?\n' | Where-Object { $_ -match 'frame cpu|frames/s|warning|unknown|not found' }
    }
    Write-Output "Snapshots and full timings in $out"
    if ($failed) { throw "Missed the $Fps FPS CPU frame budget in $($failed -join ', ')." }
} finally {
    foreach ($name in $envNames) { [Environment]::SetEnvironmentVariable($name, $prev[$name]) }
}
