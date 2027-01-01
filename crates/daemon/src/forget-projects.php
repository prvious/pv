<?php

// PV calls this in a PHP worker when Projects leave it. PHP can empty a full OPcache by itself, but only
// once enough of it is outdated, and it never notices that a Project is gone. This marks each departed
// Project's cached files as outdated. "keep" lists the folders inside it that the worker still serves.

// PHP can crash while it empties a full OPcache (php-src GH-8739). 8.4.29 and 8.5.14 fixed that, and 8.3 never
// got the fix. Without it, a full cache that leaves new Projects uncached is the smaller problem.
if (PHP_VERSION_ID < 80429 || (PHP_VERSION_ID >= 80500 && PHP_VERSION_ID < 80514)) {
    return;
}

$departed = json_decode(file_get_contents('php://input'), true);

foreach (@opcache_get_status()['scripts'] ?? [] as $path => $script) {
    foreach ($departed as ['folder' => $folder, 'keep' => $keep]) {
        if (!str_starts_with($path, $folder)) {
            continue;
        }
        foreach ($keep as $kept) {
            if (str_starts_with($path, $kept)) {
                continue 2;
            }
        }
        opcache_invalidate($path, true);
    }
}
