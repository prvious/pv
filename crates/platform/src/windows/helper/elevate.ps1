$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$channel = 'pv-setup-' + [Guid]::NewGuid().ToString('N')
try {
    if ($env:PV_HELPER_SOURCE) {
        # Only the installing account can read the private release tree. The
        # approving administrator receives bytes with no access to that tree.
        $source = [IO.File]::OpenRead($env:PV_HELPER_SOURCE)
        $acl = [IO.Pipes.PipeSecurity]::new()
        $acl.SetSecurityDescriptorSddlForm('D:P(D;;GA;;;NU)(A;;GR;;;BA)(A;;GA;;;' +
            [Security.Principal.WindowsIdentity]::GetCurrent().User.Value + ')')
        $pipe = [IO.Pipes.NamedPipeServerStream]::new($channel, 'Out', 1, 'Byte', 'Asynchronous', 0, 65536, $acl)
        $connection = $pipe.BeginWaitForConnection($null, $null)
    }
    $script = '$channel = ''' + $channel + '''' + [Environment]::NewLine +
        [Text.Encoding]::Unicode.GetString([Convert]::FromBase64String($env:PV_ELEVATED_COMMAND))
    $command = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($script))
    $child = Start-Process -FilePath (Join-Path $PSHOME 'powershell.exe') -Verb RunAs -WindowStyle Hidden -ArgumentList @('-NoLogo','-NoProfile','-NonInteractive','-EncodedCommand',$command) -PassThru
    if ($pipe) {
        while (!$connection.AsyncWaitHandle.WaitOne(100)) {
            if ($child.HasExited) { throw 'Administrator process exited before receiving the helper.' }
        }
        $pipe.EndWaitForConnection($connection)
        $source.CopyTo($pipe)
        $pipe.Dispose()
    }
    $child.WaitForExit()
    exit $child.ExitCode
} catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 1
} finally {
    if ($source) { $source.Dispose() }
    if ($pipe) { $pipe.Dispose() }
}
