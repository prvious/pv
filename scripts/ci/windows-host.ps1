# Use only the unmodified, ephemeral GitHub runner account. Check both
# sides of the test for ownership collisions and incomplete removal.
param([Parameter(Mandatory)][string]$BundleDirectory)
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
    throw 'Machine integration requires a disposable GitHub-hosted runner.'
}

function Assert-CleanWindowsHost {
    if ((Test-Path -LiteralPath "$env:USERPROFILE\.pv") -or
        (Test-Path -LiteralPath "$env:ProgramFiles\PV Helper") -or
        (Get-CimInstance Win32_Service -Filter "Name='PVHelper'") -or
        (Get-ScheduledTask | Where-Object TaskName -Like 'PV daemon *')) {
        throw 'PV state, service or sign-in task present on the runner.'
    }
    $rules = @(Get-DnsClientNrptRule) + @(Get-DnsClientNrptPolicy -Effective)
    if ($rules | Where-Object { $_.Namespace -match '\.test\.?$' }) {
        throw 'A DNS policy already controls part of .test.'
    }
}

Assert-CleanWindowsHost
$archive = @(Get-ChildItem -LiteralPath $BundleDirectory -Filter '*.zip' -File)
if ($archive.Count -ne 1) { throw 'Expected a single release ZIP.' }
$env:PV_CLEAN_RUNNER_BUNDLE = Join-Path $env:RUNNER_TEMP ('PV host ' + [Guid]::NewGuid().ToString('N'))
Expand-Archive -LiteralPath $archive[0].FullName -DestinationPath $env:PV_CLEAN_RUNNER_BUNDLE
try {
    cargo test --locked -p pv --test windows -- host::machine_lifecycle --exact --ignored --nocapture
    if ($LASTEXITCODE) { throw 'The Windows host lifecycle failed.' }
} finally {
    Remove-Item -LiteralPath Env:PV_CLEAN_RUNNER_BUNDLE
    Assert-CleanWindowsHost
}
