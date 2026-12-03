<?php
$baseline = count(get_resources('stream'));
$leaked = null;
$handler = static function () use (&$leaked): void {
	header('Content-Type: text/plain');
	if (($_GET['probe'] ?? '') === '1') {
		echo 'leaked=', (string) ($leaked ?? -1);
		return;
	}
	echo 'len=', strlen(file_get_contents('php://input'));
};
while (\Rapira\handle_request($handler)) {
	if ($leaked === null) {
		$leaked = count(get_resources('stream')) - $baseline;
	}
}
