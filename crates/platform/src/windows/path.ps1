$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$action = $env:PV_PATH_ACTION
$directory = $env:PV_DIRECTORY.Replace('/', '\')
$key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $action -ne 'inspect')
try {
    $raw = $key.GetValue('Path', $null, 'DoNotExpandEnvironmentNames')
    $entries = if ($raw) { $raw.Split(';') }
    $index = -1
    $remaining = @()
    foreach ($entry in $entries) {
        if ($index -eq -1 -and $entry.Trim('"').Replace('/', '\').TrimEnd('\') -eq $directory) {
            $index = $remaining.Count
        } else { $remaining += $entry }
    }
    if ($action -eq 'inspect') { [Console]::WriteLine($index); exit 0 }
    if ($action -eq 'install') {
        if ($index -eq 0) { exit 0 }
        $remaining = @($directory) + $remaining
    } elseif ($action -eq 'remove') {
        if ($index -lt 0) { exit 0 }
    } else { throw 'Unknown user PATH operation.' }
    $kind = if ($null -eq $raw) { 'ExpandString' } else { $key.GetValueKind('Path') }
    if (!$remaining.Count) { $key.DeleteValue('Path') }
    else { $key.SetValue('Path', ($remaining -join ';'), $kind) }
    [Console]::WriteLine('changed')
} finally {
    $key.Dispose()
}
