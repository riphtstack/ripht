<?php

declare(strict_types=1);

namespace Ripht\Console\Tests\Architecture;

use PHPUnit\Framework\TestCase;
use Ripht\Console\Contract\Console;
use Ripht\Console\Contract\Element;
use Ripht\Console\Exception\Failure;
use Ripht\Console\Exception\InvalidArgument;
use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Prompt\Choice;
use Ripht\Console\Prompt\InputState;
use Ripht\Console\Prompt\MultiSelect;
use Ripht\Console\Prompt\MultiSelectState;
use Ripht\Console\Prompt\Number;
use Ripht\Console\Prompt\Path;
use Ripht\Console\Prompt\Progress as ProgressPrompt;
use Ripht\Console\Prompt\Select;
use Ripht\Console\Prompt\SelectState;
use Ripht\Console\Prompt\Spinner;
use Ripht\Console\Prompt\Tree;
use Ripht\Console\Prompt\TreeItem;
use Ripht\Console\Prompt\TreeState;
use Ripht\Console\Render\ChoiceList;
use Ripht\Console\Render\Column;
use Ripht\Console\Render\Confirm as ConfirmElement;
use Ripht\Console\Render\Direction;
use Ripht\Console\Render\Facts;
use Ripht\Console\Render\Heading;
use Ripht\Console\Render\InputField;
use Ripht\Console\Render\Layout;
use Ripht\Console\Render\Level;
use Ripht\Console\Render\Listing;
use Ripht\Console\Render\Message;
use Ripht\Console\Render\MultiChoiceList;
use Ripht\Console\Render\NumberField;
use Ripht\Console\Render\Pane;
use Ripht\Console\Render\PathField;
use Ripht\Console\Render\Progress;
use Ripht\Console\Render\Role;
use Ripht\Console\Render\RuleStatus;
use Ripht\Console\Render\Span;
use Ripht\Console\Render\Spinner as SpinnerElement;
use Ripht\Console\Render\Status;
use Ripht\Console\Render\Table;
use Ripht\Console\Render\Text;
use Ripht\Console\Render\Tone;
use Ripht\Console\Render\Tree as RenderTree;
use Ripht\Console\Render\TreeNode;
use Ripht\Console\Render\Wire;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Theme\Brand;
use Ripht\Console\Theme\Glyph;
use Ripht\Console\Theme\Swatch;
use Ripht\Contract\Channel;
use Ripht\Contract\Context;

final class PublicContractTest extends TestCase
{
    public function testPublicFailuresShareTheFailureMarkerAndPreserveTheirCause(): void
    {
        $cause = new \RuntimeException('cause');
        $fault = InvalidArgument::value('value', 'is invalid', $cause);

        self::assertInstanceOf(Failure::class, $fault);
        self::assertSame($cause, $fault->getPrevious());
        self::assertInstanceOf(Failure::class, ConsoleFault::closed());
    }

    public function testInvalidPublicValuesAreRejectedBeforeEncoding(): void
    {
        foreach (
            [
                static fn (): object => new Swatch(-1, 0),
                static fn (): object => new Glyph('', '_'),
                static fn (): object => new Glyph('表', '_'),
                static fn (): object => new Glyph('x', 'ab'),
                static fn (): object => new Progress('work', NAN),
                static fn (): object => new Progress('work', 2.0),
                static fn (): object => Layout::row([], gap: 1001),
                static fn (): object => new \ReflectionClass(Layout::class)->newInstance(Direction::Row, ['wrong']),
                static fn (): object => new \ReflectionClass(Facts::class)->newInstance([['label', 'wrong']]),
                static fn (): object => new Facts([["\xFF", new Text('value')]]),
                static fn (): object => new Facts([], "\xFF"),
                static fn (): object => new \ReflectionClass(Table::class)->newInstance(['wrong'], []),
                static fn (): object => new \ReflectionClass(Table::class)->newInstance([new Column('column')], [['wrong']]),
                static fn (): object => new \ReflectionClass(Listing::class)->newInstance(['wrong']),
                static fn (): object => new Listing([], "\xFF"),
                static fn (): object => new \ReflectionClass(Text::class)->newInstance('text', false, ['wrong']),
                static fn (): object => new Text("\xFF"),
                static fn (): object => new Span("\xFF", Role::Plain),
                static fn (): object => new Heading("\xFF", Level::Title),
                static fn (): object => new Message(Tone::Info, 'message', "\xFF"),
                static fn (): object => new NumberField('number', "\xFF"),
                static fn (): object => new Column("\xFF"),
                static fn (): object => new ConfirmElement("\xFF", true),
                static fn (): object => new Progress("\xFF", 0.5),
                static fn (): object => new SpinnerElement("\xFF"),
                static fn (): object => new RuleStatus(Tone::Info, 'status', "\xFF"),
                static fn (): object => new Status(Tone::Info, 'status', "\xFF"),
                static fn (): object => new TreeNode('deep', 501),
                static fn (): object => new TreeNode("\xFF", 0),
                static fn (): object => new InputField('label', "\xFF", 0, true),
                static fn (): object => new InputField('label', 'value', 6),
                static fn (): object => new ChoiceList('label', ['one'], 1),
                static fn (): object => new MultiChoiceList('label', ['one'], 0, [1]),
                static fn (): object => new PathField('label', 'value', 0, ['ok', "\xFF"]),
                static fn (): object => new RenderTree([new TreeNode('node', 0)], 1),
                fn (): object => new Number($this->console(), 'Count', step: 0.0),
                fn (): object => new Number($this->console(), 'Count', min: 2.0, max: 1.0),
                fn (): object => new Number($this->console(), 'Count', min: 1.0, default: 0.0),
                fn (): object => new Select($this->console(), 'Choice', []),
                fn (): object => new \ReflectionClass(Select::class)->newInstance($this->console(), 'Choice', ['wrong']),
                fn (): object => new MultiSelect($this->console(), 'Choice', []),
                fn (): object => new \ReflectionClass(Tree::class)->newInstance($this->console(), ['wrong']),
                static fn (): object => new Choice("\xFF", 'value'),
                static fn (): object => new \ReflectionClass(TreeItem::class)->newInstance('node', 'value', ['wrong']),
                static fn (): object => new InputState('value', -1),
                static fn (): object => new SelectState(-1),
                static fn (): object => new MultiSelectState(selected: [-1]),
                static fn (): object => new TreeState(-1),
                static fn (): object => new TreeState(expanded: ['bad.id']),
            ] as $invalid
        ) {
            try {
                $invalid();
                self::fail('invalid public value was accepted');
            } catch (InvalidArgument) {
                self::addToAssertionCount(1);
            }
        }
    }

    public function testWireRejectsAnInvalidElementListWithThePackageFailure(): void
    {
        $encode = new \ReflectionMethod(Wire::class, 'encode');

        $this->expectException(InvalidArgument::class);
        $encode->invoke(null, ['wrong']);
    }

    public function testInvalidCompleterOutputIsAConsoleArgumentFailure(): void
    {
        $path = new \ReflectionClass(Path::class)->newInstance(
            $this->console(),
            'Path',
            static fn (): string => 'wrong',
        );
        $view = new \ReflectionMethod(Path::class, 'view');

        $this->expectException(InvalidArgument::class);
        $view->invoke($path, InputState::initial());
    }

    public function testNumberClampsAnOmittedDefaultToItsBounds(): void
    {
        $default = new \ReflectionProperty(Number::class, 'default');

        self::assertSame(5.0, $default->getValue(new Number($this->console(), 'Count', min: 5.0, max: 10.0)));
        self::assertSame(-5.0, $default->getValue(new Number($this->console(), 'Count', min: -10.0, max: -5.0)));
        self::assertSame(0.0, $default->getValue(new Number($this->console(), 'Count', min: -5.0, max: 5.0)));
    }

    public function testSpinnerKeepsTheWorkFailureAndStillAttemptsCleanup(): void
    {
        $operations = new \ArrayObject();
        $console = $this->console($operations, failClear: true);
        $expected = new \RuntimeException('work failed');
        $context = $this->createStub(Context::class);

        try {
            new Spinner($console)->run(
                $context,
                'Work',
                static fn (): never => throw $expected,
            );
        } catch (\RuntimeException $fault) {
            self::assertSame($expected, $fault);
        }

        self::assertSame(['render', 'flush', 'clear', 'flush'], $operations->getArrayCopy());
    }

    public function testProgressKeepsTheWorkFailureAndStillAttemptsCleanup(): void
    {
        $operations = new \ArrayObject();
        $console = $this->console($operations, failClear: true);
        $expected = new \RuntimeException('work failed');
        $context = $this->createStub(Context::class);

        try {
            new ProgressPrompt($console)->run(
                $context,
                'Work',
                static fn (): never => throw $expected,
            );
        } catch (\RuntimeException $fault) {
            self::assertSame($expected, $fault);
        }

        self::assertSame(['render', 'flush', 'clear', 'flush'], $operations->getArrayCopy());
    }

    public function testSessionCleanupRunsEveryStepAndKeepsTheFirstFailure(): void
    {
        $cleanup = new \ReflectionMethod(DuplexConsole::class, 'cleanupSteps');
        $release = new \RuntimeException('release failed');
        $close = new \RuntimeException('close failed');
        $replay = new \RuntimeException('replay failed');

        foreach (
            [
                [$release, $close, $replay, $release],
                [null, $close, $replay, $close],
                [null, null, $replay, $replay],
            ] as [$releaseFault, $closeFault, $replayFault, $expected]
        ) {
            $operations = [];
            $step = static function (string $name, ?\Throwable $fault) use (&$operations): \Closure {
                return static function () use (&$operations, $name, $fault): void {
                    $operations[] = $name;
                    if ($fault !== null) {
                        throw $fault;
                    }
                };
            };

            try {
                $cleanup->invoke(
                    null,
                    $step('release', $releaseFault),
                    $step('close', $closeFault),
                    $step('replay', $replayFault),
                );
                self::fail('cleanup accepted a failed step');
            } catch (\RuntimeException $fault) {
                self::assertSame($expected, $fault);
            }

            self::assertSame(['release', 'close', 'replay'], $operations);
        }
    }

    public function testSpinnerKeepsItsSetupFailureThroughCleanupFailures(): void
    {
        $operations = new \ArrayObject();
        $console = $this->console($operations, ['render:1', 'clear:1']);
        $context = $this->createStub(Context::class);

        try {
            new Spinner($console)->run($context, 'Work', static fn (Context $_ctx): null => null);
            self::fail('spinner accepted a failed setup render');
        } catch (\RuntimeException $fault) {
            self::assertSame('render failed', $fault->getMessage());
        }

        self::assertSame(['render', 'clear', 'flush'], $operations->getArrayCopy());
    }

    public function testSpinnerCleanupKeepsClearFailureAndAttemptsFlush(): void
    {
        $operations = new \ArrayObject();
        $console = $this->console($operations, ['clear:1', 'flush:2']);
        $context = $this->createStub(Context::class);

        try {
            new Spinner($console)->run($context, 'Work', static fn (Context $_ctx): string => 'done');
            self::fail('spinner accepted failed cleanup');
        } catch (\RuntimeException $fault) {
            self::assertSame('clear failed', $fault->getMessage());
        }

        self::assertSame(['render', 'flush', 'clear', 'flush'], $operations->getArrayCopy());
    }

    public function testProgressKeepsItsSetupFailureThroughCleanupFailures(): void
    {
        $operations = new \ArrayObject();
        $setup = new \RuntimeException('setup flush failed');
        $cleanup = new \RuntimeException('cleanup flush failed');
        $console = $this->console($operations, ['flush:1' => $setup, 'flush:2' => $cleanup]);
        $context = $this->createStub(Context::class);
        $worked = false;

        try {
            new ProgressPrompt($console)->run(
                $context,
                'Work',
                static function (Context $_ctx, callable $_report) use (&$worked): void {
                    $worked = true;
                },
            );
            self::fail('progress accepted a failed setup flush');
        } catch (\RuntimeException $fault) {
            self::assertSame($setup, $fault);
        }

        self::assertFalse($worked);
        self::assertSame(['render', 'flush', 'clear', 'flush'], $operations->getArrayCopy());
    }

    public function testProgressReportsCleanupFlushFailureAfterSuccessfulWork(): void
    {
        $operations = new \ArrayObject();
        $console = $this->console($operations, ['flush:2']);
        $context = $this->createStub(Context::class);

        try {
            new ProgressPrompt($console)->run($context, 'Work', static function (Context $_ctx, callable $_report): void {
            });
            self::fail('progress accepted a failed cleanup flush');
        } catch (\RuntimeException $fault) {
            self::assertSame('flush failed', $fault->getMessage());
        }

        self::assertSame(['render', 'flush', 'clear', 'flush'], $operations->getArrayCopy());
    }

    public function testLayoutDepthStopsAtTheRustWireLimit(): void
    {
        $element = new Message(Tone::Info, 'leaf');
        for ($depth = 0; $depth < 16; $depth++) {
            $element = Layout::column([Pane::fit($element)]);
        }
        Wire::encode([$element]);
        self::addToAssertionCount(1);

        $this->expectException(InvalidArgument::class);
        Wire::encode([Layout::column([Pane::fit($element)])]);
    }

    public function testPromptTreeDepthStopsAtTheRustWireLimit(): void
    {
        $item = new TreeItem('leaf', 'leaf');
        for ($depth = 0; $depth < 500; $depth++) {
            $item = new TreeItem('branch', 'branch', [$item]);
        }
        new Tree($this->console(), [$item]);
        self::addToAssertionCount(1);

        $this->expectException(InvalidArgument::class);
        new Tree($this->console(), [new TreeItem('too deep', 'too deep', [$item])]);
    }

    /**
     * @param \ArrayObject<int, string>|null $operations
     * @param bool|list<string>|array<string, \Throwable> $failClear
     */
    private function console(
        ?\ArrayObject $operations = null,
        bool|array $failClear = false,
    ): Console {
        $operations ??= new \ArrayObject();

        return new class ($operations, $failClear) implements Console {
            /** @var array<string, int> */
            private array $counts = [];

            /**
             * @param \ArrayObject<int, string> $operations
             * @param bool|list<string>|array<string, \Throwable> $failAt
             */
            public function __construct(
                private readonly \ArrayObject $operations,
                private readonly bool|array $failAt,
            ) {
            }

            public function events(Context $ctx): Channel
            {
                throw new \LogicException('not used');
            }

            public function render(Element $element): void
            {
                $this->operations[] = 'render';
                $this->fail('render');
            }

            public function clear(): void
            {
                $this->operations[] = 'clear';
                $this->fail('clear');
            }

            public function flush(): void
            {
                $this->operations[] = 'flush';
                $this->fail('flush');
            }

            public function brand(): Brand
            {
                return Brand::default();
            }

            private function fail(string $operation): void
            {
                $occurrence = $this->counts[$operation] = ($this->counts[$operation] ?? 0) + 1;
                $failures = match ($this->failAt) {
                    true => ['clear:1'],
                    false => [],
                    default => $this->failAt,
                };
                $at = $operation . ':' . $occurrence;
                if (($failures[$at] ?? null) instanceof \Throwable) {
                    throw $failures[$at];
                }
                if (in_array($at, $failures, true)) {
                    throw new \RuntimeException($operation . ' failed');
                }
            }
        };
    }
}
