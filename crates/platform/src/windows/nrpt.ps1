$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$marker = 'Managed by PV'
$label = 'PV local .test resolver'
$server = $env:PV_DNS_ADDRESS
function Test-PvNamespace($rule) {
    foreach ($entry in $rule.Namespace) {
        if ($entry.TrimEnd('.') -match '\.test$') { return $true }
    }
    return $false
}
try {
    $rules = @(Get-DnsClientNrptRule | Where-Object {
        (Test-PvNamespace $_) -or $_.DisplayName -eq $label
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
    $effective = @(Get-DnsClientNrptPolicy -Effective | Where-Object { Test-PvNamespace $_ })
    # A local listener cannot satisfy mandatory DNSSEC validation. Never
    # weaken the administrator's settings to make the address look current.
    if (@($owned + $effective | Where-Object { $_.DnsSecValidationRequired }).Count) {
        if ($env:PV_DNS_ACTION -eq 'inspect') { [Console]::WriteLine('conflict'); exit 0 }
        throw 'DNS policy requires DNSSEC validation for .test. Check with your administrator.'
    }
    if (@($effective | Where-Object { $_.Namespace -notcontains '.test' -or @($_.Namespace).Count -ne 1 }).Count) {
        if ($env:PV_DNS_ACTION -eq 'inspect') { [Console]::WriteLine('conflict'); exit 0 }
        throw 'A more specific system policy controls part of .test.'
    }
    $changed = $false
    if ($env:PV_DNS_ACTION -eq 'ensure') {
        if ($owned.Count -eq 0) {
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
    $effective = @(Get-DnsClientNrptPolicy -Effective | Where-Object { Test-PvNamespace $_ })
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
    if ($effective.Count -ne 1 -or $effective[0].DnsSecValidationRequired -or
        ($effective[0].NameServers -join ',') -ne $server) {
        throw 'Effective DNS policy does not route .test to PV. Check Group Policy or VPN settings.'
    }
    if ($changed) { [Console]::WriteLine('changed') } else { [Console]::WriteLine('current') }
} catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 1
}
