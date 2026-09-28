<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Contract\Console;
use Ripht\Console\Contract\Element;
use Ripht\Console\Contract\Prompt;
use Ripht\Console\Contract\TerminalEvent;
use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Render\Tree as TreeElement;
use Ripht\Console\Render\TreeNode;
use Ripht\Console\Terminal\KeyCode;
use Ripht\Console\Terminal\KeyEvent;
use Ripht\Contract\Context;

/**
 * A tree-navigation prompt. Arrow keys move the cursor over the visible rows; Right/Space expands a
 * branch, Left collapses it; Enter returns the active node's value `T`; Ctrl-C aborts.
 *
 * The prompt flattens the tree to the currently-visible rows each frame (honoring the expanded set),
 * hands the engine reified `TreeNode`s, and keeps expand/collapse + cursor in {@see TreeState}. The
 * reducer is pure — it takes the visible rows' ids + expandability, so navigation and expand/collapse
 * are testable without a terminal.
 *
 * @template T
 * @implements Prompt<T>
 */
final class Tree implements Prompt
{
    /** @var list<TreeItem<T>> */
    private readonly array $items;

    /** @param list<TreeItem<T>> $items */
    public function __construct(
        private readonly Console $console,
        array $items,
    ) {
        $this->items = $items;
    }

    /**
     * @param  list<TreeItem<T2>> $items
     * @return self<T2>
     *
     * @template T2
     */
    public static function fromEnv(mixed $carried, array $items): self
    {
        if (!$carried instanceof Console) {
            throw ConsoleFault::noConsole();
        }

        return new self($carried, $items);
    }

    /** @return T */
    public function run(Context $ctx): mixed
    {
        $this->console->enterRaw();

        try {
            $events = $this->console->events($ctx);
            $state = new TreeState();

            while (true) {
                $rows = $this->flatten($this->items, $state->expanded);
                $this->console->render($this->view($rows, $state->cursor));

                $descriptors = array_map(
                    static fn (array $row): array => ['id' => $row['id'], 'expandable' => $row['expandable']],
                    $rows,
                );
                $state = self::reduce($state, $events->receive(), $descriptors);

                if ($state->submitted) {
                    if (!isset($rows[$state->cursor])) {
                        throw new ConsoleFault('tree submitted with no active node');
                    }

                    return $rows[$state->cursor]['value'];
                }
                if ($state->aborted) {
                    $ctx->cancel();
                }
            }
        } finally {
            $this->console->leaveRaw();
        }
    }

    /**
     * @param list<array{node: TreeNode, id: string, expandable: bool, value: T}> $rows
     */
    private function view(array $rows, int $cursor): Element
    {
        return new TreeElement(array_map(static fn (array $row): TreeNode => $row['node'], $rows), $cursor);
    }

    /**
     * Flatten the tree to its currently-visible rows: a node appears when every ancestor is expanded.
     * Each row carries the reified {@see TreeNode} the engine draws plus the id/expandability/value the
     * reducer and the selection need.
     *
     * @param  list<TreeItem<T>> $items
     * @param  list<string>      $expanded
     * @return list<array{node: TreeNode, id: string, expandable: bool, value: T}>
     */
    private function flatten(array $items, array $expanded, int $depth = 0, string $prefix = ''): array
    {
        $rows = [];
        foreach ($items as $index => $item) {
            $id = $prefix === '' ? (string) $index : $prefix . '.' . $index;
            $expandable = $item->children !== [];
            $isExpanded = $expandable && in_array($id, $expanded, true);

            $rows[] = [
                'node' => new TreeNode($item->label, $depth, $expandable, $isExpanded),
                'id' => $id,
                'expandable' => $expandable,
                'value' => $item->value,
            ];
            if ($isExpanded) {
                foreach ($this->flatten($item->children, $expanded, $depth + 1, $id) as $child) {
                    $rows[] = $child;
                }
            }
        }

        return $rows;
    }

    /**
     * The pure reducer. `$rows` are the visible rows' ids + expandability, so cursor movement and
     * expand/collapse resolve without a terminal.
     *
     * @param list<array{id: string, expandable: bool}> $rows
     */
    public static function reduce(TreeState $state, TerminalEvent $event, array $rows): TreeState
    {
        if (!$event instanceof KeyEvent) {
            return $state;
        }
        if ($event->ctrl && $event->char === 'c') {
            return new TreeState($state->cursor, $state->expanded, aborted: true);
        }

        $count = count($rows);
        $active = $rows[$state->cursor] ?? null;

        return match (true) {
            $event->code === KeyCode::Enter => new TreeState($state->cursor, $state->expanded, submitted: true),
            $event->code === KeyCode::Up => new TreeState(max(0, $state->cursor - 1), $state->expanded),
            $event->code === KeyCode::Down => new TreeState(min(max(0, $count - 1), $state->cursor + 1), $state->expanded),
            $event->code === KeyCode::Right || $event->char === ' ' => self::expand($state, $active),
            $event->code === KeyCode::Left => self::collapse($state, $active),
            default => $state,
        };
    }

    /**
     * @param array{id: string, expandable: bool}|null $active
     */
    private static function expand(TreeState $state, ?array $active): TreeState
    {
        if ($active === null || !$active['expandable'] || in_array($active['id'], $state->expanded, true)) {
            return $state;
        }

        return new TreeState($state->cursor, [...$state->expanded, $active['id']]);
    }

    /**
     * @param array{id: string, expandable: bool}|null $active
     */
    private static function collapse(TreeState $state, ?array $active): TreeState
    {
        if ($active === null) {
            return $state;
        }
        $at = array_search($active['id'], $state->expanded, true);
        if ($at === false) {
            return $state;
        }
        $expanded = $state->expanded;
        array_splice($expanded, $at, 1);

        return new TreeState($state->cursor, $expanded);
    }
}
