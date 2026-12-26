<?php
// SQLvanta HTTP tunnel.
//
// Lets SQLvanta reach the one database named below through this web server,
// when the database's port is closed to the outside. Upload this file and use
// its https:// address in the connection's HTTP page.
//
// Keep the key secret: whoever has it can reach that database (and still needs
// a database user and password). To withdraw it, delete this file or change
// the key. PHP 7.4 or later.

// ---- Settings ---------------------------------------------------------------

// The same long random key as in SQLvanta.
const SQLVANTA_KEY = 'PUT-THE-KEY-HERE';
// The only database this script connects to, as seen from this web server.
// SQLvanta's connection must name the same host and port.
const DB_HOST = 'localhost';
const DB_PORT = 3306;
// Path of the database's Unix socket, to use it instead of TCP (else empty).
const DB_SOCKET = '';
// Connections at once. Each one holds a PHP process while it is open.
const MAX_SESSIONS = 16;
// A folder PHP may write to, not under the web root. Empty = the system's
// temporary folder.
const STATE_DIR = '';

// ---- Script -----------------------------------------------------------------

const MAX_BODY = 1100000;
const CLOCK_SKEW = 300;
const KEEPALIVE = 10;
// Apache in front of PHP-FPM holds back the last few kilobytes it was given.
// Filler after them gets them through.
const PADDING = 8192;

error_reporting(0);
ini_set('display_errors', '0');

// Every refusal looks the same.
function sv_refuse()
{
    http_response_code(403);
    header('Content-Type: text/plain');
    header('Cache-Control: no-store');
    header('Content-Length: 8');
    echo "refused\n";
    exit;
}

// The answer to a request that proved it has the key.
function sv_answer($text)
{
    $body = 'SQLVANTA ' . $text . "\n";
    header('Content-Type: text/plain');
    header('Cache-Control: no-store');
    header('Content-Length: ' . strlen($body));
    echo $body;
    exit;
}

// One piece of the long answer of "open".
function sv_send($type, $data = '')
{
    echo $type, pack('N', strlen($data)), $data;
    flush();
    if (connection_aborted()) {
        exit;
    }
}

// Whether this server holds data back: mod_php and nginx do not.
function sv_holds_back()
{
    $server = isset($_SERVER['SERVER_SOFTWARE']) ? $_SERVER['SERVER_SOFTWARE'] : '';
    return PHP_SAPI !== 'apache2handler' && stripos($server, 'nginx') === false;
}

function sv_stop($code)
{
    sv_send('E', $code);
    exit;
}

// The parts of a request, or null unless its signature is right.
function sv_parse($body)
{
    $end = strpos($body, "\n");
    if ($end === false || $end > 600) {
        return null;
    }
    $parts = explode(' ', substr($body, 0, $end));
    if (count($parts) !== 7 || $parts[0] !== 'SQLVANTA1') {
        return null;
    }
    list(, $op, $sid, $seq, $ts, $target, $mac) = $parts;
    $payload = (string) substr($body, $end + 1);
    $signed = implode(' ', array_slice($parts, 0, 6)) . "\n" . $payload;
    if (!hash_equals(hash_hmac('sha256', $signed, SQLVANTA_KEY), $mac)) {
        return null;
    }
    if (!preg_match('/^[0-9a-f]{32}$/D', $sid) || !preg_match('/^\d{1,12}$/D', $seq) || !preg_match('/^\d{1,12}$/D', $ts)) {
        return null;
    }
    return ['op' => $op, 'sid' => $sid, 'seq' => (int) $seq, 'ts' => (int) $ts, 'target' => $target, 'data' => $payload];
}

// A folder of our own for session files, or null.
function sv_state_dir()
{
    $base = STATE_DIR !== '' ? STATE_DIR : sys_get_temp_dir();
    $dir = $base . '/sqlvanta-' . substr(hash_hmac('sha256', 'state ' . __FILE__, SQLVANTA_KEY), 0, 32);
    if (!is_dir($dir)) {
        @mkdir($dir, 0700);
    }
    clearstatcache();
    if (!is_dir($dir) || is_link($dir) || !is_writable($dir)) {
        return null;
    }
    // On a shared computer nobody else may have made it first.
    if (function_exists('posix_geteuid') && fileowner($dir) !== posix_geteuid()) {
        return null;
    }
    return $dir;
}

// Remember a session id; false if it was used before.
function sv_first_use($dir, $sid)
{
    $old = time() - 2 * CLOCK_SKEW - 60;
    foreach ((array) glob($dir . '/n-*') as $file) {
        if (@filemtime($file) < $old) {
            @unlink($file);
        }
    }
    $file = @fopen($dir . '/n-' . $sid, 'x');
    if (!$file) {
        return false;
    }
    fclose($file);
    return true;
}

// Sessions that are alive: each holds a lock on its file.
function sv_live_sessions($dir)
{
    $live = 0;
    foreach ((array) glob($dir . '/p-*') as $path) {
        $file = @fopen($path, 'r');
        if (!$file) {
            continue;
        }
        if (flock($file, LOCK_EX | LOCK_NB)) {
            @unlink($path);
        } else {
            $live++;
        }
        fclose($file);
    }
    return $live;
}

function sv_connect_database()
{
    $host = strpos(DB_HOST, ':') === false ? DB_HOST : '[' . DB_HOST . ']';
    $address = DB_SOCKET !== '' ? 'unix://' . DB_SOCKET : 'tcp://' . $host . ':' . DB_PORT;
    $db = @stream_socket_client($address, $errno, $errstr, 10);
    return $db ?: null;
}

function sv_read_exact($stream, $length)
{
    $data = '';
    while (strlen($data) < $length) {
        $more = fread($stream, $length - strlen($data));
        if ($more === false || $more === '') {
            return null;
        }
        $data .= $more;
    }
    return $data;
}

// This session's file, locked. Another request that is counting sessions may
// take it for a dead one before the lock is held, and delete it: then again.
function sv_session_file($path)
{
    for ($try = 0; $try < 5; $try++) {
        $file = @fopen($path, 'x');
        if (!$file || !flock($file, LOCK_EX)) {
            return null;
        }
        clearstatcache();
        if (file_exists($path)) {
            return $file;
        }
        fclose($file);
    }
    return null;
}

// The long request: relays the database to the client until either side ends.
function sv_relay($dir, $sid, $db)
{
    $server = function_exists('stream_socket_server') ? @stream_socket_server('tcp://127.0.0.1:0') : false;
    $path = $dir . '/p-' . $sid;
    $session = $server ? sv_session_file($path) : null;
    if (!$session) {
        sv_stop('setup');
    }
    register_shutdown_function(function () use ($path) {
        @unlink($path);
    });
    $name = stream_socket_get_name($server, false);
    fwrite($session, substr($name, strrpos($name, ':') + 1));
    fflush($session);

    stream_set_blocking($db, false);
    stream_set_read_buffer($db, 0);
    stream_set_chunk_size($db, 65536);
    sv_send('R');
    $pad = sv_holds_back() ? str_repeat(' ', PADDING) : '';
    // Something was sent that may still be held back.
    $held = $pad !== '';

    $next = 1;
    $pending = '';
    $waiting = null;
    $sent = time();
    while (true) {
        // While an upload is being written, the next one waits to be accepted.
        $read = $waiting ? [$db] : [$db, $server];
        $write = $pending !== '' ? [$db] : [];
        $except = null;
        $ready = @stream_select($read, $write, $except, $held ? 0 : 5);
        if ($ready === false) {
            break;
        }
        // Filler once the database has nothing more for now.
        if ($held && !in_array($db, $read, true)) {
            sv_send('K', $pad);
            $held = false;
        }
        if (in_array($db, $read, true)) {
            $data = fread($db, 65536);
            if ($data !== false && $data !== '') {
                sv_send('D', $data);
                $sent = time();
                $held = $pad !== '';
            } elseif ($data === false || feof($db)) {
                sv_send('C');
                break;
            }
        }
        if ($write) {
            $written = @fwrite($db, substr($pending, 0, 65536));
            if ($written === false) {
                sv_send('C');
                break;
            }
            $pending = (string) substr($pending, $written);
        }
        if (in_array($server, $read, true)) {
            $request = sv_accept($server, $sid, $next, $client);
            if ($request !== null) {
                $next++;
                if ($request['op'] === 'close') {
                    fwrite($client, "ok\n");
                    fclose($client);
                    break;
                }
                $pending .= $request['data'];
                $waiting = $client;
            }
        }
        // The client learns that a piece has reached the database.
        if ($waiting && $pending === '') {
            @fwrite($waiting, "ok\n");
            fclose($waiting);
            $waiting = null;
        }
        if (time() - $sent >= KEEPALIVE) {
            sv_send('K');
            $sent = time();
            $held = $pad !== '';
        }
    }
    if ($waiting) {
        @fwrite($waiting, "gone\n");
    }
    fclose($db);
}

// One upload handed over by another request, on this computer only.
function sv_accept($server, $sid, $next, &$client)
{
    $client = @stream_socket_accept($server, 0);
    if (!$client) {
        return null;
    }
    stream_set_timeout($client, 2);
    $line = (string) fgets($client, 40);
    if (preg_match('/^([0-9a-f]{32})\n$/D', $line, $m)) {
        // Proof to the sender that this is the relay.
        fwrite($client, hash_hmac('sha256', 'relay ' . $m[1], SQLVANTA_KEY) . "\n");
        $length = (int) fgets($client, 16);
        if ($length > 0 && $length <= MAX_BODY) {
            $body = sv_read_exact($client, $length);
            $request = $body === null ? null : sv_parse($body);
            if ($request && $request['sid'] === $sid && $request['seq'] === $next
                && ($request['op'] === 'up' || $request['op'] === 'close')) {
                return $request;
            }
            @fwrite($client, "no\n");
        }
    }
    fclose($client);
    return null;
}

// A short request: give the upload to the session's relay.
function sv_forward($dir, $sid, $body)
{
    $port = (int) @file_get_contents($dir . '/p-' . $sid);
    $relay = $port > 0 ? @stream_socket_client('tcp://127.0.0.1:' . $port, $errno, $errstr, 5) : false;
    if (!$relay) {
        sv_answer('error gone');
    }
    stream_set_timeout($relay, 90);
    $challenge = bin2hex(random_bytes(16));
    fwrite($relay, $challenge . "\n");
    $proof = rtrim((string) fgets($relay, 80), "\n");
    if (!hash_equals(hash_hmac('sha256', 'relay ' . $challenge, SQLVANTA_KEY), $proof)) {
        sv_answer('error gone');
    }
    $data = strlen($body) . "\n" . $body;
    while ($data !== '') {
        $written = @fwrite($relay, $data);
        if (!$written) {
            sv_answer('error gone');
        }
        $data = (string) substr($data, $written);
    }
    $reply = rtrim((string) fgets($relay, 16), "\n");
    if ($reply === 'no') {
        sv_refuse();
    }
    sv_answer($reply === 'ok' ? 'ok' : 'error gone');
}

function sv_main()
{
    if (strlen(SQLVANTA_KEY) < 32 || !isset($_SERVER['REQUEST_METHOD']) || $_SERVER['REQUEST_METHOD'] !== 'POST') {
        sv_refuse();
    }
    $body = (string) file_get_contents('php://input', false, null, 0, MAX_BODY + 1);
    $request = strlen($body) <= MAX_BODY ? sv_parse($body) : null;
    if (!$request || abs(time() - $request['ts']) > CLOCK_SKEW) {
        sv_refuse();
    }
    $op = $request['op'];
    $sid = $request['sid'];
    if ($op === 'up' || $op === 'close') {
        set_time_limit(120);
        $dir = sv_state_dir();
        if ($dir === null) {
            sv_answer('error gone');
        }
        sv_forward($dir, $sid, $body);
    }
    if (($op !== 'open' && $op !== 'test') || $request['seq'] !== 0 || $request['data'] !== '') {
        sv_refuse();
    }
    $dir = sv_state_dir();
    if ($dir !== null && !sv_first_use($dir, $sid)) {
        sv_refuse();
    }
    $allowed = strcasecmp($request['target'], DB_HOST . ':' . DB_PORT) === 0;

    if ($op === 'test') {
        if (!$allowed) {
            sv_answer('error target');
        }
        if ($dir === null || !function_exists('stream_socket_server') || !@stream_socket_server('tcp://127.0.0.1:0')) {
            sv_answer('error setup');
        }
        if (sv_live_sessions($dir) >= MAX_SESSIONS) {
            sv_answer('error busy');
        }
        $db = sv_connect_database();
        if (!$db) {
            sv_answer('error unreachable');
        }
        fclose($db);
        sv_answer('ok');
    }

    // Send each piece at once: no buffering or compression on the way.
    set_time_limit(0);
    ignore_user_abort(false);
    @ini_set('zlib.output_compression', '0');
    if (function_exists('apache_setenv')) {
        @apache_setenv('no-gzip', '1');
    }
    while (ob_get_level() > 0 && @ob_end_clean()) {
    }
    header('Content-Type: application/octet-stream');
    header('Cache-Control: no-store, no-transform');
    header('X-Accel-Buffering: no');

    if (!$allowed) {
        sv_stop('target');
    }
    if ($dir === null) {
        sv_stop('setup');
    }
    if (sv_live_sessions($dir) >= MAX_SESSIONS) {
        sv_stop('busy');
    }
    $db = sv_connect_database();
    if (!$db) {
        sv_stop('unreachable');
    }
    sv_relay($dir, $sid, $db);
}

sv_main();
