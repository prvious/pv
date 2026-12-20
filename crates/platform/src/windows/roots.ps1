$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
try {
    $sha = [Security.Cryptography.SHA256]::Create()
    function Get-Fingerprint($certificate) {
        [BitConverter]::ToString($sha.ComputeHash($certificate.RawData)).Replace('-', '').ToLowerInvariant()
    }
    $inspect = $env:PV_ROOT_ACTION -eq 'inspect'
    $names = if ($inspect) { 'Root', 'Disallowed' }
        elseif ($env:PV_ROOT_ACTION -eq 'trust') { 'Disallowed', 'Root' }
        else { 'Root' }
    foreach ($name in $names) {
        $store = [Security.Cryptography.X509Certificates.X509Store]::new($name, 'LocalMachine')
        try {
            if ($inspect -or $name -eq 'Disallowed') {
                $store.Open('ReadOnly, OpenExistingOnly')
                foreach ($certificate in $store.Certificates) {
                    if (!$inspect -and (Get-Fingerprint $certificate) -eq $env:PV_ROOT_SHA256) {
                        throw 'Windows explicitly distrusts this certificate. Check the Local Machine Disallowed store with your administrator.'
                    }
                    if ($inspect -and $certificate.Subject -like '*PV Local Development CA*') {
                        [Console]::WriteLine($name + ' ' + [Convert]::ToBase64String($certificate.RawData))
                    }
                }
            } else {
                $store.Open('ReadWrite, OpenExistingOnly')
                if ($env:PV_ROOT_ACTION -eq 'trust') {
                    $certificate = [Security.Cryptography.X509Certificates.X509Certificate2]::new([Convert]::FromBase64String($env:PV_ROOT_DER))
                    if ($certificate.HasPrivateKey -or (Get-Fingerprint $certificate) -ne $env:PV_ROOT_SHA256) {
                        throw 'Invalid PV public certificate.'
                    }
                    $store.Add($certificate)
                } elseif ($env:PV_ROOT_ACTION -eq 'remove') {
                    foreach ($certificate in $store.Certificates) {
                        if ((Get-Fingerprint $certificate) -eq $env:PV_ROOT_SHA256) {
                            $store.Remove($certificate)
                        }
                    }
                } else {
                    throw 'Unknown certificate operation.'
                }
            }
        } finally { $store.Close() }
    }
} catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 1
}
