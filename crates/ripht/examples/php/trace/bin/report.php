<?php

declare(strict_types=1);

require_once __DIR__ . '/../src/Internal/Format.php';
require_once __DIR__ . '/../src/Pricing.php';
require_once __DIR__ . '/../src/Checkout.php';

use Acme\TraceDemo\Checkout;
use Acme\TraceDemo\LineItem;
use Acme\TraceDemo\Pricing;

$db = new PDO('sqlite::memory:');
$db->setAttribute(PDO::ATTR_ERRMODE, PDO::ERRMODE_EXCEPTION);
$db->exec('CREATE TABLE catalog (sku TEXT PRIMARY KEY, unit_cents INTEGER NOT NULL)');
$db->exec("INSERT INTO catalog VALUES ('pump-400', 12500), ('valve-20', 4200)");

$checkout = new Checkout(new Pricing($db));

echo $checkout->submit(new LineItem('pump-400', 2)), "\n";

$fiber = new Fiber(static fn (): string => $checkout->submit(new LineItem('valve-20', 3)));
$fiber->start();
echo $fiber->getReturn(), "\n";
