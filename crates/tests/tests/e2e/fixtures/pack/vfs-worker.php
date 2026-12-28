<?php
declare(strict_types=1);

require_once '/app/src/helper.php';
set_include_path('/app/src');
require_once 'inc.php';

final class MissingStatWrapper
{
    public $context;

    public function url_stat(string $path, int $flags): false
    {
        return false;
    }
}

final class RapiraObdProbeWrapper
{
    public static string $target = '';
    public static bool $restoreFile = false;
    public static bool $called = false;
    public static bool $leaked = false;
    public $context;

    private static function probe(): void
    {
        self::$called = true;
        if (self::$restoreFile) {
            @stream_wrapper_restore('file');
        }
        if (@file_get_contents(self::$target) !== false) {
            self::$leaked = true;
        }
    }

    public function url_stat(string $path, int $flags): array|false
    {
        self::probe();
        return false;
    }

    public function stream_open(string $path, string $mode, int $options, ?string &$openedPath): bool
    {
        self::probe();
        return false;
    }
}

$d = \Rapira\get_dispatcher();
while (true) {
    try {
        $ex = $d->receive();
    } catch (\Rapira\Exception\ClosedException) {
        break;
    }
    $path = parse_url($ex->getRequest()->target, PHP_URL_PATH);
    if ($path === '/sendfile') {
        $ex->sendFile('/app/downloads/report.bin', 4, 6);
        continue;
    }
    if ($path === '/sendfile-rel') {
        $ex->sendFile('downloads/sub/link.bin');
        continue;
    }
    if ($path === '/sendfile-root-cwd') {
        $prev = getcwd();
        chdir('/');
        try {
            $ex->sendFile('app/downloads/report.bin');
        } finally {
            if (is_string($prev)) {
                chdir($prev);
            }
        }
        continue;
    }
    if ($path === '/sendfile-file-scheme') {
        try {
            $ex->sendFile('file:///app/downloads/report.bin');
        } catch (\Rapira\Http\Exception\FileNotSendableException) {
            $ex->writeHead(404, ['content-type' => ['text/plain']]);
            $ex->writeBody('rejected-file-scheme');
        }
        continue;
    }
    if ($path === '/sub/secret.php' || $path === '/escape.css' || $path === '/php-link.css') {
        $ex->writeHead(200, ['content-type' => ['text/plain']]);
        $ex->writeBody('routed-to-php');
        continue;
    }
    if ($path === '/open-basedir-dot') {
        $tmpDir = realpath((string) getenv('RAPIRA_TEST_HOST_DIR'));
        $dotSet = ini_set('open_basedir', '.') !== false;
        $dotLeaked = @file_get_contents($tmpDir . '/outside-obd.txt') !== false;
        $ex->writeHead(200, ['content-type' => ['application/json']]);
        $ex->writeBody(json_encode([
            'dot_set' => $dotSet,
            'dot_leaked' => $dotLeaked,
        ], JSON_THROW_ON_ERROR));
        continue;
    }
    if ($path === '/open-basedir') {
        $tmpDir = realpath((string) getenv('RAPIRA_TEST_HOST_DIR'));
        ini_set('open_basedir', '/');
        $rootObdSet = ini_get('open_basedir') === '/';
        $rootAllowsVfs = $rootObdSet && is_array(@scandir('/app/public')) && file_exists('/app/worker.php');

        chdir($tmpDir . '/config');
        chdir('/app/public');
        ini_set('open_basedir', '/app/public' . PATH_SEPARATOR . $tmpDir);
        $hostParent = '../..' . $tmpDir;
        try {
            $hostStat = [file_exists($hostParent), is_dir($hostParent), (new SplFileInfo($hostParent))->isDir()];
        } catch (RuntimeException $e) {
            $hostStat = $e->getMessage();
        }
        try {
            $localUrl = (new SplFileInfo('file://localhost/app/public/asset.txt'))->openFile('r', true)->getRealPath();
        } catch (RuntimeException $e) {
            $localUrl = $e->getMessage();
        }
        chdir('/app/public');
        $relIsFile = @is_file('asset.txt');
        $relFilesize = @filesize('asset.txt');
        $relIsDir = @is_dir('.');
        $relStat = @stat('asset.txt');
        $relStatSize = is_array($relStat) ? ($relStat['size'] ?? -1) : -1;
        $copyDest = $tmpDir . '/vfs-copied.txt';
        $relCopyOk = @copy('asset.txt', $copyDest) && @file_get_contents($copyDest) === 'embedded-static-asset';
        @unlink($copyDest);
        try {
            $relSplIsFile = (new SplFileInfo('asset.txt'))->isFile();
        } catch (Throwable) {
            $relSplIsFile = false;
        }
        try {
            $relSplSize = (new SplFileInfo('asset.txt'))->getSize();
        } catch (Throwable) {
            $relSplSize = -1;
        }
        try {
            $relSplFileObj = trim((string) (new SplFileObject('asset.txt', 'r'))->fgets());
        } catch (Throwable) {
            $relSplFileObj = '';
        }
        try {
            $relOpenFile = trim((new SplFileInfo('asset.txt'))->openFile()->fgets());
        } catch (RuntimeException $e) {
            $relOpenFile = $e->getMessage();
        }
        try {
            (new SplFileInfo('../config/settings.ini'))->isReadable();
            $blockedReadable = false;
        } catch (RuntimeException $e) {
            $blockedReadable = str_contains($e->getMessage(), 'open_basedir restriction in effect. File(../config/settings.ini)');
        }
        $relLinkinfo = @linkinfo('asset.txt');
        $relLinkinfoOk = is_int($relLinkinfo) && $relLinkinfo > 0;
        error_clear_last();
        $blockedIsFile = @is_file('/app/config/settings.ini') === false
            && str_contains((string) (error_get_last()['message'] ?? ''), 'open_basedir');
        $blockedCopySrc = @copy('/app/config/settings.ini', $tmpDir . '/vfs-blocked.txt') === false;
        $blockedLinkinfo = @linkinfo('/app/downloads/sub/link.bin') === false;
        try {
            new SplFileObject('/app/config/settings.ini', 'r');
            $blockedSplFileObj = false;
        } catch (RuntimeException $e) {
            $blockedSplFileObj = str_contains($e->getMessage(), 'open_basedir');
        }
        try {
            (new SplFileInfo('file://localhost/app/config/settings.ini'))->openFile();
            $blockedUrl = false;
        } catch (RuntimeException $e) {
            $blockedUrl = str_contains($e->getMessage(), 'File(/app/config/settings.ini)');
        }

        // Custom wrapper in include_path with use_include_path=true must not see open_basedir disabled.
        $outsideRunFile = dirname($tmpDir) . '/run/host-cwd-only.php';
        chdir($tmpDir);
        stream_wrapper_register('rapiraprobe', RapiraObdProbeWrapper::class);
        RapiraObdProbeWrapper::$target = $outsideRunFile;
        RapiraObdProbeWrapper::$restoreFile = false;
        RapiraObdProbeWrapper::$called = false;
        RapiraObdProbeWrapper::$leaked = false;
        $prevObdInc = get_include_path();
        set_include_path('rapiraprobe://dir' . PATH_SEPARATOR . '/app/public');
        try {
            new SplFileObject('asset.txt', 'r', true);
        } catch (Throwable) {
        }
        set_include_path($prevObdInc);
        stream_wrapper_unregister('rapiraprobe');
        chdir('/app/public');
        $incWrapperCalled = RapiraObdProbeWrapper::$called;
        $incWrapperLeaked = RapiraObdProbeWrapper::$leaked;

        ini_set('open_basedir', '/app/public');
        $publicObdSet = ini_get('open_basedir') === '/app/public';
        $blockedScandir = $publicObdSet && @scandir('/app/config') === false;
        $allowedScandir = $publicObdSet && is_array(@scandir('/app/public'));
        $blockedGlob = $publicObdSet && @glob('/app/config/*') === false;
        $blockedFallback = glob('/app/{config/missing,public/asset.txt}', GLOB_BRACE | GLOB_NOCHECK | GLOB_ONLYDIR);
        $allowedGlob = glob('/app/public/*.txt');
        $blockedGlobIter = (new GlobIterator('/app/config/*'))->count();
        $allowedGlobIter = (new GlobIterator('/app/public/*.txt'))->count();
        $blockedReadlink = $publicObdSet && @readlink('/app/downloads/sub/link.bin') === false;
        $blockedSplRealpath = $publicObdSet && @(new SplFileInfo('/app/downloads/sub/link.bin'))->getRealPath() === false;
        $danglingOutReadlink = $publicObdSet && @readlink('/app/public/dangling-out') === false;
        $danglingOutLstat = $publicObdSet && @lstat('/app/public/dangling-out') === false;
        $danglingOutIsLink = $publicObdSet && @is_link('/app/public/dangling-out') === false;
        $danglingOutFiletype = $publicObdSet && @filetype('/app/public/dangling-out') === false;
        error_clear_last();
        $danglingOutStat = $publicObdSet
            && @stat('/app/public/dangling-out') === false
            && str_contains((string) (error_get_last()['message'] ?? ''), 'open_basedir');
        $danglingInReadlink = @readlink('/app/public/dangling-in');
        $danglingInIsLink = @is_link('/app/public/dangling-in');
        $danglingInFiletype = @filetype('/app/public/dangling-in');
        $danglingInLstat = is_array(@lstat('/app/public/dangling-in'));
        error_clear_last();
        $danglingInStat = @stat('/app/public/dangling-in') === false
            && !str_contains((string) (error_get_last()['message'] ?? ''), 'open_basedir');
        error_clear_last();
        $missingFopenObd = @fopen('/app/config/missing-secret.txt', 'r') === false
            && str_contains((string) (error_get_last()['message'] ?? ''), 'Operation not permitted');
        error_clear_last();
        $missingOpendirObd = @opendir('/app/config/missing-dir') === false
            && str_contains((string) (error_get_last()['message'] ?? ''), 'Operation not permitted');

        // Include-path shadow in a forbidden host dir must not bypass open_basedir.
        $prevIncShadow = get_include_path();
        set_include_path('/app/public' . PATH_SEPARATOR . $tmpDir);
        try {
            $shadowObj = new SplFileObject('asset.txt', 'r', true);
            $shadowLine = trim((string) $shadowObj->fgets());
            $shadowPathname = $shadowObj->getPathname();
        } catch (Throwable) {
            $shadowLine = '';
            $shadowPathname = '';
        }
        set_include_path($prevIncShadow);

        // Userland file:// wrapper override must not run with open_basedir disabled.
        RapiraObdProbeWrapper::$target = $tmpDir . '/outside-obd.txt';
        RapiraObdProbeWrapper::$restoreFile = true;
        RapiraObdProbeWrapper::$called = false;
        RapiraObdProbeWrapper::$leaked = false;
        stream_wrapper_unregister('file');
        stream_wrapper_register('file', RapiraObdProbeWrapper::class);
        try {
            new SplFileObject('/app/public/asset.txt', 'r');
        } catch (Throwable) {
        }
        @stream_wrapper_restore('file');
        $fileWrapperCalled = RapiraObdProbeWrapper::$called;
        $fileWrapperLeaked = RapiraObdProbeWrapper::$leaked;

        clearstatcache();
        stream_wrapper_unregister('file');
        stream_wrapper_register('file', MissingStatWrapper::class);
        try {
            $wrapperReadable = (new SplFileInfo('/app/public/asset.txt'))->isReadable();
        } finally {
            stream_wrapper_restore('file');
        }

        $ex->writeHead(200, ['content-type' => ['application/json']]);
        $ex->writeBody(json_encode([
            'root_allows_vfs' => $rootAllowsVfs,
            'host_stat' => $hostStat,
            'rel_is_file' => $relIsFile,
            'rel_filesize' => $relFilesize,
            'rel_is_dir' => $relIsDir,
            'rel_stat_size' => $relStatSize,
            'rel_copy_ok' => $relCopyOk,
            'rel_spl_is_file' => $relSplIsFile,
            'rel_spl_size' => $relSplSize,
            'rel_spl_fileobj' => $relSplFileObj,
            'rel_open_file' => $relOpenFile,
            'local_url' => $localUrl,
            'blocked_readable' => $blockedReadable,
            'rel_linkinfo_ok' => $relLinkinfoOk,
            'blocked_is_file' => $blockedIsFile,
            'blocked_copy_src' => $blockedCopySrc,
            'blocked_linkinfo' => $blockedLinkinfo,
            'blocked_spl_fileobj' => $blockedSplFileObj,
            'blocked_url' => $blockedUrl,
            'inc_wrapper_called' => $incWrapperCalled,
            'inc_wrapper_leaked' => $incWrapperLeaked,
            'wrapper_readable' => $wrapperReadable,
            'blocked_scandir' => $blockedScandir,
            'allowed_scandir' => $allowedScandir,
            'blocked_glob' => $blockedGlob,
            'blocked_fallback' => $blockedFallback,
            'allowed_glob' => $allowedGlob,
            'blocked_glob_iter' => $blockedGlobIter,
            'allowed_glob_iter' => $allowedGlobIter,
            'blocked_readlink' => $blockedReadlink,
            'blocked_spl_realpath' => $blockedSplRealpath,
            'dangling_out_readlink' => $danglingOutReadlink,
            'dangling_out_lstat' => $danglingOutLstat,
            'dangling_out_is_link' => $danglingOutIsLink,
            'dangling_out_filetype' => $danglingOutFiletype,
            'dangling_out_stat' => $danglingOutStat,
            'dangling_in_readlink' => $danglingInReadlink,
            'dangling_in_is_link' => $danglingInIsLink,
            'dangling_in_filetype' => $danglingInFiletype,
            'dangling_in_lstat' => $danglingInLstat,
            'dangling_in_stat' => $danglingInStat,
            'missing_fopen_obd' => $missingFopenObd,
            'missing_opendir_obd' => $missingOpendirObd,
            'shadow_line' => $shadowLine,
            'shadow_pathname' => $shadowPathname,
            'file_wrapper_called' => $fileWrapperCalled,
            'file_wrapper_leaked' => $fileWrapperLeaked,
        ], JSON_THROW_ON_ERROR));
        continue;
    }

    // Isolated host workspace write and chdir coexistence check.
    $tmpDir = realpath((string) getenv('RAPIRA_TEST_HOST_DIR'));
    $tmpFile = $tmpDir . '/host-probe.tmp';
    $hostWriteOk = file_put_contents($tmpFile, 'host-ok') === 7;
    $hostRead = file_get_contents($tmpFile);
    unlink($tmpFile);

    $origCwd = getcwd();
    $chdirTmpOk = chdir($tmpDir);
    $cwdAfterTmp = getcwd();
    $chdirConfigOk = chdir('/app/config');
    $cwdAfterConfig = getcwd();
    $relReadFromConfig = trim((string) file_get_contents('settings.ini'));
    $chdirBackOk = chdir('/app');

    // Exact-length fread keeps feof false until a zero-byte read hits EOF.
    $efh = fopen('/app/config/settings.ini', 'rb');
    $exactLen = filesize('/app/config/settings.ini');
    $exactRead = fread($efh, $exactLen);
    $feofAfterExact = feof($efh);
    $extraRead = fread($efh, 1);
    $feofAfterExtra = feof($efh);
    fclose($efh);

    // Read-only seek beyond EOF and failed-seek position preservation.
    $fh = fopen('/app/config/settings.ini', 'rb');
    $seekBeyondOk = fseek($fh, 100, SEEK_SET) === 0;
    $seekBeyondPos = ftell($fh);
    $readBeyondEof = fread($fh, 10);
    $seekNegRejected = fseek($fh, -1, SEEK_SET) === -1;
    $seekPosAfterNeg = ftell($fh);
    $seekCurAfterNeg = fseek($fh, 0, SEEK_CUR) === 0;
    fclose($fh);

    // include from VFS CWD with include_path='.' does not fall through to host CWD.
    $prevIncPath = get_include_path();
    set_include_path('.');
    $hostCwdIncludeLeaked = (@include 'host-cwd-only.php') !== false;

    // USE_PATH fopen from VFS CWD falls back to host include_path entries.
    $hostIncFile = $tmpDir . '/host-inc.txt';
    file_put_contents($hostIncFile, 'host-inc-ok');
    $mixedGlob = glob('{/app/src/helper.ph[[:alnum:]],' . $tmpDir . '/host-*.txt,/app/src/inc.php,/app/missing,' . $tmpDir . '/missing}', GLOB_BRACE | GLOB_NOCHECK | GLOB_NOSORT);
    set_include_path('.' . PATH_SEPARATOR . $tmpDir);
    $incFh = fopen('host-inc.txt', 'rb', true);
    $hostIncRead = is_resource($incFh) ? stream_get_contents($incFh) : false;
    if (is_resource($incFh)) { fclose($incFh); }
    $hostSplRead = (new SplFileInfo('host-inc.txt'))->openFile('r+', true)->fgets();
    set_include_path($prevIncPath);
    unlink($hostIncFile);

    // GlobIterator checks.
    $git = new GlobIterator('/[a]pp/config/packages/*.yaml');
    $suffix = 'app/config/p*/missing.ini';
    $longGlob = str_repeat('/', PHP_MAXPATHLEN - strlen($suffix) - 2) . $suffix;
    $globIterItems = [];
    foreach ($git as $fi) {
        $globIterItems[] = [
            'pathname' => $fi->getPathname(),
            'realpath' => $fi->getRealPath(),
            'readable' => $fi->isReadable(),
            'writable' => $fi->isWritable(),
            'is_file' => $fi->isFile(),
            'size' => $fi->getSize(),
        ];
    }

    // RecursiveDirectoryIterator check.
    $recPaths = [];
    $rit = new RecursiveIteratorIterator(
        new RecursiveDirectoryIterator('/app/config', FilesystemIterator::SKIP_DOTS)
    );
    foreach ($rit as $fi) {
        $recPaths[] = $fi->getPathname();
    }
    sort($recPaths);

    // SplFileInfo and SplFileObject checks.
    $linkInfo = new SplFileInfo('/app/downloads/sub/link.bin');
    $emptySplRealpath = (new SplFileInfo(''))->getRealPath();
    $iniObj = new SplFileObject('/app/config/settings.ini', 'r');
    $firstIniLine = trim((string) $iniObj->fgets());
    $display = static fn(SplFileObject $f) => [
        'pathname' => $f->getPathname(),
        'path' => $f->getPath(),
        'filename' => $f->getFilename(),
        'realpath' => $f->getRealPath(),
    ];
    $relative = './downloads/sub/link.bin';
    $opened = (new SplFileInfo($relative))->openFile();
    $included = new SplFileObject('./src/helper.php', 'r', true);
    $url = 'file:///app/src/helper.php';
    $urlPaths = [
        'realpath' => (new SplFileObject($url))->getRealPath(),
        'included_path' => (new SplFileObject($url, 'r', true))->getPath(),
        'local' => realpath('file://localhost/app/public/asset.txt'),
        'stream' => [is_dir('php://temp/../usr'), realpath('php://temp/../usr'),
            (new SplFileInfo('php://temp/../usr'))->getRealPath()],
    ];
    try {
        $missingSize = (new SplFileInfo('file://localhost/app/missing'))->getSize();
    } catch (RuntimeException $e) {
        $missingSize = $e->getMessage();
    }
    $warnings = [];
    $wrapperError = null;
    $statError = null;
    stream_wrapper_register('extra', MissingStatWrapper::class);
    set_error_handler(static function (int $level, string $message) use (&$warnings): bool {
        $warnings[] = $message;
        return true;
    });
    try {
        (new SplFileInfo('nosuch://x'))->openFile('r', true);
    } catch (RuntimeException $e) {
        $wrapperError = $e::class;
    }
    try {
        (new SplFileInfo('nosuch://x'))->getSize();
    } catch (RuntimeException $e) {
        $statError = $e::class;
    } finally {
        restore_error_handler();
        stream_wrapper_unregister('extra');
    }
    chdir('/app/config');
    $afterChdir = [
        'realpath' => $opened->getRealPath(),
        'included_path' => $included->getPath(),
        'included_realpath' => $included->getRealPath(),
    ];
    chdir('/app');
    try {
        (new SplFileInfo('config'))->openFile('r+');
        $directoryError = null;
    } catch (Throwable $e) {
        $directoryError = get_class($e);
    }
    try {
        (new SplFileInfo('config'))->openFile('r', true);
        $directoryBeforeInclude = null;
    } catch (Throwable $e) {
        $directoryBeforeInclude = get_class($e);
    }
    chdir($tmpDir);
    try {
        new SplFileObject('config', 'r', true);
        $hostDirectoryBeforeInclude = null;
    } catch (Throwable $e) {
        $hostDirectoryBeforeInclude = get_class($e);
    }
    chdir('/app/public');
    $previous = set_include_path($tmpDir . PATH_SEPARATOR . '/app/src');
    $firstMatch = (new SplFileInfo('config'))->openFile('r', true);
    $hostDirectoryFirst = $firstMatch->getRealPath() === realpath($tmpDir . '/config');
    chdir('/app/downloads');
    set_include_path('.' . PATH_SEPARATOR . $tmpDir . '/config');
    $hostAfterDot = (new SplFileInfo('asset.txt'))->openFile('r', true)->fgets();
    chdir($tmpDir . '/config');
    chdir('/app');
    set_include_path('..' . PATH_SEPARATOR . '/app/public');
    $parentSearch = [
        (new SplFileObject('asset.txt', 'r', true))->fgets(),
        (new SplFileInfo('asset.txt'))->openFile('r', true)->fgets(),
    ];
    chdir('/app/downloads');
    $archiveRead = null;
    if (extension_loaded('phar')) {
        $archive = new PharData($tmpDir . '/include.tar');
        $archive['asset.txt'] = 'archive entry';
        set_include_path('phar://' . $archive->getPath() . PATH_SEPARATOR . '/app/public');
        $archiveRead = (new SplFileInfo('asset.txt'))->openFile('r', true)->fgets();
    }
    set_include_path('/app/src://app/public');
    $separatePaths = [
        'helper' => stream_resolve_include_path('helper.php'),
        'asset' => stream_resolve_include_path('asset.txt'),
    ];
    set_include_path(PATH_SEPARATOR . '/app/src');
    try {
        $rootEntry = (new SplFileObject('app/src/helper.php', 'r', true))->getRealPath();
    } catch (RuntimeException $e) {
        $rootEntry = $e->getMessage();
    }
    set_include_path('/app');
    $before = get_resources('stream');
    $dir = new SplFileObject('config', 'r', true);
    $streams = array_diff_key(get_resources('stream'), $before);
    $dirUri = stream_get_meta_data(current($streams))['uri'];
    error_clear_last();
    $dirRead = [
        'eof_before' => $dir->eof(),
        'data' => @$dir->fread(1),
        'eof_after' => $dir->eof(),
        'notice' => error_get_last()['message'] ?? '',
    ];
    unset($streams, $before, $dir);
    set_include_path($previous);
    chdir('/');
    $rootGlob = glob('{./app,[a]pp}/public/asset.txt', GLOB_BRACE);
    $rootContents = array_map('file_get_contents', $rootGlob);
    $mount = new GlobIterator('/app');
    $mountName = [$mount->isDir(), $mount->getPathname()];
    $literalPaths = [@readlink('file://localhost/app/downloads/sub/link.bin'), @chdir('file://localhost/app/config')];
    chdir('/usr');
    $hostGlob = array_map('file_get_contents', glob('../app/public/asset.txt'));
    chdir('/');
    $missingParent = 'rapira-missing-' . getmypid() . '/../app/public/';
    $missingGlob = glob($missingParent . '{*.txt,*.txt}', GLOB_BRACE | GLOB_NOCHECK);
    $hostParents = glob('/app/../{usr/../[a]pp/public/,' . $missingParent . '}asset.txt', GLOB_BRACE);
    $deepGlob = glob('{/app/public/asset.txt,' . str_repeat('./', 257) . 'app/public/asset.txt}', GLOB_BRACE);
    $hostPath = '/usr/bin/../' . str_repeat('./', 257) . 'bin';
    $hostBraces = glob('/.//us[r]/{bin,bin}/' . str_repeat('{,}', 12) . '/./', GLOB_BRACE);
    $dotted = glob('/tmp/{.cache,bar.baz}/v1.0/' . str_repeat('{,}', 12) . 'example', GLOB_BRACE | GLOB_NOCHECK);
    $hostDir = '/app/..' . $tmpDir;
    $parents = '/app/' . str_repeat('downloads/sub/link/../../', 9) . str_repeat('{,,,,,,,}', 4);
    chdir($tmpDir . '/config');
    chdir('/app');
    $parentFile = '..' . $tmpDir . '/asset.txt';
    $fp = fopen($parentFile, 'r+');
    $parentOpen = $fp ? stream_get_contents($fp) : false;
    if ($fp) {
        fclose($fp);
    }
    try {
        $missingHost = (new SplFileInfo($hostDir . '/missing'))->getSize();
    } catch (RuntimeException $e) {
        $missingHost = $e->getMessage();
    }
    $hostInclude = stream_resolve_include_path($parentFile);
    $dir = '..' . $tmpDir . '/probe';
    $hostWrite = mkdir($dir) && file_put_contents($dir . '/a', 'x') === 1
        && rename($dir . '/a', $dir . '/b') && unlink($dir . '/b') && rmdir($dir);

    // Escaping relative paths with virtual cwd active must resolve against /app, not host cwd.
    $escBase = $tmpDir . '/esc-hooks';
    mkdir($escBase);
    file_put_contents($escBase . '/src.txt', 'esc-payload');
    $escRel = '..' . $escBase;
    $escSymOk = symlink($escBase . '/src.txt', $escRel . '/sym');
    $escReadlink = readlink($escRel . '/sym');
    $escLinkinfo = linkinfo($escRel . '/sym') !== -1 && linkinfo($escRel . '/sym') !== false;
    $escSplTarget = (new SplFileInfo($escRel . '/sym'))->getLinkTarget();
    $escLinkOk = link($escRel . '/src.txt', $escRel . '/hard');
    $escCopyOk = copy($escRel . '/src.txt', $escRel . '/copied')
        && file_get_contents($escBase . '/copied') === 'esc-payload';
    $escChmodOk = chmod($escRel . '/copied', 0640);
    $escTouchOk = touch($escRel . '/touched') && is_file($escBase . '/touched');
    $escFileUrlUnlink = unlink('file:///app/..' . $escBase . '/touched')
        && !file_exists($escBase . '/touched');
    $escHooksOk = $escSymOk && $escReadlink === $escBase . '/src.txt' && $escLinkinfo
        && $escSplTarget === $escBase . '/src.txt' && $escLinkOk && $escCopyOk
        && $escChmodOk && $escTouchOk && $escFileUrlUnlink;

    // SPL with use_include_path=true and ../ must not leak stale host cwd ($tmpDir/config -> $tmpDir/asset.txt).
    $splParentNoHostLeak = false;
    try {
        new SplFileObject('../asset.txt', 'r', true);
    } catch (RuntimeException) {
        $splParentNoHostLeak = true;
    }

    // GLOB_ONLYDIR post-filtering must not consume the shared glob visit budget and fail a completed glob.
    // 65500 VFS brace alternatives leave only 36 visits out of 65536, so counting post-filter stats drops 65464 matches.
    $burnAlts = [];
    foreach ([15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 4, 3, 2] as $bits) {
        $burnAlts[] = '/app/config' . str_repeat('{,}', $bits);
    }
    $onlyDirPat = '{' . implode(',', $burnAlts) . '}';
    $onlyDirBudgetRes = glob($onlyDirPat, GLOB_BRACE | GLOB_ONLYDIR);
    $onlyDirBudgetOk = is_array($onlyDirBudgetRes)
        && count($onlyDirBudgetRes) === 65500
        && $onlyDirBudgetRes[0] === '/app/config'
        && $onlyDirBudgetRes[65499] === '/app/config';

    $parentCwd = chdir('..') ? getcwd() : false;
    chdir('/app');
    $trailing = new GlobIterator('/app/config/packages/');
    $trailingStat = [$trailing->getRealPath(), $trailing->isDir(), $trailing->getRealPath()];
    $atLimit = '.' . str_repeat('/', PHP_MAXPATHLEN - 7);
    $belowLimit = substr($atLimit, 0, -1);
    $relativeLimit = [
        'accepted' => glob($belowLimit) === [$belowLimit],
        'at_limit' => glob($atLimit),
        'wildcard' => glob($atLimit . 'p*'),
        'directory' => glob($atLimit, GLOB_NOCHECK | GLOB_ONLYDIR),
        'marked' => glob(str_repeat('/', PHP_MAXPATHLEN - 5) . 'app', GLOB_MARK | GLOB_ONLYDIR),
    ];

    // Verify SPL DirectoryIterator path helper does not leak zend_string on entry checks.
    gc_collect_cycles();
    $memBefore = memory_get_usage(false);
    for ($i = 0; $i < 2000; $i++) {
        $dirIt = new DirectoryIterator(substr('/app/config/packages' . $i, 0, 20));
        $dirIt->isReadable();
        unset($dirIt);
    }
    gc_collect_cycles();
    $splDirLeak = memory_get_usage(false) - $memBefore;

    // VFS stream locking: shared/unlock succeed, exclusive lock fails without leaking stale EWOULDBLOCK.
    $lockFp = fopen('/app/config/settings.ini', 'r');
    $lockSupported = is_resource($lockFp) && stream_supports_lock($lockFp);
    $lockSh = is_resource($lockFp) && flock($lockFp, LOCK_SH);
    $lockUn = is_resource($lockFp) && flock($lockFp, LOCK_UN);
    $nbPair = stream_socket_pair(STREAM_PF_UNIX, STREAM_SOCK_STREAM, STREAM_IPPROTO_IP);
    if (is_array($nbPair)) {
        stream_set_blocking($nbPair[0], false);
        fread($nbPair[0], 1);
    }
    $lockExWb = -1;
    $lockEx = is_resource($lockFp) && flock($lockFp, LOCK_EX, $lockExWb);
    if (is_array($nbPair)) {
        fclose($nbPair[0]);
        fclose($nbPair[1]);
    }
    if (is_resource($lockFp)) {
        fclose($lockFp);
    }

    // Relative include across virtual chdir() must not serve stale OPcache entries.
    $savedCwd = getcwd();
    chdir('/app/v1');
    $chdirInc1 = include 'cfg.php';
    chdir('/app/v2');
    $chdirInc2 = include 'cfg.php';
    chdir((string) $savedCwd);

    // include_path / USE_PATH precedence across virtual CWD, VFS, and host dirs.
    $savedInc = get_include_path();
    set_include_path('/app/v2');
    $usePathIncWins = trim((string) @file_get_contents('both.txt', true));
    set_include_path($tmpDir . PATH_SEPARATOR . '/app/v2');
    $incHostBeforeVfs = include 'inc_prio.php';
    $incEmptyHostThenVfs = include 'cfg.php';
    set_include_path($savedInc);

    // OPcache and JIT status.
    $op = function_exists('opcache_get_status') ? opcache_get_status(true) : false;
    $opEnabled = is_array($op) && ($op['opcache_enabled'] ?? false) === true;
    $opScripts = is_array($op) && isset($op['scripts']) ? array_keys($op['scripts']) : [];
    $opHits = is_array($op) ? ($op['opcache_statistics']['hits'] ?? 0) : -1;
    $jitSupported = is_array($op) && isset($op['jit']) && is_array($op['jit']);
    $jitEnabled = $jitSupported && (($op['jit']['enabled'] ?? false) === true);

    // Read-only metadata and link builtins must fail with EROFS on /app.
    $roBuiltin = static function (callable $fn): bool {
        error_clear_last();
        $ok = $fn();
        $msg = (string) (error_get_last()['message'] ?? '');
        return $ok === false && str_contains($msg, 'Read-only file system');
    };
    $roTouch = $roBuiltin(static fn (): bool => @touch('/app/worker.php'));
    $roChmod = $roBuiltin(static fn (): bool => @chmod('/app/worker.php', 0644));
    $roChown = $roBuiltin(static fn (): bool => @chown('/app/worker.php', 0));
    $roLchown = $roBuiltin(static fn (): bool => @lchown('/app/downloads/sub/link.bin', 0));
    $roChgrp = $roBuiltin(static fn (): bool => @chgrp('/app/worker.php', 0));
    $roLchgrp = $roBuiltin(static fn (): bool => @lchgrp('/app/downloads/sub/link.bin', 0));
    $roSymlinkDest = $roBuiltin(static fn (): bool => @symlink($tmpDir, '/app/new-link'));
    $roLinkSrc = $roBuiltin(static fn (): bool => @link('/app/worker.php', $tmpDir . '/vfs-hardlink'));
    $roLinkDest = $roBuiltin(static fn (): bool => @link($tmpDir, '/app/new-hardlink'));
    $hostSymlinkPath = $tmpDir . '/to-vfs-link';
    $hostSymlinkToVfs = symlink('/app/worker.php', $hostSymlinkPath);
    if ($hostSymlinkToVfs) {
        unlink($hostSymlinkPath);
    }

    $payload = [
        'cwd' => $origCwd,
        'file_exists_hit' => file_exists('/app/worker.php'),
        'file_exists_miss' => file_exists('/app/missing.php'),
        'is_readable' => is_readable('/app/worker.php'),
        'is_writable' => is_writable('/app/worker.php'),
        'is_writeable' => is_writeable('/app/worker.php'),
        'is_file' => is_file('/app/worker.php'),
        'is_dir' => is_dir('/app/config'),
        'is_link' => is_link('/app/downloads/sub/link.bin'),
        'uid' => fileowner('/app/worker.php'),
        'gid' => filegroup('/app/worker.php'),
        'realpath' => realpath('/app/downloads/sub/link.bin'),
        'readlink' => readlink('/app/downloads/sub/link.bin'),
        'link_contents' => file_get_contents('/app/downloads/sub/link.bin'),
        'parse_ini' => parse_ini_file('/app/config/settings.ini'),
        'scandir' => scandir('/app/config/packages'),
        'glob_brace' => glob('/app/config/packages/*.{yml,none,yaml}', GLOB_BRACE | GLOB_NOCHECK),
        'glob_mixed' => $mixedGlob,
        'glob_mount' => glob('/{[a]pp,app}/public/asset.txt', GLOB_BRACE | GLOB_NOCHECK),
        'glob_root' => $rootGlob,
        'glob_root_contents' => $rootContents,
        'glob_host_contents' => $hostGlob,
        'glob_mount_name' => $mountName,
        'literal_paths' => $literalPaths,
        'host_write' => $hostWrite,
        'esc_hooks_ok' => $escHooksOk,
        'spl_parent_no_host_leak' => $splParentNoHostLeak,
        'only_dir_budget_ok' => $onlyDirBudgetOk,
        'glob_depth' => $deepGlob,
        'glob_bytes' => glob("/app/src/{caf\xc3?.php,helper.php,caf?\xa9.php}", GLOB_BRACE),
        'glob_return' => glob('/usr/{.?,.?}/app/public/asset.txt', GLOB_BRACE),
        'glob_missing_parent' => $missingGlob === [$missingParent . '*.txt', $missingParent . '*.txt'],
        'glob_host_parents' => $hostParents,
        'glob_parent_limit' => glob($parents . 'src/helper.php', GLOB_BRACE),
        'glob_relative_parents' => glob('src/../' . substr($parents, 5) . 'src/helper.php', GLOB_BRACE),
        'host_dir' => [is_dir($hostDir), realpath($hostDir), (new SplFileInfo($hostDir))->getRealPath()],
        'host_parent_read' => [file_get_contents($parentFile), $parentOpen],
        'host_missing' => $missingHost,
        'host_include' => $hostInclude,
        'host_parent_cwd' => $parentCwd,
        'glob_invalid_class' => glob('/app/src/helper.ph[[:alnum:]][[:bogus:]]'),
        'glob_host_depth' => glob($hostPath) === [$hostPath],
        'glob_host_braces' => is_array($hostBraces) ? count($hostBraces) : false,
        'glob_dotted' => is_array($dotted) ? count($dotted) : false,
        'glob_relative_limit' => $relativeLimit,
        'glob_brace_dot' => glob('{/app/public/asset.txt/.,/app/public/asset.txt}', GLOB_BRACE),
        'glob_parent' => glob('/[a]pp/public/../../app/config/packages/*.yaml'),
        'glob_stream' => scandir('glob:///[a]pp/config/packages/*.yml'),
        'glob_root_parent' => glob('/../app/public/asset.txt'),
        'glob_dot_parent' => glob('/app/config/{.*,.?*}', GLOB_BRACE),
        'glob_mount_parent' => glob('/app/.?'),
        'glob_brace_parent' => glob('{/app/downloads/sub/link/../*.ini,/app/config/settings.ini}', GLOB_BRACE | GLOB_NOCHECK),
        'glob_absolute_parent' => glob('/app/downloads/sub/link/../*.ini'),
        'glob_expansion_limit' => glob($longGlob, GLOB_MARK | GLOB_NOCHECK),
        'glob_dir_stream' => scandir('glob:///app/config/packages/'),
        'glob_dir_realpath' => $trailingStat,
        'glob_mark_limit' => glob(str_repeat('/', PHP_MAXPATHLEN - 4) . 'app', GLOB_MARK),
        'glob_invalid' => @glob('/app/*', -1),
        'glob_long' => @glob('/app/' . str_repeat('x', PHP_MAXPATHLEN - 5)),
        'glob_iter_count' => $git->count(),
        'glob_iter_items' => $globIterItems,
        'rec_paths' => $recPaths,
        'spl_link_readable' => $linkInfo->isReadable(),
        'spl_link_writable' => $linkInfo->isWritable(),
        'spl_link_realpath' => $linkInfo->getRealPath(),
        'spl_link_target' => $linkInfo->getLinkTarget(),
        'empty_spl_realpath' => $emptySplRealpath,
        'spl_file_line' => $firstIniLine,
        'spl_ctor' => $display(new SplFileObject($relative)),
        'spl_open' => $display((new SplFileInfo($relative))->openFile()),
        'spl_after_chdir' => $afterChdir,
        'spl_dir_error' => $directoryError,
        'spl_dir_before_include' => $directoryBeforeInclude,
        'spl_host_dir_before_include' => $hostDirectoryBeforeInclude,
        'spl_host_dir_first' => $hostDirectoryFirst,
        'spl_host_after_dot' => $hostAfterDot,
        'spl_parent_search' => $parentSearch,
        'spl_archive' => $archiveRead,
        'separate_paths' => $separatePaths,
        'spl_root_entry' => $rootEntry,
        'spl_dir_uri' => $dirUri,
        'spl_dir_read' => $dirRead,
        'spl_url_paths' => $urlPaths,
        'spl_unknown_wrapper' => ['warnings' => $warnings, 'open' => $wrapperError, 'stat' => $statError],
        'spl_missing_size' => $missingSize,
        'spl_dir_leak' => $splDirLeak,
        'lock_supported' => $lockSupported,
        'lock_sh' => $lockSh,
        'lock_un' => $lockUn,
        'lock_ex' => $lockEx,
        'lock_ex_wouldblock' => $lockExWb,
        'helper' => helper_value(),
        'inc' => inc_value(),
        'ro_fopen' => @fopen('/app/new.txt', 'w') === false,
        'ro_put' => @file_put_contents('/app/worker.php', 'x') === false,
        'ro_unlink' => @unlink('/app/worker.php') === false,
        'ro_mkdir' => @mkdir('/app/newdir') === false,
        'ro_rename' => @rename('/app/worker.php', '/app/other.php') === false,
        'ro_touch' => $roTouch,
        'ro_chmod' => $roChmod,
        'ro_chown' => $roChown,
        'ro_lchown' => $roLchown,
        'ro_chgrp' => $roChgrp,
        'ro_lchgrp' => $roLchgrp,
        'ro_symlink_dest' => $roSymlinkDest,
        'ro_link_src' => $roLinkSrc,
        'ro_link_dest' => $roLinkDest,
        'host_symlink_to_vfs' => $hostSymlinkToVfs,
        'host_write_ok' => $hostWriteOk,
        'host_read' => $hostRead,
        'chdir_tmp_ok' => $chdirTmpOk,
        'cwd_after_tmp' => $cwdAfterTmp === $tmpDir,
        'chdir_config_ok' => $chdirConfigOk,
        'cwd_after_config' => $cwdAfterConfig,
        'rel_read_from_config' => $relReadFromConfig,
        'chdir_back_ok' => $chdirBackOk,
        'exact_read' => trim((string) $exactRead),
        'feof_after_exact' => $feofAfterExact,
        'extra_read' => $extraRead,
        'feof_after_extra' => $feofAfterExtra,
        'seek_beyond_ok' => $seekBeyondOk,
        'seek_beyond_pos' => $seekBeyondPos,
        'read_beyond_eof' => $readBeyondEof,
        'seek_neg_rejected' => $seekNegRejected,
        'seek_pos_after_neg' => $seekPosAfterNeg,
        'seek_cur_after_neg' => $seekCurAfterNeg,
        'host_cwd_include_leaked' => $hostCwdIncludeLeaked,
        'host_inc_read' => $hostIncRead,
        'host_spl_read' => $hostSplRead,
        'precision' => ini_get('precision'),
        'opcache_validate_timestamps' => ini_get('opcache.validate_timestamps'),
        'chdir_inc_1' => $chdirInc1,
        'chdir_inc_2' => $chdirInc2,
        'use_path_inc_wins' => $usePathIncWins,
        'inc_host_before_vfs' => $incHostBeforeVfs,
        'inc_empty_host_then_vfs' => $incEmptyHostThenVfs,
        'op_enabled' => $opEnabled,
        'op_has_worker' => in_array('/app/worker.php', $opScripts, true),
        'op_has_helper' => in_array('/app/src/helper.php', $opScripts, true),
        'op_hits' => $opHits,
        'jit_supported' => $jitSupported,
        'jit_enabled' => $jitEnabled,
    ];

    $ex->writeHead(200, ['content-type' => ['application/json']]);
    $ex->writeBody(json_encode($payload, JSON_THROW_ON_ERROR));
}
