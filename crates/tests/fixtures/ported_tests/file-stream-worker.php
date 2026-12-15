<?php
$path = tempnam(sys_get_temp_dir(), 'rapira-fs');
file_put_contents($path, 'word1word2word3');
$fileStream = fopen($path, 'r');
$previous = fopen('php://input', 'r');
$handler = static function () use ($fileStream, &$previous): void {
	$current = fopen('php://input', 'r');
	if (!rewind($previous)) {
		throw new RuntimeException('Cannot rewind the previous input');
	}
	echo fread($fileStream, 5), ':', stream_get_contents($previous);
	$previous = $current;
};
while (\Rapira\handle_request($handler)) {
	gc_collect_cycles();
}
fclose($fileStream);
unlink($path);
