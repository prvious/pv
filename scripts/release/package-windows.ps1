[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$BinaryDirectory,
    [Parameter(Mandatory)][string]$OutputDirectory,
    [Parameter(Mandatory)][uri]$BaseUrl
)
$ErrorActionPreference = 'Stop'
if ($BaseUrl.Scheme -ne 'https' -or $BaseUrl.Query -or $BaseUrl.Fragment -or $BaseUrl.UserInfo) {
    throw 'Specify an HTTPS release base URL with no query, fragment or credentials.'
}
$base = $BaseUrl.AbsoluteUri.TrimEnd('/')
$folder = [IO.Directory]::CreateDirectory($OutputDirectory).FullName
$app = Get-Item -LiteralPath (Join-Path $BinaryDirectory 'pv.exe')
$helper = Get-Item -LiteralPath (Join-Path $BinaryDirectory 'pv-helper.exe')
$version = (& $app.FullName --version) -replace '^pv ',''
if ($LASTEXITCODE -or $version -notmatch '^\d+\.\d+\.\d+$') { throw 'Cannot identify PV version.' }
$identity = (& $helper.FullName --release-metadata) -split ' '
if ($LASTEXITCODE -or $identity.Count -ne 2 -or $identity[0] -notmatch '^\d+\.\d+\.\d+$') {
    throw 'Cannot identify the PV helper version and protocol.'
}
$metadata = @{
    version = $version
    size = $app.Length
    sha256 = (Get-FileHash -LiteralPath $app.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    helper_size = $helper.Length
    helper = @{
        version = $identity[0]
        protocol_version = [int]$identity[1]
        sha256 = (Get-FileHash -LiteralPath $helper.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    }
}
$utf8 = [Text.UTF8Encoding]::new($false)
$bundle = "pv-$version-windows-amd64.zip"
$destination = Join-Path $folder $bundle
$description = Join-Path $folder 'pv-helper.json'
[IO.File]::WriteAllText($description, ($metadata | ConvertTo-Json -Depth 4), $utf8)
Compress-Archive -LiteralPath $app.FullName,$helper.FullName,$description -DestinationPath $destination -Force
$size = (Get-Item -LiteralPath $destination).Length
$hash = (Get-FileHash -LiteralPath $destination -Algorithm SHA256).Hash.ToLowerInvariant()
# The release handoff verifies this file with shasum on macOS.
[IO.File]::WriteAllText("$destination.sha256", "$hash  $bundle`n", $utf8)
$template = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'install-windows.ps1.in'))
$installer = $template.Replace('@DOWNLOAD@', "$base/pv/$version/$bundle".Replace("'", "''")).Replace('@SIZE@', [string]$size).Replace('@HASH@', $hash)
[IO.File]::WriteAllText((Join-Path $folder 'install.ps1'), $installer, $utf8)
Write-Output "Packaged $destination ($size bytes)"
