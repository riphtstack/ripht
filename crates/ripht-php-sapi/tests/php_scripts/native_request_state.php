<?php

$label = ripht_state_label();
$unrelated = ripht_state_unrelated();
$drops_during = ripht_state_drops();
$panic = ripht_state_panic();
$label_after_panic = ripht_state_label();

echo json_encode([
    'label' => $label,
    'unrelated' => $unrelated,
    'drops_during' => $drops_during,
    'panic' => $panic,
    'label_after_panic' => $label_after_panic,
]);
