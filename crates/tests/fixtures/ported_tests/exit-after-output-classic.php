<?php
echo 'complete page';
if (($_GET['flush'] ?? '1') === '1') {
    flush();
}
exit;
