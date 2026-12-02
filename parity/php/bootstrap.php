<?php

require getenv('PARITY_VENDOR').'/autoload.php';

// Composer may have an optimized classmap for the donor checkout. Load the package
// from the pinned, patched tree while reusing the installed framework dependencies.
spl_autoload_register(static function (string $class): void {
    $prefix = 'ProtoneMedia\\LaravelFFMpeg\\';
    if (! str_starts_with($class, $prefix)) {
        return;
    }
    $relative = str_replace('\\', '/', substr($class, strlen($prefix)));
    $file = str_starts_with($relative, 'Tests/')
        ? 'tests/'.substr($relative, strlen('Tests/'))
        : 'src/'.$relative;
    $path = getenv('PARITY_PHP')."/$file.php";
    if (is_file($path)) {
        require $path;
    }
}, prepend: true);

$_ENV['APP_BASE_PATH'] = getenv('PARITY_WORK').'/skeleton';
