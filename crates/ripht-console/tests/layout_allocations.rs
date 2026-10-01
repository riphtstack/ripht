//! A layout costs about what its children cost. Each child is drawn once to measure it, and that drawing
//! is what its box shows, cut to the box when the box is shorter. This is its own test binary so its
//! counting allocator sees no other test's work; it counts per thread, so its tests may run together.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use ripht_console::element::{Direction, Element, Size, listing};
use ripht_console::human;
use ripht_console::terminal::Viewport;
use ripht_console::theme::{Brand, Depth, Glyphs, Ground, Theme};

struct Counting;

thread_local! {
    // A constant initializer with no destructor: reading it never allocates, so the allocator may.
    static ALLOCATED: Cell<usize> = const { Cell::new(0) };
}

/// The bytes this thread has asked the allocator for.
fn allocated() -> usize {
    ALLOCATED.with(Cell::get)
}

// SAFETY: every call forwards to the system allocator unchanged; the counter only observes sizes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // A thread being torn down has no counter left; its allocations go uncounted.
        let _ = ALLOCATED.try_with(|count| count.set(count.get() + layout.size()));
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
    render();
    let before = allocated();
    for _ in 0..10 {
        render();
    }

    (allocated() - before) / 10
}

fn screen() -> [Element; 3] {
    [
        Element::line("HINT q quit  a acknowledge"),
        listing(Some("open"), (0..50).map(|index| format!("item-{index}"))),
        Element::line("FOOT 50 open"),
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
fn a_column_layout_allocates_within_twice_its_children_drawn_without_one() {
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
}

/// A row draws a fitting child twice, once for the width it wants and once at the width it gets, and
/// solves for those widths once, so its bound is twice a column's.
#[test]
fn a_row_layout_allocates_within_four_times_its_children_drawn_without_one() {
    let viewport = terminal();
    let side = listing(
        Some("queues"),
        (0..12).map(|index| format!("queue-{index}")),
    );
    let main = listing(Some("open"), (0..12).map(|index| format!("item-{index}")));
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
}
