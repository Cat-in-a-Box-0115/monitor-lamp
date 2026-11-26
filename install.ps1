<#
  Installs the built app to %LOCALAPPDATA%\Programs\Detent and adds a Start Menu
  shortcut. The app registers itself to start with Windows (Settings -> Starting up).
  Also removes Monitor Lamp (Detent's earlier name): its exe, shortcut and Run key.
  Its settings are copied to %APPDATA%\Detent by the app on first start and left in place.

  Usage:  powershell -ExecutionPolicy Bypass -File install.ps1 [-Uninstall]
#>
param([switch]$Uninstall)
$ErrorActionPreference = 'Stop'

# Wherever cargo builds to (target\, or a target-dir set in .cargo/config.toml)
Push-Location $PSScriptRoot
try { $target = (cargo metadata --format-version 1 --no-deps | ConvertFrom-Json).target_directory }
finally { Pop-Location }
$src = Join-Path $target 'release\detent.exe'
$dest = Join-Path $env:LOCALAPPDATA 'Programs\Detent'
$exe = Join-Path $dest 'Detent.exe'
$rollbackDir = Join-Path $dest 'target'
$rollbackExe = Join-Path $rollbackDir 'Detent.exe'
$programs = [Environment]::GetFolderPath('Programs')
$shortcut = Join-Path $programs 'Detent.lnk'
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'

# Monitor Lamp, the earlier name: removed only once Detent is in place
function Remove-MonitorLamp {
    Remove-Item (Join-Path $env:LOCALAPPDATA 'Programs\Monitor Lamp') -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item (Join-Path $programs 'Monitor Lamp.lnk') -Force -ErrorAction SilentlyContinue
    Remove-ItemProperty $runKey 'Monitor Lamp' -ErrorAction SilentlyContinue
}

function Wait-RestartWindow($process) {
    # The previous app starts in the foreground and synchronizes autostart before showing its window.
    $elapsed = [Diagnostics.Stopwatch]::StartNew()
    while ($elapsed.ElapsedMilliseconds -lt 15000) {
        $process.Refresh()
        if ($process.HasExited) { throw "Previous app exited during startup (exit code $($process.ExitCode))" }
        if ($process.MainWindowHandle -ne [IntPtr]::Zero) { return }
        Start-Sleep -Milliseconds 100
    }
    throw 'Previous app did not show its window during rollback'
}

if ($Uninstall) {
    Get-Process 'Detent', 'detent', 'Monitor Lamp', 'monitor-lamp' -ErrorAction SilentlyContinue | Stop-Process -Force
    Start-Sleep -Milliseconds 500
    Remove-MonitorLamp
    Remove-Item $dest -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item $shortcut -Force -ErrorAction SilentlyContinue
    Remove-ItemProperty $runKey 'Detent' -ErrorAction SilentlyContinue
    "Uninstalled. Settings remain in $env:APPDATA\Detent"
    return
}

# Check the build before touching anything that works today
if (-not (Test-Path $src)) { throw "Build first: cargo build --release (nothing was changed)" }

New-Item -ItemType Directory -Force $dest | Out-Null
$id = [Guid]::NewGuid().ToString('N')
$staged = Join-Path $dest "Detent-$id.stage"
$backup = Join-Path $dest "Detent-$id.backup"
$shortcutBackup = Join-Path $dest "Detent-$id.lnk.backup"
$installed = $false
$registrationTouched = $false
$keepShortcutBackup = $false
$run = $null
$runCaptured = $false
$rawValue = [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames
$previousProcess = $null
$previousPath = $null
$started = $null

try {
    $hash = (Get-FileHash -LiteralPath $src -Algorithm SHA256).Hash
    Copy-Item -LiteralPath $src -Destination $staged
    if ((Get-Item -LiteralPath $staged).Length -eq 0 -or
        (Get-FileHash -LiteralPath $staged -Algorithm SHA256).Hash -ne $hash) {
        throw "Staged Detent executable failed verification"
    }

    $hadShortcut = Test-Path -LiteralPath $shortcut
    if ($hadShortcut) { [IO.File]::Copy($shortcut, $shortcutBackup) }
    $run = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey(
        'Software\Microsoft\Windows\CurrentVersion\Run', $true)
    if ($null -eq $run) { throw "Couldn't open the Windows Run key" }
    $hadRun = $run.GetValueNames() -contains 'Detent'
    if ($hadRun) {
        $previousRun = $run.GetValue('Detent', $null, $rawValue)
        if ($null -eq $previousRun) { throw "Couldn't capture the Detent Run value" }
        $previousRunKind = $run.GetValueKind('Detent')
    }
    $runCaptured = $true

    $running = @(Get-Process 'Detent', 'Monitor Lamp', 'monitor-lamp' -ErrorAction SilentlyContinue)
    $previousProcess = $running | Select-Object -First 1
    if ($null -ne $previousProcess) { $previousPath = $previousProcess.Path }
    $running | Stop-Process -Force
    foreach ($process in $running) {
        if (-not $process.WaitForExit(5000)) { throw "Detent did not exit" }
    }

    if (Test-Path -LiteralPath $exe) {
        [IO.File]::Replace($staged, $exe, $backup)
    } else {
        [IO.File]::Move($staged, $exe)
    }
    $installed = $true
    if ((Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash -ne $hash) {
        throw "Installed Detent executable failed verification"
    }

    $registrationTouched = $true
    $lnk = (New-Object -ComObject WScript.Shell).CreateShortcut($shortcut)
    $lnk.TargetPath = $exe
    $lnk.WorkingDirectory = $dest
    $lnk.Description = 'Desk lamp and knob companion'
    $lnk.Save()

    # The app keeps this in sync with its setting afterwards.
    $run.SetValue('Detent', "`"$exe`" --hidden", [Microsoft.Win32.RegistryValueKind]::String)
    $started = Start-Process $exe -PassThru
    if ($started.WaitForExit(1000)) {
        throw "Detent exited during startup (exit code $($started.ExitCode))"
    }
} catch {
    $executableRestored = $false
    try {
        if ($null -ne $started -and -not $started.HasExited) {
            $started | Stop-Process -Force
            if (-not $started.WaitForExit(5000)) { throw "Detent did not exit during rollback" }
        }
        if (Test-Path -LiteralPath $backup) {
            if (Test-Path -LiteralPath $exe) {
                [IO.File]::Replace($backup, $exe, [NullString]::Value)
            } else {
                [IO.File]::Move($backup, $exe)
            }
        } elseif ($installed) {
            Remove-Item -LiteralPath $exe -Force
        }
        $executableRestored = $true
    } catch {
        Write-Warning "Couldn't roll back the executable. The previous executable is at $backup if present. $_"
    }
    if ($registrationTouched) {
        try {
            if ($hadShortcut) {
                [IO.File]::Copy($shortcutBackup, $shortcut, $true)
            } else {
                [IO.File]::Delete($shortcut)
            }
        } catch {
            $keepShortcutBackup = $hadShortcut
            Write-Warning "Couldn't roll back the Start Menu shortcut. Its backup is at $shortcutBackup if present. $_"
        }
    }
    $restartAttempted = $false
    if ($executableRestored -and $null -ne $previousProcess -and $previousProcess.HasExited -and $previousPath) {
        $restartAttempted = $true
        $restarted = $null
        try {
            $restartPath = $previousPath
            if ([IO.Path]::GetFileName($previousPath) -ieq 'Detent.exe' -and
                -not $previousPath.Contains('\target\')) {
                # Older Detent builds skip Run registration when launched from a build path.
                # Use that behavior for the whole rollback session, including delayed profile recovery.
                New-Item -ItemType Directory -Force $rollbackDir | Out-Null
                [IO.File]::Delete($rollbackExe)
                New-Item -ItemType HardLink -Path $rollbackExe -Target $previousPath | Out-Null
                $restartPath = $rollbackExe
            }
            $restarted = Start-Process $restartPath -PassThru
            Wait-RestartWindow $restarted
        } catch {
            Write-Warning "Couldn't restart $previousPath. $_"
            if ($null -ne $restarted -and -not $restarted.HasExited) {
                try {
                    # Prevent a late startup write after the Run value is restored.
                    $restarted | Stop-Process -Force
                    if (-not $restarted.WaitForExit(5000)) { throw 'Previous app did not exit' }
                } catch {
                    Write-Warning "Couldn't stop the incomplete restart. It may still change the Run value. $_"
                }
            }
        }
    }
    if ($runCaptured -and ($registrationTouched -or $restartAttempted)) {
        try {
            if ($hadRun) {
                $run.SetValue('Detent', $previousRun, $previousRunKind)
                $restored = $run.GetValue('Detent', $null, $rawValue)
                if ($run.GetValueKind('Detent') -ne $previousRunKind -or
                    -not [Collections.StructuralComparisons]::StructuralEqualityComparer.Equals($previousRun, $restored)) {
                    throw 'Restored Detent Run value does not match its snapshot'
                }
            } else {
                $run.DeleteValue('Detent', $false)
                if ($run.GetValueNames() -contains 'Detent') { throw 'Detent Run value still exists' }
            }
        } catch {
            Write-Warning "Couldn't roll back the Detent Run value. $_"
        }
    }
    throw
} finally {
    if ($null -ne $run) { $run.Dispose() }
    Remove-Item -LiteralPath $staged -Force -ErrorAction SilentlyContinue
    if (-not $keepShortcutBackup) {
        Remove-Item -LiteralPath $shortcutBackup -Force -ErrorAction SilentlyContinue
    }
}

Remove-Item -LiteralPath $backup -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath $rollbackExe -Force -ErrorAction SilentlyContinue
Remove-MonitorLamp
"Installed to $dest and started. Start Menu: Detent"
