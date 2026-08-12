<?php

// Proves the required-argument count Rust declares is the one PHP reports.
//
// That count does not live on the function entry. PHP overlays arginfo row 0
// with `zend_internal_function_info`, whose first field occupies the same bytes
// as the row's `name` pointer and is read as an integer. Encode it wrong and
// nothing crashes — PHP simply reports an arity nobody declared.
//
// Reflection is the surface that exposes it. Arity is NOT enforced by the VM
// for these functions: internal functions get their `ArgumentCountError` from
// `zend_parse_parameters` inside the handler, and Ripht's natives read their
// arguments directly instead. So Reflection is where a wrong count is visible,
// and it is what tooling, IDEs and `ReflectionFunction` consumers read.

$results = [];

$none = new ReflectionFunction('ripht_arity_none');
$results['none_required'] = $none->getNumberOfRequiredParameters();
$results['none_total'] = $none->getNumberOfParameters();

$two = new ReflectionFunction('ripht_arity_two');
$results['two_required'] = $two->getNumberOfRequiredParameters();
$results['two_total'] = $two->getNumberOfParameters();

// The handlers must still run and return, so a metadata fix cannot have been
// bought by breaking the call path.
$results['none_returns'] = ripht_arity_none();
$results['two_returns'] = ripht_arity_two('a', 'b');

echo json_encode($results), "\n";
