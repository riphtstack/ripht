<?php

declare(strict_types=1);

use Tally\Invoice;
use Tally\ReceiptPrinter;

require __DIR__ . '/../vendor/autoload.php';

register_shutdown_function(static function (): void {
    if (http_response_code() === 500) {
        echo "This page failed. Please try again later.\n";
    }
});

header('X-Tally-Worker: ' . getmypid());
header('Content-Type: text/plain');

[, $page, $number] = explode('/', $_SERVER['REQUEST_URI']) + ['', '', ''];

if ($page === 'month-end') {
    file_put_contents('php://stderr', "tally: closing the month\n");
    $cents = 0;
    foreach (range(1_001, 1_010) as $number) {
        $cents += Invoice::numbered($number)->cents;
        usleep(100_000);
    }
    printf("The month closed at %.2f.\n", $cents / 100);
    return;
}

if (preg_match('/^[1-9]\d{3}$/D', $number) !== 1) {
    http_response_code(404);
    echo "Try /invoices/1001, /receipts/1001 or /month-end.\n";
    return;
}

$invoice = Invoice::numbered((int) $number);
if ($page === 'receipts') {
    echo ReceiptPrinter::receiptFor($invoice);
    return;
}

header('Content-Type: application/json');
echo json_encode([
    'number' => $invoice->number,
    'customer' => $invoice->customer,
    'total' => $invoice->total(),
], JSON_THROW_ON_ERROR), "\n";
