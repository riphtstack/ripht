<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

/**
 * The shared filter used by {@see Select} and {@see MultiSelect}: a case-insensitive substring match
 * over choice labels, returning the surviving indices in order. Keeping it here means the reducer, the
 * view, and the value-mapping all narrow the list identically — a single definition of "what matches".
 */
final class Filtering
{
    /**
     * @param  list<string> $labels
     * @return list<int>    the indices of `$labels` that match `$filter`, in order
     */
    public static function matches(array $labels, string $filter): array
    {
        if ($filter === '') {
            return array_keys($labels);
        }
        $needle = mb_strtolower($filter, 'UTF-8');
        $indices = [];
        foreach ($labels as $index => $label) {
            if (str_contains(mb_strtolower($label, 'UTF-8'), $needle)) {
                $indices[] = $index;
            }
        }

        return $indices;
    }
}
