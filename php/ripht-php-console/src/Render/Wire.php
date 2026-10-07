<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;
use Ripht\Console\Exception\InvalidArgument;
use Ripht\Console\Exception\LogicFault;
use Ripht\Console\Validation;

/**
 * Encodes an {@see Element} tree into the versioned render-intent wire value the Rust engine decodes.
 *
 * The shape mirrors the Rust decoder 1:1: a top-level `{v, elements}` envelope, each element an assoc
 * keyed by its `kind` (the backed {@see ElementKind} token) plus its reified state; enums travel as
 * their lowercase `->value`. The engine reads it destructively and refuses unknown keys, so this is
 * the single source of truth for the field names — PHP never hand-crafts a wire array elsewhere.
 *
 * Versioned (`v`): the engine refuses a version it does not know, as a value (a rendered diagnostic),
 * never a crash (§10).
 */
final class Wire
{
    /** The render-intent wire version the engine is expected to accept. */
    public const int VERSION = 3;

    /**
     * @param  list<Element> $elements
     * @return array{v: int, elements: list<array<string, mixed>>}
     */
    public static function encode(array $elements): array
    {
        $elements = Validation::instances('elements', $elements, Element::class);

        return [
            'v' => self::VERSION,
            'elements' => array_map(self::element(...), $elements),
        ];
    }

    /** @return array<string, mixed> */
    private static function element(Element $element, int $layoutDepth = 0): array
    {
        $kind = $element->kind->value;

        if ($element instanceof Layout && $layoutDepth >= 16) {
            throw InvalidArgument::value('layout', 'must not exceed 16 nested layouts');
        }

        return match (true) {
            $element instanceof Heading => ['kind' => $kind, 'text' => $element->text, 'level' => $element->level->value],
            $element instanceof Facts => [
                'kind' => $kind,
                'title' => $element->title,
                'rows' => array_map(
                    static fn (array $row): array => ['key' => $row[0], 'value' => self::text($row[1])],
                    $element->rows,
                ),
            ],
            $element instanceof Table => [
                'kind' => $kind,
                'columns' => array_map(
                    static fn (Column $column): array => ['label' => $column->label, 'align' => $column->align->value],
                    $element->columns,
                ),
                'rows' => array_map(
                    static fn (array $cells): array => array_map(self::text(...), $cells),
                    $element->rows,
                ),
                'hidden' => $element->hidden,
            ],
            $element instanceof Status => [
                'kind' => $kind,
                'tone' => $element->tone->value,
                'subject' => $element->subject,
                'detail' => $element->detail,
                'emphasis' => $element->emphasis->value,
            ],
            $element instanceof Listing => [
                'kind' => $kind,
                'title' => $element->title,
                'items' => array_map(self::text(...), $element->items),
                'hidden' => $element->hidden,
            ],
            $element instanceof Child => ['kind' => $kind, 'text' => self::text($element->text)],
            $element instanceof Line => ['kind' => $kind, 'text' => self::text($element->text)],
            $element instanceof Rule => [
                'kind' => $kind,
                'status' => $element->status === null ? null : [
                    'tone' => $element->status->tone->value,
                    'subject' => $element->status->subject,
                    'detail' => $element->status->detail,
                ],
            ],
            $element instanceof Message => ['kind' => $kind, 'tone' => $element->tone->value, 'text' => $element->text, 'hint' => $element->hint],
            $element instanceof Spinner => ['kind' => $kind, 'message' => $element->message],
            $element instanceof Progress => ['kind' => $kind, 'message' => $element->message, 'ratio' => $element->ratio],
            $element instanceof InputField => [
                'kind' => $kind,
                'label' => $element->label,
                'value' => $element->mask
                    ? str_repeat('*', mb_strlen($element->value, 'UTF-8'))
                    : $element->value,
                'cursor' => $element->cursor,
                'mask' => $element->mask,
            ],
            $element instanceof Confirm => ['kind' => $kind, 'label' => $element->label, 'value' => $element->value],
            $element instanceof ChoiceList => ['kind' => $kind, 'label' => $element->label, 'items' => $element->items, 'active' => $element->active, 'filter' => $element->filter],
            $element instanceof MultiChoiceList => ['kind' => $kind, 'label' => $element->label, 'items' => $element->items, 'active' => $element->active, 'selected' => $element->selected],
            $element instanceof NumberField => ['kind' => $kind, 'label' => $element->label, 'value' => $element->value, 'min' => $element->min, 'max' => $element->max, 'step' => $element->step],
            $element instanceof PathField => ['kind' => $kind, 'label' => $element->label, 'value' => $element->value, 'cursor' => $element->cursor, 'completions' => $element->completions],
            $element instanceof Tree => [
                'kind' => $kind,
                'nodes' => array_map(
                    static fn (TreeNode $node): array => ['label' => $node->label, 'depth' => $node->depth, 'expandable' => $node->expandable, 'expanded' => $node->expanded],
                    $element->nodes,
                ),
                'cursor' => $element->cursor,
            ],
            $element instanceof Layout => [
                'kind' => $kind,
                'direction' => $element->direction->value,
                'gap' => $element->gap,
                'children' => array_map(
                    static fn (Pane $pane): array => [
                        'size' => self::size($pane->size),
                        'element' => self::element($pane->element, $layoutDepth + 1),
                    ],
                    $element->panes,
                ),
            ],
            default => throw LogicFault::element($element),
        };
    }

    /** @return array{grow: int}|array{fixed: int}|array{fit: true} */
    private static function size(Size $size): array
    {
        return match ($size->kind) {
            SizeKind::Grow => ['grow' => $size->amount],
            SizeKind::Fixed => ['fixed' => $size->amount],
            SizeKind::Fit => ['fit' => true],
        };
    }

    /** @return array{text: string, muted: bool}|array{spans: list<array{text: string, role: string}>} */
    private static function text(Text $text): array
    {
        if ($text->spans === []) {
            return ['text' => $text->text, 'muted' => $text->muted];
        }

        return ['spans' => array_map(
            static fn (Span $span): array => ['text' => $span->text, 'role' => $span->role->value],
            $text->spans,
        )];
    }
}
