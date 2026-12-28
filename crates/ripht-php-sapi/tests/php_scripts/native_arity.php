<?php

declare(strict_types=1);

// The argument counts PHP reports for native functions, and what the functions
// do with extra arguments.
$results = [];

$none = new ReflectionFunction('ripht_arity_none');
$results['none_required'] = $none->getNumberOfRequiredParameters();
$results['none_total'] = $none->getNumberOfParameters();

$two = new ReflectionFunction('ripht_arity_two');
$results['two_required'] = $two->getNumberOfRequiredParameters();
$results['two_total'] = $two->getNumberOfParameters();

$results['none_returns'] = ripht_arity_none();
$results['two_returns'] = ripht_arity_two('a', 'b');
$results['none_extra_returns'] = ripht_arity_none('extra');
$results['two_extra_returns'] = ripht_arity_two('a', 'b', 'extra');

// An extra argument throws, as php-fpm's does. If it finished the response all
// the same, the JSON below would not arrive.
try {
    $results['finish_extra_throws'] = fastcgi_finish_request('extra');
} catch (ArgumentCountError $error) {
    $results['finish_extra_throws'] = $error::class;
}

echo json_encode($results), "\n";
