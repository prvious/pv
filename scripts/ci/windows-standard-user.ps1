# PostgreSQL refuses an administrator token. Exercise the same installed
# test executable as a standard user on a disposable GitHub-hosted runner.
param(
    [Parameter(Mandatory)][ValidateSet('mysql', 'postgres', 'project')][string]$Probe,
    [string]$Track
)
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
    throw 'This step creates a temporary account on a disposable hosted runner.'
}
$package = if ($Probe -eq 'project') { 'pv' } else { 'daemon' }
if ($package -eq 'daemon') {
    cargo build --locked -p daemon --example pv-monitor
    if ($LASTEXITCODE) { exit $LASTEXITCODE }
}
$messages = cargo test --locked -p $package --test windows --no-run --message-format=json
if ($LASTEXITCODE) { exit $LASTEXITCODE }
$test = $messages | ConvertFrom-Json | Where-Object { $_.target.name -eq 'windows' -and $_.executable }
if (@($test).Count -ne 1) { throw 'Expected a single Windows test binary.' }

$account = 'pv' + [Guid]::NewGuid().ToString('N').Substring(0, 14)
$workspace = Join-Path $env:PUBLIC $account
[void](New-Item -ItemType Directory -Path $workspace)
if ($Probe -eq 'project') {
    $arguments = 'link_native_project --ignored --nocapture'
    $env:PV_WINDOWS_ARCHIVES = (Resolve-Path target/windows-artifacts).Path
} else {
    $name = "$Probe-$Track-windows-amd64"
    tar.exe -xzf "target/windows-artifacts/$name.tar.gz" -C $workspace
    if ($LASTEXITCODE) { exit $LASTEXITCODE }
    [void](New-Item -ItemType Directory -Path "$workspace\examples")
    Copy-Item -LiteralPath target/debug/examples/pv-monitor.exe -Destination "$workspace\examples"
    Set-Item "env:PV_$($Probe.ToUpperInvariant())_ROOT" "$workspace\$name"
    $arguments = "databases::$Probe --ignored --nocapture"
}
Copy-Item -LiteralPath $test.executable -Destination "$workspace\probe.exe"
$secret = ConvertTo-SecureString ('Pv1!' + [Guid]::NewGuid().ToString('N')) -AsPlainText -Force
$user = New-LocalUser -Name $account -Password $secret
try {
    if (!(Get-LocalGroupMember -SID 'S-1-5-32-545' | Where-Object { $_.SID -eq $user.SID })) {
        Add-LocalGroupMember -SID 'S-1-5-32-545' -Member $user
    }
    $credential = [PSCredential]::new("$env:COMPUTERNAME\$account", $secret)
    # Loading a profile does not replace the parent's private TEMP directory.
    $temp = (New-Item -ItemType Directory -Path "$workspace\temp").FullName
    icacls.exe $temp /grant:r "*$($user.SID.Value):(OI)(CI)M"
    if ($LASTEXITCODE) { throw 'Cannot give the probe its temporary directory.' }
    $launch = @{
        FilePath = "$workspace\probe.exe"
        ArgumentList = $arguments
        WorkingDirectory = $workspace
        Credential = $credential
        Environment = @{ TEMP = $temp; TMP = $temp }
        LoadUserProfile = $true
        WindowStyle = 'Hidden'
        RedirectStandardOutput = "$workspace\stdout"
        RedirectStandardError = "$workspace\stderr"
    }
    $child = Start-Process @launch -Wait -PassThru
    Get-Content "$workspace\stdout", "$workspace\stderr"
    if ($child.ExitCode) { throw "Windows probe failed with exit code $($child.ExitCode)." }
} finally {
    Remove-LocalUser -SID $user.SID
}
