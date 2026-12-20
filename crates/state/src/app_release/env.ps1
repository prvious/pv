& {
    $root = Join-Path $env:USERPROFILE '.pv'
    $bin = Join-Path $root 'bin\current'
    $env:COMPOSER_HOME = Join-Path $root 'composer'
    $env:COMPOSER_CACHE_DIR = Join-Path $env:COMPOSER_HOME 'cache'
    $vendor = Join-Path $env:COMPOSER_HOME 'vendor\bin'
    $entries = @($bin, $vendor)
    foreach ($item in $env:Path.Split(';')) {
        if ($item.Trim('"').TrimEnd('\') -notin @($bin, $vendor)) { $entries += $item }
    }
    $env:Path = $entries -join ';'
}
