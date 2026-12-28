//! Engine boot with the function tracer's capability requested.
//!
//! This needs its own test binary. PHP boots once per process and cannot
//! restart, and `Engine::configure` is refused once `start()` has run —
//! so a capability that must be decided *before* `php_module_startup` can only
//! be exercised in a binary that boots nowhere else. `tests/sapi.rs` boots with
//! defaults, which is exactly the off-path this file is the counterpart to.

mod support;

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use ripht_php_sapi::{
    CliRequest, Engine, ExecutionContext, ExecutionError, ExecutionHooks,
    FunctionTrace, MAX_TRACE_PATTERNS, SapiConfig, TraceError, TracePatterns,
    ValueKind,
};
use support::{DiscardSink, php_script_path};

/// The engine, configured once for this binary.
///
/// `configure` is refused after the first `start()` and refused twice, but
/// every test here needs the same engine — PHP boots once per process and
/// cannot restart. So the first caller configures and the rest join.
static TEST_LOCK: Mutex<()> = Mutex::new(());

/// Keeps every tracer callback in this binary inside one exclusive test scope.
///
/// The engine is reached through [`Engine`] associated functions; this guard
/// exists only to serialize the tracer callbacks across the binary's tests.
struct TestEngine {
    _guard: MutexGuard<'static, ()>,
}

fn engine() -> TestEngine {
    let guard = TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Engine::start()
        .expect("engine failed to start with function tracing requested");

    TestEngine { _guard: guard }
}

fn configure_engine() {
    Engine::configure(SapiConfig::new().function_tracing(true))
        .expect("configuration must precede engine initialization");
}

/// Booting with tracing requested succeeds, which is itself the proof.
///
/// A module can be refused without `php_module_startup` reporting failure, and
/// the only symptom would be a tracer that silently never records. Startup
/// therefore compares the requested capability against what actually
/// registered and fails with `InitializationFailed` when they disagree — so a
/// successful boot here means `zend_observer_fcall_register` genuinely ran
/// inside MINIT. There is no weaker reading of this passing.
fn engine_boots_with_function_tracing_requested() {
    let _engine = engine();

    // The registered-but-selecting-nothing path has to be indistinguishable
    // from an ordinary run. Nothing is selected yet, so every call declines in
    // the init handler and no handler is ever installed.
    let script_path = php_script_path("basic.php");
    let exec = CliRequest::new()
        .build(&script_path)
        .expect("failed to build CLI request");

    let result = Engine::execute(exec)
        .expect("basic.php execution failed under a registered observer");

    assert_eq!(result.status(), 200);
    assert!(
        !result.text().is_empty(),
        "a registered observer must not change what the script produces"
    );
}

/// Runs the tracer fixture and returns the tree.
fn trace_fixture() -> FunctionTrace {
    let context: ExecutionContext = CliRequest::new()
        .build(php_script_path("trace_target.php"))
        .expect("failed to build CLI request");

    let mut result =
        Engine::execute(context).expect("trace_target.php execution failed");
    assert_eq!(result.status(), 200);
    let trace = result
        .take_trace()
        .expect("a registered tracer must attach a trace to every result");
    assert_eq!(
        trace.unbalanced(),
        0,
        "{} ends arrived with no matching begin",
        trace.unbalanced()
    );
    trace
}

/// Patterns select a subset, and the tree they produce is well-formed.
///
/// The structural assertions matter more than the counts. A shadow stack that
/// pops the wrong frame still yields plausible-looking names in a plausible
/// order — only the parent/depth and containment invariants catch it.
fn patterns_select_and_the_tree_is_well_formed() {
    let _engine = engine();

    Engine::set_trace_patterns(&TracePatterns::new().include("Traced\\*"))
        .expect("patterns");
    let trace = trace_fixture();

    assert!(!trace.nodes().is_empty(), "nothing was recorded");
    assert!(!trace.is_truncated(), "{} calls dropped", trace.dropped());

    // Only the selected namespace appears. `untraced_helper` runs in the same
    // request and must not.
    for node in trace.nodes() {
        assert!(
            node.name
                .starts_with("Traced\\"),
            "unselected function in the tree: {}",
            node.name
        );
    }

    for (index, node) in trace
        .nodes()
        .iter()
        .enumerate()
    {
        match node.parent {
            None => assert_eq!(node.depth, 0, "a root at depth {}", node.depth),
            Some(parent) => {
                assert!(
                    parent < index,
                    "node {index} claims parent {parent}, which does not precede it"
                );
                assert_eq!(
                    node.depth,
                    trace.nodes()[parent].depth + 1,
                    "node {index} is not exactly one level below its parent"
                );
                // Containment. A plain comparison on purpose:
                // `child <= max(parent, child)` is a tautology that asserts
                // nothing.
                assert!(
                    node.elapsed_ns <= trace.nodes()[parent].elapsed_ns,
                    "node {index} ({}) outlives its parent ({})",
                    node.name,
                    trace.nodes()[parent].name
                );
            }
        }
    }

    // Every node was actually closed. An unclosed node retains its raw
    // CLOCK_MONOTONIC_RAW start value — nanoseconds since boot, so ~10^14 —
    // rather than a duration. A minute is far above any plausible span for
    // this fixture and far below a raw timestamp.
    for node in trace.nodes() {
        assert!(
            node.elapsed_ns < 60_000_000_000,
            "{} holds {}ns, which is a start timestamp, not a span",
            node.name,
            node.elapsed_ns
        );
    }

    // The fixture nests Outer -> Middle -> Inner, so the tree must too.
    assert!(
        trace
            .nodes()
            .iter()
            .any(|node| node.depth >= 2),
        "the tree is flat; nesting was not recorded"
    );
}

/// Selection changes between requests, in one process, with no restart.
fn patterns_change_on_a_live_process() {
    let _engine = engine();

    Engine::set_trace_patterns(&TracePatterns::new().include("Traced\\*"))
        .expect("patterns");
    let wide = trace_fixture().nodes().len();

    Engine::set_trace_patterns(
        &TracePatterns::new().include("Traced\\Inner::*"),
    )
    .expect("patterns");
    let narrow = trace_fixture();

    assert!(
        narrow.nodes().len() < wide,
        "narrowing had no effect: {} then {}",
        wide,
        narrow.nodes().len()
    );
    assert!(
        narrow
            .nodes()
            .iter()
            .all(|node| node
                .name
                .starts_with("Traced\\Inner")),
        "the narrowed set leaked other functions"
    );

    // Exclude wins over include.
    Engine::set_trace_patterns(
        &TracePatterns::new()
            .include("Traced\\*")
            .exclude("Traced\\Inner::*"),
    )
    .expect("patterns");
    assert!(
        trace_fixture()
            .nodes()
            .iter()
            .all(|node| !node
                .name
                .starts_with("Traced\\Inner")),
        "exclude did not win"
    );
}

/// Disarming records nothing, and re-arming records again.
///
/// This is what proves the gate is in the init handler: a `begin`-side flag
/// would still install handlers and pay full dispatch to do nothing.
fn disarming_records_nothing() {
    let _engine = engine();

    Engine::set_trace_patterns(&TracePatterns::new().include("Traced\\*"))
        .expect("patterns");
    Engine::set_trace_enabled(false).expect("disarm");
    assert!(
        trace_fixture()
            .nodes()
            .is_empty(),
        "a disarmed tracer recorded calls"
    );

    Engine::set_trace_enabled(true).expect("arm");
    assert!(
        !trace_fixture()
            .nodes()
            .is_empty(),
        "re-arming did not resume recording"
    );
}

/// One request's tree never bleeds into the next.
fn requests_do_not_contaminate_each_other() {
    let _engine = engine();

    Engine::set_trace_patterns(&TracePatterns::new().include("Traced\\*"))
        .expect("patterns");
    let first = trace_fixture().nodes().len();
    let second = trace_fixture().nodes().len();

    assert_eq!(
        first, second,
        "the second request's tree differs; state carried over"
    );
}

/// Automatic execute sessions use the documented 4,096-node default rather
/// than reserving the native 65,536-node ceiling.
fn automatic_trace_sessions_stop_at_the_configured_default() {
    let _engine = engine();

    Engine::set_trace_patterns(
        &TracePatterns::new().include("AutomaticLimit\\*"),
    )
    .expect("patterns");
    let exec: ExecutionContext = CliRequest::new()
        .build(php_script_path("trace_automatic_limit.php"))
        .expect("failed to build automatic-limit fixture");
    let mut result =
        Engine::execute(exec).expect("automatic-limit fixture failed");
    let trace = result
        .take_trace()
        .expect("automatic tracing must attach a trace");

    assert_eq!(trace.calls(), 4_100);
    assert_eq!(trace.nodes().len(), 4_096);
    assert_eq!(trace.dropped(), 4);
}

/// A suspended Fiber keeps its own frame stack while the caller continues.
///
/// `lane_child` suspends while `lane_root` is still open. The main Fiber then
/// calls `main_between`; a single global stack would attach that call beneath
/// `lane_child`. When the child resumes, `lane_after` must still attach to
/// `lane_root`, proving the switch restored the child stack rather than merely
/// clearing it.
fn native_fibers_keep_their_frame_ownership_across_suspension() {
    let _engine = engine();

    Engine::set_trace_patterns(&TracePatterns::new().include("FiberTrace\\*"))
        .expect("patterns");
    let exec: ExecutionContext = CliRequest::new()
        .build(php_script_path("trace_fiber.php"))
        .expect("failed to build Fiber trace fixture");
    let mut result =
        Engine::execute(exec).expect("Fiber trace fixture execution failed");
    assert_eq!(result.status(), 200);
    assert_eq!(result.text(), "between\nafter\n");
    let trace = result
        .take_trace()
        .expect("a registered tracer must attach a trace");

    let index = |name: &str| {
        trace
            .nodes()
            .iter()
            .position(|node| node.name.as_ref() == name)
            .unwrap_or_else(|| {
                panic!(
                    "missing {name}; calls={}, dropped={} in {:?}",
                    trace.calls(),
                    trace.dropped(),
                    trace.nodes()
                )
            })
    };
    let root = index("FiberTrace\\root");
    let lane_root = index("FiberTrace\\lane_root");
    let lane_child = index("FiberTrace\\lane_child");
    let main_between = index("FiberTrace\\main_between");
    let lane_after = index("FiberTrace\\lane_after");

    assert_eq!(trace.nodes()[root].parent, None);
    assert_eq!(trace.nodes()[lane_root].parent, None);
    assert_eq!(trace.nodes()[lane_child].parent, Some(lane_root));
    assert_eq!(trace.nodes()[main_between].parent, Some(root));
    assert_eq!(trace.nodes()[lane_after].parent, Some(lane_root));
    assert_ne!(
        trace.nodes()[lane_root].fiber,
        trace.nodes()[root].fiber,
        "the spawned Fiber must keep an identity distinct from its parent"
    );
    assert_eq!(
        trace.nodes()[lane_child].fiber,
        trace.nodes()[lane_root].fiber,
        "a Fiber retains its identity across suspension"
    );
    assert_eq!(
        trace.nodes()[lane_after].fiber,
        trace.nodes()[lane_root].fiber,
        "a resumed Fiber retains its identity"
    );
    assert_eq!(trace.unbalanced(), 0, "Fiber switching unbalanced frames");
}

/// A malformed pattern is refused, and refusal leaves nothing half-applied.
fn a_refused_pattern_clears_the_whole_set() {
    let _engine = engine();

    Engine::set_trace_patterns(&TracePatterns::new().include("Traced\\*"))
        .expect("patterns");

    let bad = TracePatterns::new()
        .include("Traced\\*")
        .include("A".repeat(400));
    assert!(matches!(
        Engine::set_trace_patterns(&bad),
        Err(TraceError::InvalidPattern(_))
    ));

    // Half a filter is worse than none, because it looks like it worked.
    assert!(
        trace_fixture()
            .nodes()
            .is_empty(),
        "a refused set left patterns applied"
    );
}

/// Overflowing the depth cap truncates loudly and leaves the tree well-formed.
///
/// This is the only path on which a `begin` is dropped while its matching `end`
/// still fires. Without the identity check in the end handler, that `end` pops
/// whatever is on top of the shadow stack and closes another frame's node — and
/// the result still looks plausible, which is why it needs a test and not a
/// careful reading.
fn exceeding_the_depth_cap_truncates_without_corrupting_the_tree() {
    let _engine = engine();

    Engine::set_trace_patterns(&TracePatterns::new().include("Deep\\*"))
        .expect("patterns");

    let exec: ExecutionContext = CliRequest::new()
        .build(php_script_path("trace_deep.php"))
        .expect("failed to build CLI request");
    let mut result =
        Engine::execute(exec).expect("trace_deep.php execution failed");
    assert_eq!(result.status(), 200);
    let trace = result
        .take_trace()
        .expect("a registered tracer must attach a trace");

    assert!(
        trace.is_truncated(),
        "600 frames should exceed the depth cap; dropped={} calls={}",
        trace.dropped(),
        trace.calls()
    );
    // The load-bearing one. Frames past the depth cap have no stack slot, so
    // their ends must be absorbed by the overflow counter rather than popping
    // a frame they do not own. A name-comparison guard leaves this non-zero,
    // and nothing about the tree's shape reveals it.
    assert_eq!(
        trace.unbalanced(),
        0,
        "{} ends popped a frame they did not own",
        trace.unbalanced()
    );
    assert!(
        trace.calls() > trace.nodes().len() as u64,
        "truncation must be visible as calls exceeding recorded nodes"
    );

    // The surviving tree must still be sound. A mispaired pop shows up here.
    for (index, node) in trace
        .nodes()
        .iter()
        .enumerate()
    {
        if let Some(parent) = node.parent {
            assert!(parent < index, "node {index} claims a later parent");
            assert_eq!(
                node.depth,
                trace.nodes()[parent].depth + 1,
                "node {index} is not one level below its parent"
            );
            assert!(
                node.elapsed_ns <= trace.nodes()[parent].elapsed_ns,
                "node {index} outlives its parent after truncation"
            );
        }
    }
}

/// Filling the node arena mid-request truncates without corrupting the tree.
///
/// The depth cap cannot reach this case: there, drops happen at the innermost
/// frames and the unwind stays monotonic, so a mispaired pop still yields a
/// tree that satisfies every invariant. Here the arena fills while an outer
/// frame is open, so an end that pops without checking identity closes that
/// outer node while its children are still running — leaving a parent that
/// finished before its own child.
fn filling_the_node_arena_truncates_without_corrupting_the_tree() {
    let _engine = engine();

    Engine::set_trace_patterns(&TracePatterns::new().include("Flood\\*"))
        .expect("patterns");

    let exec: ExecutionContext = CliRequest::new()
        .build(php_script_path("trace_flood.php"))
        .expect("failed to build CLI request");
    let mut result =
        Engine::execute(exec).expect("trace_flood.php execution failed");
    assert_eq!(result.status(), 200);
    let trace = result
        .take_trace()
        .expect("a registered tracer must attach a trace");

    assert!(
        trace.is_truncated(),
        "70,000 calls should overflow the node arena; dropped={}",
        trace.dropped()
    );
    assert_eq!(
        trace.unbalanced(),
        0,
        "{} ends popped a frame they did not own",
        trace.unbalanced()
    );

    for (index, node) in trace
        .nodes()
        .iter()
        .enumerate()
    {
        if let Some(parent) = node.parent {
            assert!(parent < index, "node {index} claims a later parent");
            assert_eq!(
                node.depth,
                trace.nodes()[parent].depth + 1,
                "node {index} is not one level below its parent"
            );
            assert!(
                node.elapsed_ns <= trace.nodes()[parent].elapsed_ns,
                "node {index} ({}) outlives its parent ({}) — a pop closed the \
                 wrong frame",
                node.name,
                trace.nodes()[parent].name
            );
        }
    }
}

/// A recorded call beneath an unrecorded one still joins the tree.
///
/// Reached here through name-table pressure rather than by shrinking the table:
/// the fixture cycles `A -> B -> C -> A`, so whichever function loses the
/// interning race has an already-interned one beneath it. Deriving the parent
/// from the selected rather than the recorded ancestor would make that node a
/// root at non-zero depth — a fragment floating in the middle of the tree,
/// which every structural check below rejects.
#[cfg(feature = "tracer-test-hooks")]
fn a_recorded_call_beneath_an_unrecorded_one_stays_attached() {
    let _engine = engine();

    Engine::set_trace_patterns(&TracePatterns::new().include("Traced\\*"))
        .expect("patterns");
    // Two slots: the cycle's third class loses the interning race, and the
    // already-interned function beneath it records. Restored below so no other
    // test inherits the constraint.
    // SAFETY: `engine()` holds this binary's test lock until `_name_limit` is
    // dropped, excluding every other test and tracer callback in the process.
    let _name_limit = unsafe { FunctionTrace::set_name_limit(2) };

    let exec: ExecutionContext = CliRequest::new()
        .build(php_script_path("trace_gap.php"))
        .expect("failed to build CLI request");
    let mut result =
        Engine::execute(exec).expect("trace_gap.php execution failed");
    assert_eq!(result.status(), 200);
    let trace = result
        .take_trace()
        .expect("a registered tracer must attach a trace");

    assert!(
        trace.is_truncated(),
        "the name table was meant to be exhausted; nothing was dropped"
    );
    assert_eq!(trace.unbalanced(), 0, "frame accounting did not balance");

    for (index, node) in trace
        .nodes()
        .iter()
        .enumerate()
    {
        match node.parent {
            // Only the first node may be a root. Anything else claiming no
            // parent is a fragment.
            None => assert_eq!(
                node.depth, 0,
                "node {index} ({}) is a root at depth {}",
                node.name, node.depth
            ),
            Some(parent) => {
                assert!(parent < index, "node {index} claims a later parent");
                assert_eq!(
                    node.depth,
                    trace.nodes()[parent].depth + 1,
                    "node {index} ({}) is not one level below its parent",
                    node.name
                );
            }
        }
    }

    assert_eq!(
        trace.roots().len(),
        1,
        "a single call chain must produce exactly one root, got {:?}",
        trace.roots()
    );
}

/// One pattern past the ceiling is a full table, not a malformed pattern.
///
/// The two refusals return different values. Reporting a full table as a
/// malformed pattern would tell a host adding a routine framework selection
/// that one of its perfectly good patterns is unparseable.
fn a_selection_past_the_ceiling_reports_the_ceiling() {
    let _engine = engine();

    let mut patterns = TracePatterns::new();
    for index in 0..=MAX_TRACE_PATTERNS {
        patterns = patterns.include(format!("App\\Batch{index}\\*"));
    }

    let error = Engine::set_trace_patterns(&patterns)
        .expect_err("one past the ceiling must be refused");

    assert!(
        matches!(error, TraceError::TooManyPatterns { max } if max == MAX_TRACE_PATTERNS),
        "a full table must name the ceiling, not blame a pattern: {error:?}"
    );

    Engine::clear_trace_patterns().expect("clear after the refusal");
}

/// And a genuinely malformed pattern still names itself.
fn a_malformed_pattern_still_names_itself() {
    let _engine = engine();

    let error = Engine::set_trace_patterns(&TracePatterns::new().include(""))
        .expect_err("an empty pattern must be refused");

    assert!(
        matches!(&error, TraceError::InvalidPattern(text) if text.is_empty()),
        "a malformed pattern must name itself: {error:?}"
    );
}

/// Type capture records each function's argument and return kinds once per
/// function, folds variadic extras into the last kept position, names object
/// classes, and leaves the returns of a function that always threw empty.
fn captured_types_describe_each_selected_function() {
    let _engine = engine();

    let mut context = CliRequest::new()
        .build(php_script_path("trace_types.php"))
        .expect("failed to build CLI request");
    context.trace_patterns = Some(
        TracePatterns::new()
            .include("Typed\\*")
            .capture_types(true),
    );
    let mut result = Engine::execute(context).expect("typed request");
    let trace = result
        .take_trace()
        .expect("trace");
    let types = |name: &str| {
        trace
            .types()
            .iter()
            .find(|function| &*function.name == name)
            .unwrap_or_else(|| {
                panic!("{name} has a type profile: {:?}", trace.types())
            })
    };

    let greet = types("Typed\\greet");
    assert_eq!(greet.arguments.len(), 1);
    assert_eq!(greet.arguments[0].kinds(), [ValueKind::String]);
    assert_eq!(greet.returns.kinds(), [ValueKind::String]);

    let total = types("Typed\\total");
    assert_eq!(total.arguments.len(), 4);
    assert_eq!(total.arguments[0].kinds(), [ValueKind::Object]);
    assert_eq!(
        total.arguments[0]
            .classes()
            .iter()
            .map(|class| &**class)
            .collect::<Vec<_>>(),
        ["Typed\\Invoice"]
    );
    assert_eq!(total.arguments[1].kinds(), [ValueKind::Float]);
    assert_eq!(total.arguments[2].kinds(), [ValueKind::Int]);
    assert_eq!(total.arguments[3].kinds(), [ValueKind::Int]);
    assert_eq!(total.returns.kinds(), [ValueKind::Int]);

    let refuse = types("Typed\\refuse");
    assert!(refuse.arguments.is_empty());
    assert!(refuse.returns.is_empty(), "{:?}", refuse.returns);

    assert!(
        trace_fixture()
            .types()
            .is_empty(),
        "capture is off again"
    );
}

/// PHP puts a closure in the memory of the one freed before it. Each closure
/// keeps its own name and types, and one declaration has one profile however
/// many closure objects it makes.
fn closures_are_told_apart_by_their_declaration() {
    let _engine = engine();
    let mut context = CliRequest::new()
        .build(php_script_path("trace_closures.php"))
        .expect("a request");
    context.trace_patterns = Some(
        TracePatterns::new()
            .include("{closure:*")
            .capture_types(true),
    );

    let trace = Engine::execute(context)
        .expect("the request runs")
        .take_trace()
        .expect("trace");

    assert_eq!(
        names(&trace),
        [
            "{closure:Closures\\run():14}",
            "{closure:Closures\\run():15}",
            "{closure:Closures\\run():19}",
            "{closure:Closures\\run():19}",
            "{closure:Closures\\run():19}",
        ]
    );
    let profiles: Vec<_> = trace
        .types()
        .iter()
        .map(|function| {
            (function.arguments[0].kinds(), function.returns.kinds())
        })
        .collect();
    assert_eq!(
        profiles,
        [
            (&[ValueKind::Int][..], &[ValueKind::Int][..]),
            (&[ValueKind::String][..], &[ValueKind::String][..]),
            (&[ValueKind::Int][..], &[ValueKind::Float][..]),
        ]
    );
}

/// Each stretch of a generator, from a resume to the next yield, is one entry
/// with the calls made in it below it, whether the generator returns, throws
/// or is dropped at a yield. Its yielded values are no return types.
fn a_generator_is_one_entry_per_resume() {
    let _engine = engine();
    let mut context = CliRequest::new()
        .build(php_script_path("trace_generators.php"))
        .expect("a request");
    context.trace_patterns = Some(
        TracePatterns::new()
            .include("Generated\\*")
            .capture_types(true),
    );

    let trace = Engine::execute(context)
        .expect("the request runs")
        .take_trace()
        .expect("trace");

    let calls: Vec<_> = trace
        .nodes()
        .iter()
        .map(|node| {
            (
                node.name
                    .trim_start_matches("Generated\\"),
                node.parent,
            )
        })
        .collect();
    assert_eq!(
        calls,
        [
            ("rows", None),
            ("step", Some(0)),
            ("rows", None),
            ("step", Some(2)),
            ("rows", None),
            ("failing", None),
            ("failing", None),
            ("guarded", None),
            ("guarded", None),
            ("step", Some(8)),
            ("step", None),
        ]
    );
    assert_eq!(trace.calls(), 11);
    assert_eq!(trace.unbalanced(), 0);
    let typed: Vec<_> = trace
        .types()
        .iter()
        .filter(|function| {
            !function.arguments.is_empty() || !function.returns.is_empty()
        })
        .map(|function| &*function.name)
        .collect();
    assert_eq!(typed, ["Generated\\step"]);
}

/// Builds the tracer fixture's request carrying its own selection.
fn scoped_fixture(patterns: TracePatterns) -> ExecutionContext {
    let mut context = CliRequest::new()
        .build(php_script_path("trace_target.php"))
        .expect("failed to build CLI request");
    context.trace_patterns = Some(patterns);
    context
}

fn names(trace: &FunctionTrace) -> Vec<&str> {
    trace
        .nodes()
        .iter()
        .map(|node| &*node.name)
        .collect()
}

/// A request's own selection records that request, and the engine's selection
/// is back in place for the next one.
fn a_request_selection_applies_to_its_request_only() {
    let _engine = engine();

    Engine::set_trace_patterns(&TracePatterns::new().include("Other\\*"))
        .expect("patterns");
    let mut scoped = Engine::execute(scoped_fixture(
        TracePatterns::new().include("Traced\\Outer::*"),
    ))
    .expect("scoped request");
    let scoped = scoped
        .take_trace()
        .expect("trace");
    assert_eq!(names(&scoped), ["Traced\\Outer::handle"]);

    assert_eq!(names(&trace_fixture()), ["Other\\untraced_helper"]);
}

/// Streaming execution honors a request's selection the same way.
fn a_streamed_request_honors_its_selection() {
    let _engine = engine();

    Engine::set_trace_patterns(&TracePatterns::new().include("Other\\*"))
        .expect("patterns");
    let mut streamed = Engine::execute_streaming(
        scoped_fixture(TracePatterns::new().include("Traced\\Outer::*")),
        |_| {},
    )
    .expect("streamed request");
    let streamed = streamed
        .take_trace()
        .expect("trace");
    assert_eq!(names(&streamed), ["Traced\\Outer::handle"]);

    assert_eq!(names(&trace_fixture()), ["Other\\untraced_helper"]);
}

/// A disarmed engine stays disarmed after a request that brought its own
/// selection, and that request still records.
fn a_request_selection_records_on_a_disarmed_engine() {
    let _engine = engine();

    Engine::set_trace_patterns(&TracePatterns::new().include("Other\\*"))
        .expect("patterns");
    Engine::set_trace_enabled(false).expect("disarm");
    let mut scoped = Engine::execute(scoped_fixture(
        TracePatterns::new().include("Traced\\Outer::*"),
    ))
    .expect("scoped request");
    assert_eq!(
        names(
            &scoped
                .take_trace()
                .expect("trace")
        ),
        ["Traced\\Outer::handle"]
    );

    assert!(
        trace_fixture()
            .nodes()
            .is_empty(),
        "the engine was re-armed"
    );
    Engine::set_trace_enabled(true).expect("arm");
}

/// A malformed request selection is refused before the engine's table is
/// touched.
fn a_malformed_request_selection_changes_nothing() {
    let _engine = engine();

    Engine::set_trace_patterns(&TracePatterns::new().include("Other\\*"))
        .expect("patterns");
    let refused = Engine::execute(scoped_fixture(
        TracePatterns::new()
            .include("Traced\\*")
            .include("A".repeat(400)),
    ));
    assert!(matches!(
        refused,
        Err(ExecutionError::Trace(TraceError::InvalidPattern(_)))
    ));

    assert_eq!(names(&trace_fixture()), ["Other\\untraced_helper"]);
}

/// The table a refused direct selection left empty is what comes back.
fn a_refused_direct_selection_stays_empty_after_a_request() {
    let _engine = engine();

    let _ = Engine::set_trace_patterns(
        &TracePatterns::new().include("A".repeat(400)),
    );
    let mut scoped = Engine::execute(scoped_fixture(
        TracePatterns::new().include("Traced\\*"),
    ))
    .expect("scoped request");
    assert!(
        !scoped
            .take_trace()
            .expect("trace")
            .nodes()
            .is_empty()
    );

    assert!(
        trace_fixture()
            .nodes()
            .is_empty(),
        "an earlier selection came back"
    );
}

/// The selection comes back after a request that ends in an uncaught throw.
fn a_request_selection_is_restored_after_a_php_error() {
    let _engine = engine();

    Engine::set_trace_patterns(&TracePatterns::new().include("Other\\*"))
        .expect("patterns");
    let mut context = CliRequest::new()
        .build(php_script_path("trace_scope_throw.php"))
        .expect("failed to build CLI request");
    context.trace_patterns = Some(TracePatterns::new().include("Traced\\*"));
    let mut failed = Engine::execute(context).expect("request ran");
    assert!(failed.has_errors());
    assert_eq!(
        names(
            &failed
                .take_trace()
                .expect("trace")
        ),
        ["Traced\\fail"]
    );

    assert_eq!(names(&trace_fixture()), ["Other\\untraced_helper"]);
}

/// Response-sink execution honors a request's selection too.
fn a_sink_request_honors_its_selection() {
    let _engine = engine();

    Engine::set_trace_patterns(&TracePatterns::new().include("Other\\*"))
        .expect("patterns");
    let mut report = Engine::execute_with_sink(
        scoped_fixture(TracePatterns::new().include("Traced\\Outer::*")),
        DiscardSink,
    )
    .expect("sink request");
    let trace = report
        .trace
        .take()
        .expect("trace");
    assert_eq!(names(&trace), ["Traced\\Outer::handle"]);

    assert_eq!(names(&trace_fixture()), ["Other\\untraced_helper"]);
}

/// Selects `Traced\Inner::*` through the engine from inside the request.
struct SelectsInner;

impl ExecutionHooks for SelectsInner {
    fn on_script_executing(&mut self, _script_path: &Path) {
        Engine::set_trace_patterns(
            &TracePatterns::new().include("Traced\\Inner::*"),
        )
        .expect("a setting from inside a request is accepted");
    }
}

/// A setting made while a request carries its own selection leaves that
/// request's selection in force and applies to the requests after it.
fn a_setting_made_during_a_scoped_request_waits_for_it() {
    let _engine = engine();

    Engine::set_trace_patterns(&TracePatterns::new().include("Other\\*"))
        .expect("patterns");
    let mut scoped = Engine::execute_with_hooks(
        scoped_fixture(TracePatterns::new().include("Traced\\Outer::*")),
        SelectsInner,
    )
    .expect("scoped request");
    assert_eq!(
        names(
            &scoped
                .take_trace()
                .expect("trace")
        ),
        ["Traced\\Outer::handle"]
    );

    assert_eq!(names(&trace_fixture()), ["Traced\\Inner::leaf"; 4]);
}

static ENGINE_CASES: &[support::Case] = &[
    (
        "engine_boots_with_function_tracing_requested",
        engine_boots_with_function_tracing_requested,
    ),
    (
        "patterns_select_and_the_tree_is_well_formed",
        patterns_select_and_the_tree_is_well_formed,
    ),
    (
        "patterns_change_on_a_live_process",
        patterns_change_on_a_live_process,
    ),
    ("disarming_records_nothing", disarming_records_nothing),
    (
        "requests_do_not_contaminate_each_other",
        requests_do_not_contaminate_each_other,
    ),
    (
        "automatic_trace_sessions_stop_at_the_configured_default",
        automatic_trace_sessions_stop_at_the_configured_default,
    ),
    (
        "native_fibers_keep_their_frame_ownership_across_suspension",
        native_fibers_keep_their_frame_ownership_across_suspension,
    ),
    (
        "a_refused_pattern_clears_the_whole_set",
        a_refused_pattern_clears_the_whole_set,
    ),
    (
        "exceeding_the_depth_cap_truncates_without_corrupting_the_tree",
        exceeding_the_depth_cap_truncates_without_corrupting_the_tree,
    ),
    (
        "filling_the_node_arena_truncates_without_corrupting_the_tree",
        filling_the_node_arena_truncates_without_corrupting_the_tree,
    ),
    #[cfg(feature = "tracer-test-hooks")]
    (
        "a_recorded_call_beneath_an_unrecorded_one_stays_attached",
        a_recorded_call_beneath_an_unrecorded_one_stays_attached,
    ),
    (
        "a_selection_past_the_ceiling_reports_the_ceiling",
        a_selection_past_the_ceiling_reports_the_ceiling,
    ),
    (
        "a_malformed_pattern_still_names_itself",
        a_malformed_pattern_still_names_itself,
    ),
    (
        "a_request_selection_applies_to_its_request_only",
        a_request_selection_applies_to_its_request_only,
    ),
    (
        "a_streamed_request_honors_its_selection",
        a_streamed_request_honors_its_selection,
    ),
    (
        "a_request_selection_records_on_a_disarmed_engine",
        a_request_selection_records_on_a_disarmed_engine,
    ),
    (
        "a_malformed_request_selection_changes_nothing",
        a_malformed_request_selection_changes_nothing,
    ),
    (
        "a_refused_direct_selection_stays_empty_after_a_request",
        a_refused_direct_selection_stays_empty_after_a_request,
    ),
    (
        "a_request_selection_is_restored_after_a_php_error",
        a_request_selection_is_restored_after_a_php_error,
    ),
    (
        "a_sink_request_honors_its_selection",
        a_sink_request_honors_its_selection,
    ),
    (
        "a_setting_made_during_a_scoped_request_waits_for_it",
        a_setting_made_during_a_scoped_request_waits_for_it,
    ),
    (
        "captured_types_describe_each_selected_function",
        captured_types_describe_each_selected_function,
    ),
    (
        "closures_are_told_apart_by_their_declaration",
        closures_are_told_apart_by_their_declaration,
    ),
    (
        "a_generator_is_one_entry_per_resume",
        a_generator_is_one_entry_per_resume,
    ),
];

#[cfg(feature = "tracer-test-hooks")]
const EXPECTED_ENGINE_CASES: usize = 24;
#[cfg(not(feature = "tracer-test-hooks"))]
const EXPECTED_ENGINE_CASES: usize = 23;

#[test]
fn function_trace_cases_run_in_order() {
    support::run_cases(
        "function_trace",
        ENGINE_CASES,
        EXPECTED_ENGINE_CASES,
        configure_engine,
    );
}
