<?php

declare(strict_types=1);

/**
 * Sends the response, finalizes it early via fastcgi_finish_request(), then
 * keeps working. Post-finish output is discarded by contract; the host
 * observes the continuation as ExecutionReport::post_finish_duration.
 */
header('X-Early-Finish: yes');
echo "response body, delivered before the finish\n";

$finished = fastcgi_finish_request();

usleep(150000);
echo "this output is after the finish and is discarded";
