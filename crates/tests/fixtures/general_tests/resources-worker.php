<?php
$handler = static function (): void {
	$input = fopen('php://input', 'r');
	for ($i = 0; $i < 2; ++$i) {
		try {
			request_parse_body();
		} catch (RequestParseBodyException) {
			// PHP buffers a text/plain POST before it rejects the type.
		}
	}
	header('Content-Type: text/plain');
	echo stream_get_contents($input), ':', file_get_contents('php://input'), ':';
	echo "streams=", count(get_resources('stream'));
};
while (\Rapira\handle_request($handler)) {
	gc_collect_cycles();
}
