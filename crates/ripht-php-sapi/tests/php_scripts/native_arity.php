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

// An extra argument throws, as in PHP's own functions. If `fastcgi_finish_request()`
// finished the response all the same, the JSON below would not arrive.
$extra = [
    'none_extra' => static fn () => ripht_arity_none('extra'),
    'two_extra' => static fn () => ripht_arity_two('a', 'b', 'extra'),
    'finish_extra' => static fn () => fastcgi_finish_request('extra'),
];
foreach ($extra as $name => $call) {
    try {
        $results[$name] = $call();
    } catch (ArgumentCountError $error) {
        $results[$name] = $error::class;
    }
}

echo json_encode($results, JSON_THROW_ON_ERROR), "\n";
