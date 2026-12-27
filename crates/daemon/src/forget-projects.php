<?php

// PV calls this in a PHP worker when Projects leave it. PHP can empty a full OPcache by itself, but only
// once enough of it is outdated, and it never notices that a Project is gone. This marks each departed
// Project's cached files as outdated. "keep" lists the folders inside it that the worker still serves.

// PHP 8.3 can crash while it empties a full OPcache, and never got the fix (php-src GH-8739). There, a full
// cache that leaves new Projects uncached is the smaller problem.
if (PHP_VERSION_ID < 80400) {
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
