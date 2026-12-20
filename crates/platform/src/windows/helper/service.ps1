$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$env:PSModulePath = [IO.Path]::Combine($PSHOME, 'Modules')
$directory = [IO.Path]::Combine([Environment]::GetFolderPath('ProgramFiles'), 'PV Helper')
$binary = [IO.Path]::Combine($directory, 'pv-helper.exe')
$name = 'PVHelper'
$label = 'PV DNS and certificate helper'
$owner = $env:PV_SERVICE_OWNER
if ($payload) {
    $change = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($payload)) | ConvertFrom-Json
    $owner = $change.owner
}
if ($owner -notmatch '^S-1-([0-9]+-)+[0-9]+$') { throw 'Invalid account SID.' }
$command = '"' + $binary + '" ' + $owner

function Get-Registration {
    $service = Get-CimInstance Win32_Service -Filter "Name='PVHelper'"
    if ($service -and ($service.PathName -ne $command -or $service.DisplayName -ne $label -or
        $service.StartName -ne 'LocalSystem')) { return 'foreign' }
    if ([IO.Directory]::Exists($directory)) {
        if (([IO.File]::GetAttributes($directory) -band [IO.FileAttributes]::ReparsePoint) -or
            !$service) { return 'foreign' }
    }
    if ($service) { return 'owned' }
    return 'missing'
}

# Inspection runs as the installing user. Repeat it under the machine-wide
# installation lock after UAC, since the state may have changed during approval.
if (!$payload) {
    [Console]::WriteLine((Get-Registration))
    exit 0
}
$lock = [IO.File]::Open("$directory.installing", 'OpenOrCreate', 'ReadWrite', 'None')
try {
    $state = Get-Registration
    if ($state -eq 'foreign') { throw 'Unrecognized PV helper service or installation directory.' }
    $existing = $state -eq 'owned'
    $sc = [IO.Path]::Combine([Environment]::SystemDirectory, 'sc.exe')
    $staged = [IO.Path]::Combine($directory, 'pv-helper.staged')
    $backup = [IO.Path]::Combine($directory, 'pv-helper.previous')
    if ($existing -and [IO.Directory]::Exists($directory)) {
        if (![IO.File]::Exists($binary) -and [IO.File]::Exists($backup)) {
            [IO.File]::Move($backup, $binary)
        }
        [IO.File]::Delete($staged)
    }
    if ($change.remove -eq $true) {
        if ($existing) {
            if ([IO.Directory]::Exists($directory)) {
                foreach ($entry in [IO.Directory]::GetFileSystemEntries($directory)) {
                    if ($entry -ne $binary -and $entry -ne $backup) { throw 'Unrecognized file in PV helper directory.' }
                }
                [IO.File]::Delete($backup)
            }
            Stop-Service -Name $name -ErrorAction Stop
            & $sc delete $name
            if ($LASTEXITCODE) { throw 'Could not remove PV helper service.' }
            [IO.File]::Delete($binary)
            if ([IO.Directory]::Exists($directory)) { [IO.Directory]::Delete($directory, $false) }
        }
        exit 0
    }

    $created = ![IO.Directory]::Exists($directory)
    if ($created) { [void][IO.Directory]::CreateDirectory($directory) }
    $registered = $false
    $replaced = $false
    try {
        # Create fresh bytes under Program Files. Never carry the source's
        # permissions or a link from the user-writable release into the service.
        # The approving administrator might be able to read more than the
        # caller. Keep even an unverified copy inaccessible to ordinary users.
        $acl = [Security.AccessControl.FileSecurity]::new()
        $acl.SetSecurityDescriptorSddlForm('D:P(A;;FA;;;SY)(A;;FA;;;BA)')
        $destination = [IO.FileStream]::new($staged, 'CreateNew', [Security.AccessControl.FileSystemRights]::Write,
            [IO.FileShare]::None, 4096, [IO.FileOptions]::None, $acl)
        try {
            $source = [IO.Pipes.NamedPipeClientStream]::new('.', $channel, 'In', 'None', 'Anonymous')
            try {
                $source.Connect(10000)
                $source.CopyTo($destination)
            } finally { $source.Dispose() }
        } finally { $destination.Dispose() }
        if ((Get-FileHash -LiteralPath $staged -Algorithm SHA256).Hash -ne $change.sha256) {
            throw 'PV helper checksum mismatch.'
        }
        if ($existing) {
            Set-Service -Name $name -StartupType Automatic
            Stop-Service -Name $name
            [IO.File]::Delete($backup)
        }
        if ([IO.File]::Exists($binary)) {
            [IO.File]::Replace($staged, $binary, $backup)
        } else {
            [IO.File]::Move($staged, $binary)
        }
        $replaced = $true
        if (!$existing) {
            New-Service -Name $name -DisplayName $label -BinaryPathName $command -StartupType Automatic | Out-Null
            $registered = $true
        }
        & $sc failure $name reset= 86400 actions= restart/5000/restart/30000/restart/60000
        if ($LASTEXITCODE) { throw 'Could not register PV service recovery.' }
        Start-Service -Name $name
    } catch {
        if ($registered) { & $sc delete $name }
        if ($replaced -and [IO.File]::Exists($backup)) {
            [IO.File]::Replace($backup, $binary, [NullString]::Value)
        } elseif ($replaced) {
            [IO.File]::Delete($binary)
        }
        if ($existing -and [IO.File]::Exists($binary)) { Start-Service -Name $name }
        throw
    } finally {
        [IO.File]::Delete($staged)
        if ($created -and ![IO.File]::Exists($binary)) { [IO.Directory]::Delete($directory, $false) }
    }
    [IO.File]::Delete($backup)
} finally {
    $lock.Dispose()
    [IO.File]::Delete("$directory.installing")
}
