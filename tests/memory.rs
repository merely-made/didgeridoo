//! `Lua::total_memory` against what the state takes from the system. The test binary's allocator
//! counts every byte, so a value that goes uncounted, or is counted wrongly, shows as a gap.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

use didgeridoo::{memory, Closure, Executor, Fuel, IntoValue, Lua, Table, UserData};
use gc_arena::{lock::Lock, Gc};

struct Counting;

thread_local! {
    static HELD: Cell<isize> = const { Cell::new(0) };
}

fn held() -> isize {
    HELD.with(Cell::get)
}

fn change(bytes: isize) {
    // Tests run on threads of their own, and a thread frees some memory as it ends.
    let _ = HELD.try_with(|h| h.set(h.get() + bytes));
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        change(layout.size() as isize);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        change(-(layout.size() as isize));
        System.dealloc(ptr, layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        change(new as isize - layout.size() as isize);
        System.realloc(ptr, layout, new)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The arena itself, the root set and the collector's queue of marked values are not counted.
const UNCOUNTED: isize = 1024;

/// Run `code`, checking the count at every step. Returns the most the state held.
fn run(code: &str) -> usize {
    let before = held();
    let mut lua = Lua::core();
    let exec = lua
        .try_enter(|ctx| {
            let closure = Closure::load(ctx, None, code.as_bytes())?;
            Ok(ctx.stash(Executor::start(ctx, closure.into(), ())))
        })
        .unwrap();
    let mut most = 0;
    loop {
        let mut fuel = Fuel::with(4096);
        let finished = lua
            .enter(|ctx| ctx.fetch(&exec).step(ctx, &mut fuel))
            .unwrap();
        let counted = lua.total_memory();
        // The collector queues a pointer for each value it has marked but not traced, in a buffer
        // it keeps. The list of threads is as long as there are threads.
        let queue = 4 * size_of::<usize>() * lua.gc_metrics().total_gc_count();
        let gap = held() - before - counted as isize;
        assert!(
            (0..=UNCOUNTED + queue as isize).contains(&gap),
            "{gap} bytes uncounted of {counted}: {code}"
        );
        most = most.max(counted);
        if finished {
            break;
        }
    }
    lua.try_enter(|ctx| ctx.fetch(&exec).take_result::<()>(ctx)?)
        .unwrap();
    most
}

#[test]
fn every_kind_of_value_is_counted() {
    run("keep = {} for i = 1, 20000 do keep[i] = {} end");
    run("keep = {} for i = 1, 200000 do keep[i] = i end");
    run("keep = {} for i = 1, 20000 do keep['k' .. i] = i end");
    run("keep = {} for i = 1, 20000 do keep[i] = function() return i end end");
    run("keep = {} for i = 1, 20 do keep[i] = string.rep('a', 65536) .. i end");
    run("keep = {} for i = 1, 5000 do keep[i] = coroutine.create(function() end) end");
}

#[test]
fn garbage_is_collected_and_uncounted() {
    let small = 2 << 20;
    assert!(run("for i = 1, 200000 do local s = 'garbage ' .. i end") < small);
    assert!(run("for i = 1, 20000 do local s = string.rep('b', 1000) .. i end") < small);
    assert!(run("for i = 1, 100000 do local t = {i} end") < small);
    assert!(
        run("for i = 1, 10000 do
                 local c = coroutine.create(function() local x = i coroutine.yield(function() return x end) end)
                 local _, f = coroutine.resume(c)
                 keep = f
             end") < small
    );
}

#[test]
fn a_dead_string_counts_its_box_until_it_is_freed() {
    const STRINGS: usize = 1000;

    let mut lua = Lua::core();
    lua.gc_collect();
    lua.gc_collect();
    let (held_before, counted_before) = (held(), lua.total_memory());

    lua.enter(|ctx| {
        for i in 0..STRINGS {
            ctx.intern(i.to_string().as_bytes());
        }
    });
    let mut counts = [0; 2];
    for count in &mut counts {
        lua.gc_collect();
        *count = lua.total_memory();
        let gap = (held() - held_before) - (*count as isize - counted_before as isize);
        assert!(gap.abs() <= UNCOUNTED, "{gap} bytes uncounted");
    }
    // The first collection drops the strings, and the second frees their boxes.
    assert!(counts[0] - counts[1] >= STRINGS * size_of::<[usize; 2]>());
}

#[test]
fn a_dropped_state_gives_everything_back() {
    // The first state also sets up the hasher's keys, which live as long as the program.
    drop(Lua::full());

    let before = held();
    {
        let mut lua = Lua::full();
        lua.enter(|ctx| {
            let t = Table::new(&ctx);
            t.set(ctx, 1, vec![0u8; 5000].as_slice().into_value(ctx))
                .unwrap();
            ctx.set_global("t", t);
        });
        lua.gc_collect();
    }
    assert_eq!(held(), before);
}

#[test]
fn what_an_embedder_allocates_is_counted() {
    let mut lua = Lua::empty();
    let start = lua.total_memory();
    lua.enter(|ctx| {
        let kept = ctx.alloc(Lock::new([0u64; 1000]));
        assert_eq!(kept.get()[999], 0);
        assert!(ctx.total_memory() >= start + 8000);
        let user = UserData::new_static(&ctx, [1u64; 1000]);
        assert_eq!(user.downcast_static::<[u64; 1000]>().unwrap()[999], 1);
        assert!(ctx.total_memory() >= start + 16000);

        // The control: the collector alone does not count bytes.
        let seen = ctx.total_memory();
        Gc::new(&ctx, [0u64; 1000]);
        assert_eq!(ctx.total_memory(), seen);
    });
    lua.gc_collect();
    assert_eq!(lua.total_memory(), start);
}

#[test]
fn nested_states_count_their_own() {
    let mut outer = Lua::empty();
    let mut inner = Lua::empty();
    let (outer_start, inner_start) = (outer.total_memory(), inner.total_memory());
    outer.enter(|a| {
        inner.enter(|b| {
            memory::alloc(&a, [0u64; 100]);
            memory::alloc(&b, [0u64; 1000]);
        });
        memory::alloc(&a, [0u64; 100]);
    });
    let (outer_grew, inner_grew) = (
        outer.total_memory() - outer_start,
        inner.total_memory() - inner_start,
    );
    assert!((1600..2000).contains(&outer_grew), "{outer_grew}");
    assert!((8000..8200).contains(&inner_grew), "{inner_grew}");

    // A panic inside a state leaves the outer one registered.
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        inner.enter(|_| panic!("on purpose"));
    }));
    assert!(caught.is_err());
    let start = outer.total_memory();
    outer.enter(|a| memory::alloc(&a, [0u64; 100]).len());
    assert!(outer.total_memory() >= start + 800);
}
