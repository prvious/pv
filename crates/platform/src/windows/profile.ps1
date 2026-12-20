$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
try {
    $shell = $env:PV_SHELL
    $policy = $null
    if (!$shell) {
        $caller = Get-CimInstance Win32_Process -Filter "ProcessId=$env:PV_PROCESS"
        $parent = Get-Process -Id $caller.ParentProcessId -ErrorAction SilentlyContinue
        $shell = if ($parent.Name -in 'pwsh', 'bash') { $parent.Name } else { 'powershell' }
    }
    switch ($shell) {
        'powershell' {
            $program = Join-Path $PSHOME 'powershell.exe'
            $path = $PROFILE.CurrentUserCurrentHost
            $policy = [string](Get-ExecutionPolicy)
        }
        'pwsh' {
            $program = (Get-Command -Name pwsh.exe -CommandType Application | Select-Object -First 1).Source
            $encoded = & $program -NoLogo -NoProfile -NonInteractive -Command '[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($PROFILE.CurrentUserCurrentHost))'
            $path = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($encoded))
            $policy = & $program -NoLogo -NoProfile -NonInteractive -Command 'Get-ExecutionPolicy'
            if ($LASTEXITCODE -or !$policy -or !$path) { throw 'Cannot inspect the PowerShell profile.' }
        }
        'bash' {
            $git = (Get-Command -Name git.exe -CommandType Application | Select-Object -First 1).Source
            $root = Split-Path (Split-Path $git)
            if ((Split-Path $root -Leaf) -in 'mingw64', 'ucrt64') { $root = Split-Path $root }
            $program = Join-Path $root 'bin\bash.exe'
            if (!(Test-Path -LiteralPath $program -PathType Leaf)) { throw 'Git for Windows Bash was not found.' }
            $bashHome = $env:USERPROFILE
            if ($env:HOME) {
                $bashHome = & (Join-Path $root 'usr\bin\cygpath.exe') -aw -- $env:HOME
                if ($LASTEXITCODE -or !$bashHome) { throw 'Cannot resolve Git Bash HOME.' }
            }
            $path = Join-Path $bashHome '.bash_profile'
            foreach ($file in '.bash_profile','.bash_login','.profile') {
                $candidate = Join-Path $bashHome $file
                if (Test-Path -LiteralPath $candidate -PathType Leaf) { $path = $candidate; break }
            }
        }
        default { throw 'Unsupported Windows shell.' }
    }
    [Console]::WriteLine((ConvertTo-Json -Compress -InputObject @{ executable = $program; path = $path; shell = $shell; policy = $policy }))
} catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 1
}
