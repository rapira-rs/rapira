<?php
$handler = static function (): void {
	if (($_SERVER['REQUEST_URI'] ?? '/') === '/teardown') {
		$inner = new class {
			public function __destruct() {
				try {
					request_parse_body();
				} catch (RequestParseBodyException) {
				}
			}
		};
		$outer = new class($inner) {
			public function __construct(private object $inner) {}
			public function __destruct() {
				throw new class($this->inner) extends RuntimeException {
					public function __construct(public object $inner) {
						parent::__construct('teardown');
					}
				};
			}
		};
		header_register_callback(static function () use ($outer): void {
			spl_object_id($outer);
		});
		ob_start(static function (string $buf): string {
			throw new RuntimeException('ob');
		});
		return;
	}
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
