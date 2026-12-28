<?php

declare(strict_types=1);

/**
 * CPU-bound busy loop that emits no output until after the host deadline has
 * long expired. Exercises the documented cooperative-deadline semantics: the
 * engine is not interrupted mid-computation; the deadline is observed at the
 * next output edge.
 */
$end = microtime(true) + 2.0;
while (microtime(true) < $end) {
}
echo "late output";
