<?php
$handler = static function (): void {
	header('Content-Type: text/plain');
	$ok = @session_start();
	echo $ok ? 'started' : 'disabled';
};
while (\Rapira\handle_request($handler)) {
}
