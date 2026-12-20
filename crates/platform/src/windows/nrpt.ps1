$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$marker = 'Managed by PV'
$label = 'PV local .test resolver'
$server = $env:PV_DNS_ADDRESS
try {
    $rules = @(Get-DnsClientNrptRule | Where-Object {
        $_.Namespace -contains '.test' -or $_.DisplayName -eq $label
    })
    $owned = @($rules | Where-Object {
        $_.DisplayName -eq $label -and $_.Comment -eq $marker -and
        @($_.Namespace).Count -eq 1 -and $_.Namespace -contains '.test'
    })
    if ($env:PV_DNS_ACTION -eq 'remove') {
        foreach ($rule in $owned) {
            Remove-DnsClientNrptRule -Name $rule.Name -Force
        }
        [Console]::WriteLine('removed')
        exit 0
    }
    if ($rules.Count -ne $owned.Count -or $owned.Count -gt 1) {
        if ($env:PV_DNS_ACTION -eq 'inspect') { [Console]::WriteLine('conflict'); exit 0 }
        throw 'Another DNS rule controls .test. PV left the rules unchanged.'
    }
    $changed = $false
    if ($env:PV_DNS_ACTION -eq 'ensure') {
        if ($owned.Count -eq 0) {
            $effective = @(Get-DnsClientNrptPolicy -Effective | Where-Object { $_.Namespace -contains '.test' })
            if ($effective.Count -gt 0) { throw 'A system policy already controls .test.' }
            Add-DnsClientNrptRule -Namespace '.test' -NameServers $server -DisplayName $label -Comment $marker
            $changed = $true
        } elseif (($owned[0].NameServers -join ',') -ne $server) {
            Set-DnsClientNrptRule -Name $owned[0].Name -NameServers $server
            $changed = $true
        }
    } elseif ($env:PV_DNS_ACTION -ne 'inspect') {
        throw 'Unknown DNS operation.'
    }
    $effective = @(Get-DnsClientNrptPolicy -Effective | Where-Object { $_.Namespace -contains '.test' })
    if ($env:PV_DNS_ACTION -eq 'inspect') {
        if ($owned.Count -eq 0) {
            if ($effective.Count) { [Console]::WriteLine('conflict') }
            else { [Console]::WriteLine('missing') }
            exit 0
        }
        $actual = $owned[0].NameServers -join ','
        if (($server -and $server -ne $actual) -or $actual -notmatch '^127\.0\.0\.([2-9]|1[01])$' -or
            $effective.Count -ne 1 -or ($effective[0].NameServers -join ',') -ne $actual) {
            [Console]::WriteLine('stale')
            exit 0
        }
        $server = $actual
    }
    if ($effective.Count -ne 1 -or ($effective[0].NameServers -join ',') -ne $server) {
        throw 'Effective DNS policy does not route .test to PV. Check Group Policy or VPN settings.'
    }
    if ($changed) { [Console]::WriteLine('changed') } else { [Console]::WriteLine('current') }
} catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 1
}
