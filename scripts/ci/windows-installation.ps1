# Exercise both distribution paths in separate disposable user homes.
param([Parameter(Mandatory)][string]$BundleDirectory)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$bundle = Get-Item -LiteralPath $BundleDirectory
$fixtureArchive = Get-ChildItem -LiteralPath $bundle.FullName -Filter '*.zip' -File
if (@($fixtureArchive).Count -ne 1) { throw 'Expected one Windows archive.' }
$fixture = Join-Path ([IO.Path]::GetTempPath()) ('PV bundle ' + [Guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($fixture)
$folder = Join-Path $fixture 'extracted'
$env:USERPROFILE = $fixture
$env:HOME = $fixture
$installed = Join-Path $fixture '.pv\bin\current\pv.exe'
Expand-Archive -LiteralPath $fixtureArchive.FullName -DestinationPath $folder
$executable = Join-Path $folder 'pv.exe'
[IO.File]::AppendAllText((Join-Path $folder 'pv-helper.exe'), 'corrupted')
& $executable setup --no-setup --non-interactive
if (!$LASTEXITCODE -or (Test-Path -LiteralPath $installed)) { throw 'Activated a damaged release.' }
Expand-Archive -LiteralPath $fixtureArchive.FullName -DestinationPath $folder -Force
foreach ($attempt in 1,2) {
    & $executable setup --no-setup --non-interactive
    if ($LASTEXITCODE) { throw "Install failed on attempt $attempt." }
}
# The process can exit before the final image handle closes. Still require
# the extracted directory to be unavailable when the installed CLI runs.
$elapsed = [Diagnostics.Stopwatch]::StartNew()
while ($true) {
    try {
        [IO.Directory]::Move($folder, (Join-Path $fixture 'no longer available'))
        break
    } catch [IO.IOException], [UnauthorizedAccessException] {
        if ($elapsed.Elapsed.TotalSeconds -ge 5) { throw }
        Start-Sleep -Milliseconds 100
    }
}
& $installed list
if ($LASTEXITCODE) { throw 'The installed CLI still depends on the expanded ZIP.' }

# Substitute only the download. Leave validation, extraction and setup intact.
function Invoke-WebRequest {
    param([switch]$UseBasicParsing, [uri]$Uri, [string]$OutFile)
    if ($Uri.Scheme -ne 'https' -or $Uri.Segments[-1] -ne $fixtureArchive.Name) { throw 'Invalid bundle URL.' }
    Copy-Item -LiteralPath $fixtureArchive.FullName -Destination $OutFile
}
$env:USERPROFILE = (New-Item -ItemType Directory -Path (Join-Path $fixture 'second profile')).FullName
$env:HOME = $env:USERPROFILE
& (Join-Path $bundle.FullName 'install.ps1') --no-setup --no-path --non-interactive
if (!(Test-Path -LiteralPath (Join-Path $env:USERPROFILE '.pv\bin\current\pv.exe'))) {
    throw 'The download installer did not activate PV.'
}
