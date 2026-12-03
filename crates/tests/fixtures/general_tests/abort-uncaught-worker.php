<?php
class TrackAbortUncaught
{
	public static int $shutdownRan = 0;
}
$waitRelease = static function (): void {
	$gate = (string) getenv('RAPIRA_TEST_GATE');
	$deadline = microtime(true) + 10.0;
	while (!file_exists($gate) && microtime(true) < $deadline) {
		usleep(5000);
	}
};
$handler = static function () use ($waitRelease): void {
	header('Content-Type: text/plain');
	$mode = $_GET['mode'] ?? 'probe';
	if ($mode === 'probe') {
		echo 'ok shutdown=', TrackAbortUncaught::$shutdownRan;
		return;
	}
	if ($mode === 'throw') {
		register_shutdown_function(static function (): void {
			TrackAbortUncaught::$shutdownRan++;
		});
		\Rapira\log('held');
		$waitRelease();
		throw new \RuntimeException('handler boom');
	}
	if ($mode === 'bailout_shutdown_throw') {
		register_shutdown_function(static function (): void {
			throw new \RuntimeException('shutdown boom');
		});
		\Rapira\log('held');
		$waitRelease();
		trigger_error('handler fatal', E_USER_ERROR);
	}
};
while (\Rapira\handle_request($handler)) {
}
