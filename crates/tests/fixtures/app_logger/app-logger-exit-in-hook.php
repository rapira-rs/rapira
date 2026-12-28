<?php

declare(strict_types=1);

$marker = $_GET['marker'] ?? '';

$obj = new class ($marker) {
    private string $marker;

    public function __construct(string $marker)
    {
        $this->marker = $marker;
    }

    public string $first {
        get {
            echo 'exiting-in-hook';
            exit(0);
        }
    }

    public string $second {
        get {
            if ($this->marker !== '') {
                file_put_contents($this->marker, 'ran-second-hook');
            }
            return 'second-value';
        }
    }
};

\Rapira\log('must-not-emit', \Rapira\LogLevel::Error, ['item' => $obj]);
echo 'after-log';
