<?php
function shutdown_inner(): void
{
	trigger_error('shutdown boom', E_USER_ERROR);
}
function inner(): void
{
	if (($_GET['mode'] ?? '') === 'double_fatal') {
		register_shutdown_function(static function (): void {
			shutdown_inner();
		});
		trigger_error('handler boom', E_USER_ERROR);
	}
}
function outer(): void
{
	inner();
}
$handler = static function (): void {
	if (!extension_loaded('zend_test')) {
		echo 'skip';
		return;
	}
	outer();
	echo 'ok';
};
while (\Rapira\handle_request($handler)) {
}
