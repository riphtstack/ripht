<?php

declare(strict_types=1);

namespace Tally;

use RuntimeException;

use function getenv;
use function getmypid;
use function implode;
use function ripht_fd_read;
use function ripht_fd_write;
use function ripht_process_reap;
use function ripht_process_run;

/**
 * Prints each receipt in a PHP process of its own.
 */
final class ReceiptPrinter
{
    private function __construct()
    {
    }

    public static function receiptFor(Invoice $invoice): string
    {
        $printer = ripht_process_run();
        if (!isset($printer['handle'])) {
            throw new RuntimeException("No receipt printer started: {$printer['reason']}");
        }

        ripht_fd_write($printer['handle'], (string) $invoice->number);
        $receipt = '';
        do {
            $part = ripht_fd_read($printer['handle'], 4_096)['data'] ?? '';
            $receipt .= $part;
        } while ($part !== '');
        ripht_process_reap($printer['pid']);

        return $receipt;
    }

    /**
     * Runs in the child: reads an invoice's number and responds with its receipt.
     */
    public static function run(): void
    {
        $worker = (int) getenv('RIPHT_CHILD_HANDLE');
        $invoice = Invoice::numbered((int) ripht_fd_read($worker, 32)['data']);
        $printer = getmypid();

        ripht_fd_write($worker, implode("\n", [
            "Receipt {$invoice->number}",
            "{$invoice->customer} paid {$invoice->total()}.",
            "Printed by process {$printer}",
            '',
        ]));
    }
}
