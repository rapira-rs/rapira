<?php
class TrackAbortUncaught
{
	public static int $shutdownRan = 0;
}
$handler = static function (): void {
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
		usleep(300000);
		throw new \RuntimeException('handler boom');
	}
	if ($mode === 'bailout_shutdown_throw') {
		register_shutdown_function(static function (): void {
			throw new \RuntimeException('shutdown boom');
		});
		\Rapira\log('held');
		usleep(300000);
		trigger_error('handler fatal', E_USER_ERROR);
	}
};
while (\Rapira\handle_request($handler)) {
}
