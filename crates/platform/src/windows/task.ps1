$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$owner = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$name = "PV daemon $owner"
$marker = "Managed by PV for $owner"
$program = $env:PV_DAEMON_EXE.Replace('/', '\')
$operation = $env:PV_TASK_ACTION
$scheduler = New-Object -ComObject Schedule.Service
$scheduler.Connect()
$folder = $scheduler.GetFolder('\')
try { $task = $folder.GetTask($name) }
catch {
    if ($_.Exception.GetBaseException().HResult -ne -2147024894) { throw }
    $task = $null
}

function Test-Owner([string]$account) {
    if ($account -eq $owner) { return $true }
    if (!$account) { return $false }
    try {
        return [Security.Principal.NTAccount]::new($account).Translate([Security.Principal.SecurityIdentifier]).Value -eq $owner
    } catch { return $false }
}

function Get-State($definition) {
    if (!$definition) { return 'missing' }
    if ($definition.RegistrationInfo.Description -ne $marker -or
        !(Test-Owner $definition.Principal.UserId)) { return 'conflict' }
    $settings = $definition.Settings
    if ($definition.Principal.LogonType -ne 3 -or $definition.Principal.RunLevel -ne 0 -or
        $definition.Actions.Count -ne 1 -or $definition.Actions.Item(1).Type -ne 0 -or
        $definition.Actions.Item(1).Path -ne $program -or $definition.Actions.Item(1).Arguments -ne 'daemon:run' -or
        $definition.Triggers.Count -ne 1 -or $definition.Triggers.Item(1).Type -ne 9 -or
        !(Test-Owner $definition.Triggers.Item(1).UserId) -or !$definition.Triggers.Item(1).Enabled -or
        $settings.ExecutionTimeLimit -ne 'PT0S' -or $settings.RestartCount -lt 1 -or
        $settings.DisallowStartIfOnBatteries -or $settings.StopIfGoingOnBatteries -or
        !$settings.AllowDemandStart -or $settings.MultipleInstances -ne 2) { return 'stale' }
    if (!$settings.Enabled) { return 'disabled' }
    return 'current'
}

$state = Get-State $task.Definition
if ($operation -eq 'inspect') { [Console]::WriteLine($state); exit 0 }
if ($state -eq 'conflict') { throw 'The sign-in task is not owned by PV.' }
switch ($operation) {
    'register' {
        $definition = $scheduler.NewTask(0)
        $definition.RegistrationInfo.Description = $marker
        $definition.Principal.UserId = $owner
        $definition.Principal.LogonType = 3 # Interactive token, no stored credentials
        $definition.Principal.RunLevel = 0
        $trigger = $definition.Triggers.Create(9) # At logon
        $trigger.UserId = $owner
        $action = $definition.Actions.Create(0)
        $action.Path = $program
        $action.Arguments = 'daemon:run'
        $settings = $definition.Settings
        $settings.ExecutionTimeLimit = 'PT0S'
        $settings.AllowDemandStart = $true
        $settings.DisallowStartIfOnBatteries = $false
        $settings.StopIfGoingOnBatteries = $false
        $settings.MultipleInstances = 2 # Ignore new
        $settings.RestartInterval = 'PT1M'
        $settings.RestartCount = 999
        if ((Get-State $definition) -ne 'current') { throw 'Invalid PV sign-in task.' }
        # Create and update are distinct. A concurrent creator must not be overwritten.
        $flags = if ($task) { 4 } else { 2 }
        [void]$folder.RegisterTaskDefinition($name, $definition, $flags, $owner, $null, 3)
    }
    'enable' {
        if ($state -eq 'disabled') { $task.Enabled = $true }
        elseif ($state -ne 'current') { throw 'Repair the PV sign-in task with pv daemon:enable.' }
    }
    'start' {
        if ($state -ne 'current') { throw 'Repair the PV sign-in task with pv daemon:enable.' }
        if ($task.State -ne 4) { [void]$task.Run($null) }
    }
    'disable' { if ($task) { $task.Enabled = $false } }
    'remove' { if ($task) { $folder.DeleteTask($name, 0) } }
    default { throw 'Unknown sign-in task operation.' }
}
