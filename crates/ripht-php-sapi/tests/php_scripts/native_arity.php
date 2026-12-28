<?php

declare(strict_types=1);

/**
 * Proves the required-argument count Rust declares is the one PHP reports.
 *
 * That count does not live on the function entry. PHP overlays arginfo row 0
 * with `zend_internal_function_info`, whose first field occupies the same bytes
 * as the row's `name` pointer and is read as an integer. Encode it wrong and
 * nothing crashes — PHP simply reports an arity nobody declared.
 *
 * Reflection exposes the metadata. Ripht handlers enforce the same exact count
 * before touching arguments or invoking a side effect because they read their
 * arguments directly instead of calling zend_parse_parameters.
 */

$results = [];

$none = new ReflectionFunction('ripht_arity_none');
$results['none_required'] = $none->getNumberOfRequiredParameters();
$results['none_total'] = $none->getNumberOfParameters();

$two = new ReflectionFunction('ripht_arity_two');
$results['two_required'] = $two->getNumberOfRequiredParameters();
$results['two_total'] = $two->getNumberOfParameters();

// Handlers must still run and return their values after arity checks.
$results['none_returns'] = ripht_arity_none();
$results['two_returns'] = ripht_arity_two('a', 'b');
$results['none_extra_returns'] = ripht_arity_none('extra');
$results['two_extra_returns'] = ripht_arity_two('a', 'b', 'extra');

// An extra argument throws and must not finish the active response; the JSON below proves it stayed open.
try {
    $results['finish_extra_throws'] = fastcgi_finish_request('extra');
} catch (ArgumentCountError $error) {
    $results['finish_extra_throws'] = $error::class;
}

echo json_encode($results), "\n";
