<?php

declare(strict_types=1);

$label = ripht_state_label();
$unrelated = ripht_state_unrelated();
$dropsDuring = ripht_state_drops();
$panic = ripht_state_panic();
$labelAfterPanic = ripht_state_label();

echo json_encode([
    'label' => $label,
    'unrelated' => $unrelated,
    'drops_during' => $dropsDuring,
    'panic' => $panic,
    'label_after_panic' => $labelAfterPanic,
]);
