//! A layout costs about what its children cost. Each child is drawn once to measure it, and that drawing
//! is what its box shows, cut to the box when the box is shorter. This is its own test binary so its
//! counting allocator sees no other test's work. One test owns the process-wide measurement gate, so
//! the allocator never needs thread-local initialization while it is already allocating.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ripht_console::element::{Direction, Element, MAX_LAYOUT_DEPTH, Size};
use ripht_console::human;
use ripht_console::terminal::Viewport;
use ripht_console::theme::{Brand, Depth, Glyphs, Ground, Theme};
use ripht_console::wire;
use serde_json::json;

struct Counting;

static MEASURING: AtomicBool = AtomicBool::new(false);
static ALLOCATED: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call forwards to the system allocator unchanged; the counter only observes sizes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if MEASURING.load(Ordering::Relaxed) {
            ALLOCATED.fetch_add(layout.size(), Ordering::Relaxed);
        }
        // SAFETY: the caller's contract for `alloc` is passed through to `System`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: `pointer` came from `System.alloc` with this `layout`, through `alloc` above.
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// The bytes `render` allocates, averaged over ten calls after one to warm up.
fn allocated_by(render: impl Fn()) -> usize {
    struct Measurement;

    impl Drop for Measurement {
        fn drop(&mut self) {
            MEASURING.store(false, Ordering::Relaxed);
        }
    }

    render();
    ALLOCATED.store(0, Ordering::Relaxed);
    MEASURING.store(true, Ordering::Relaxed);
    let measurement = Measurement;
    for _ in 0..10 {
        render();
    }
    let allocated = ALLOCATED.load(Ordering::Relaxed);
    drop(measurement);

    allocated / 10
}

fn screen() -> [Element; 3] {
    [
        Element::line("HINT q quit  a acknowledge"),
        Element::listing(Some("open"), (0..50).map(|index| format!("item-{index}"))),
        Element::line("FOOT 50 open"),
    ]
}

/// One line inside `depth` rows, each the only child of the one around it.
fn nested_rows(depth: usize) -> [Element; 1] {
    [
        (0..depth).fold(Element::line("item"), |child, _| Element::Layout {
            direction: Direction::Row,
            gap: 0,
            children: vec![(Size::Fit, child)],
        }),
    ]
}

fn terminal() -> Viewport {
    Viewport {
        theme: Theme::new(Depth::Basic, Glyphs::Ascii, Ground::Dark, Brand::default()),
        color: false,
        width: Some(80),
        height: Some(23),
    }
}

#[test]
fn layouts_stay_within_their_allocation_budgets() {
    let viewport = terminal();
    let [hint, list, foot] = screen();
    let flat = [hint.clone(), list.clone(), foot.clone()];
    let column = [Element::Layout {
        direction: Direction::Column,
        gap: 0,
        children: vec![(Size::Fit, hint), (Size::Grow(1), list), (Size::Fit, foot)],
    }];

    let without = allocated_by(|| drop(human::render(&flat, viewport)));
    let with = allocated_by(|| drop(human::render(&column, viewport)));

    assert!(
        with <= without * 2,
        "the layout allocates {with} bytes a frame, against {without} for its children alone"
    );

    // A row draws a fitting child twice, once for the width it wants and once at the width it gets,
    // and solves for those widths once, so its bound is twice a column's.
    let side = Element::listing(
        Some("queues"),
        (0..12).map(|index| format!("queue-{index}")),
    );
    let main = Element::listing(Some("open"), (0..12).map(|index| format!("item-{index}")));
    let flat = [side.clone(), main.clone()];
    let row = [Element::Layout {
        direction: Direction::Row,
        gap: 2,
        children: vec![(Size::Fit, side), (Size::Grow(1), main)],
    }];

    let without = allocated_by(|| drop(human::render(&flat, viewport)));
    let with = allocated_by(|| drop(human::render(&row, viewport)));

    assert!(
        with <= without * 4,
        "the layout allocates {with} bytes a frame, against {without} for its children alone"
    );

    let shallow = nested_rows(MAX_LAYOUT_DEPTH / 2);
    let deep = nested_rows(MAX_LAYOUT_DEPTH);

    let shallow = allocated_by(|| drop(human::render(&shallow, viewport)));
    let deep = allocated_by(|| drop(human::render(&deep, viewport)));

    assert!(
        deep <= shallow * 4,
        "twice the rows inside each other allocate {deep} bytes a frame, against {shallow}"
    );

    {
        let wire = |line: &str, spinner: &str| {
            json!({
                "v": 3,
                "elements": [{
                    "kind": "layout",
                    "direction": "column",
                    "gap": 0,
                    "children": [
                        {
                            "size": {"fit": true},
                            "element": {
                                "kind": "line",
                                "text": {"text": line, "muted": false}
                            }
                        },
                        {
                            "size": {"fit": true},
                            "element": {
                                "kind": "layout",
                                "direction": "column",
                                "gap": 0,
                                "children": [{
                                    "size": {"fit": true},
                                    "element": {"kind": "spinner", "message": spinner}
                                }]
                            }
                        }
                    ]
                }]
            })
        };
        let dirty = wire::decode(wire("first\nsecond", "spin\tning")).unwrap();
        let clean = wire::decode(wire("first second", "spin ning")).unwrap();

        let dirty_bytes = allocated_by(|| drop(human::render(&dirty, viewport)));
        let clean_bytes = allocated_by(|| drop(human::render(&clean, viewport)));

        assert_eq!(
            human::render(&dirty, viewport),
            human::render(&clean, viewport)
        );
        assert_eq!(
            dirty_bytes, clean_bytes,
            "the normalized dirty frame allocates {dirty_bytes} bytes, against {clean_bytes} for clean input"
        );
    }
}
