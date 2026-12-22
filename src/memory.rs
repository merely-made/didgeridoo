//! The bytes a Lua state holds, counted by the state itself.
//!
//! `gc-arena` counts live `Gc` pointers, not bytes, so each [`Lua`](crate::Lua) keeps its own
//! ledger. A value counts its box with the [`Share`] it carries; a buffer allocated with
//! [`MetricsAlloc`] counts itself. Both subtract what they added when they are freed.
//!
//! Everything that allocates takes a `&Mutation`, so that is what finds the ledger: a `Lua`
//! registers its own while it is entered. A `Mutation` from any other arena finds none, and what
//! it allocates is counted nowhere.

use std::{
    alloc::Layout,
    cell::{Cell, RefCell},
    fmt,
    hash::Hash,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    ptr::{self, NonNull},
    rc::Rc,
};

use allocator_api2::{
    alloc::{AllocError, Allocator, Global},
    boxed, vec,
};
use gc_arena::{
    barrier::{self, Write},
    collect::Trace,
    metrics::{Metrics, Pacing},
    Collect, Gc, Mutation,
};
use hashbrown::{HashMap, HashTable};

/// A running total of bytes, shared by everything that adds to it.
#[derive(Clone, Default)]
pub(crate) struct Ledger(Rc<Totals>);

#[derive(Default)]
struct Totals {
    bytes: Cell<usize>,
    /// Husks of the values that this cycle's sweep drops.
    leaving: Cell<Husks>,
    /// Husks that the last sweep left, which this cycle's sweep frees.
    left: Cell<Husks>,
}

/// Boxes that outlive their values. A dead value's box stays allocated for one more cycle if a
/// `GcWeak` to it was traced in the cycle that found it dead.
#[derive(Copy, Clone, Default)]
struct Husks {
    count: usize,
    bytes: usize,
}

impl Ledger {
    pub(crate) fn bytes(&self) -> usize {
        self.0.bytes.get()
    }

    pub(crate) fn add(&self, bytes: usize) {
        self.0.bytes.set(self.bytes().saturating_add(bytes));
    }

    pub(crate) fn sub(&self, bytes: usize) {
        debug_assert!(self.bytes() >= bytes, "more bytes freed than were counted");
        self.0.bytes.set(self.bytes().saturating_sub(bytes));
    }

    /// Settle up after a sweep, before the state is next entered.
    ///
    /// `gc-arena` sleeps until the state has made some share of the `Gc`s it kept. It kept the
    /// husks, which are garbage already made, so take them out of the share and off the wait.
    pub(crate) fn swept(&self, metrics: &Metrics, pacing: &Pacing) {
        let husks = self.0.leaving.take();
        self.sub(self.0.left.replace(husks).bytes);

        let sleep = |gcs: usize| (gcs as f64 * pacing.sleep_factor).max(pacing.min_sleep as f64);
        let kept = metrics.total_gc_count();
        let wait = sleep(kept.saturating_sub(husks.count)) - husks.count as f64;
        metrics.adjust_debt(sleep(kept) - wait.max(0.0));
    }

    /// The ledger of the `Lua` that `mc` belongs to.
    pub(crate) fn of(mc: &Mutation<'_>) -> Self {
        let mutation = address(mc);
        ENTERED.with_borrow(|entered| {
            let mut states = entered.iter().rev();
            match states.find(|(at, _)| *at == mutation) {
                Some((_, ledger)) => ledger.clone(),
                None => Self::default(),
            }
        })
    }
}

thread_local! {
    /// The states being entered on this thread, innermost last. They nest when a callback enters
    /// another `Lua`.
    static ENTERED: RefCell<Vec<(*const (), Ledger)>> = const { RefCell::new(Vec::new()) };
}

fn address(mc: &Mutation<'_>) -> *const () {
    ptr::from_ref(mc).cast()
}

/// Run `f` with `ledger` as the one that allocations through `mc` count in.
pub(crate) fn within<R>(mc: &Mutation<'_>, ledger: &Ledger, f: impl FnOnce() -> R) -> R {
    struct Leave;

    impl Drop for Leave {
        fn drop(&mut self) {
            ENTERED.with_borrow_mut(Vec::pop);
        }
    }

    ENTERED.with_borrow_mut(|entered| entered.push((address(mc), ledger.clone())));
    let _leave = Leave;
    f()
}

/// The size of the allocation behind a `Gc<T>`: `gc-arena`'s two-word header, then the value.
pub(crate) const fn box_bytes<T>() -> usize {
    match Layout::new::<[usize; 2]>().extend(Layout::new::<T>()) {
        Ok((layout, _)) => layout.size(),
        Err(_) => panic!("layout too large"),
    }
}

/// Bytes that a value counts against its state, given back when it is dropped.
#[derive(Collect)]
#[collect(require_static)]
pub struct Share {
    ledger: Ledger,
    bytes: Cell<usize>,
}

impl Share {
    pub(crate) fn new(mc: &Mutation<'_>, bytes: usize) -> Self {
        let ledger = Ledger::of(mc);
        ledger.add(bytes);
        Self {
            ledger,
            bytes: Cell::new(bytes),
        }
    }

    /// The share of a value that holds one, and will be the `T` in a `Gc<T>`.
    pub(crate) fn of_box<T>(mc: &Mutation<'_>) -> Self {
        Self::new(mc, box_bytes::<T>())
    }

    pub(crate) fn bytes(&self) -> usize {
        self.bytes.get()
    }

    /// Leave `box_bytes` counted for as long as the box will outlive its value. For a value that
    /// the coming sweep will drop, and that a traced `GcWeak` points to.
    pub(crate) fn leave_husk(&self, box_bytes: usize) {
        self.bytes.set(self.bytes.get() - box_bytes);
        let leaving = &self.ledger.0.leaving;
        let Husks { count, bytes } = leaving.get();
        leaving.set(Husks {
            count: count + 1,
            bytes: bytes + box_bytes,
        });
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        self.ledger.sub(self.bytes.get());
    }
}

impl fmt::Debug for Share {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Share").field(&self.bytes.get()).finish()
    }
}

/// A value with the [`Share`] that counts its box. Made by [`alloc`].
#[derive(Debug, Collect)]
#[collect(no_drop)]
pub struct Counted<T> {
    value: T,
    _share: Share,
}

impl<T> Counted<T> {
    /// The value behind a write barrier, as `Gc::write` gives for a plain `Gc<T>`.
    ///
    /// To change a `RefLock`, for example: `Counted::write(&ctx, p).unlock().borrow_mut()`.
    pub fn write<'gc>(mc: &Mutation<'gc>, this: Gc<'gc, Self>) -> &'gc Write<T> {
        barrier::field!(Gc::write(mc, this), Counted, value)
    }
}

impl<T> Deref for Counted<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

/// Allocate a value in the state's heap, counted against its memory.
///
/// Use this, or [`Context::alloc`](crate::Context::alloc), instead of `Gc::new`: a pointer from
/// `Gc::new` is collected like any other, but [`Lua::total_memory`](crate::Lua::total_memory) and
/// the ceiling in [`DriveLimits`](crate::DriveLimits) cannot see it. Neither counts what the value
/// owns outside the heap, such as a `std` `Vec`; allocate that with [`MetricsAlloc`].
///
/// A value that is dead but still held by a `GcWeak` stops counting one collection before its
/// box is freed.
pub fn alloc<'gc, T: Collect<'gc> + 'gc>(mc: &Mutation<'gc>, value: T) -> Gc<'gc, Counted<T>> {
    let _share = Share::of_box::<Counted<T>>(mc);
    Gc::new(mc, Counted { value, _share })
}

/// An allocator that counts its bytes against the state it was made in.
#[derive(Clone)]
pub struct MetricsAlloc<'gc> {
    ledger: Ledger,
    // Branded so that a buffer stays in the arena that counts it.
    _marker: PhantomData<Cell<&'gc ()>>,
}

impl<'gc> MetricsAlloc<'gc> {
    pub fn new(mc: &Mutation<'gc>) -> Self {
        Self::unbranded(mc)
    }

    /// An allocator with any brand, for a type that is branded some other way.
    pub(crate) fn unbranded(mc: &Mutation<'_>) -> Self {
        Self {
            ledger: Ledger::of(mc),
            _marker: PhantomData,
        }
    }
}

impl fmt::Debug for MetricsAlloc<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MetricsAlloc")
    }
}

// SAFETY: every call is `Global`'s own; the ledger changes nothing about the memory.
unsafe impl Allocator for MetricsAlloc<'_> {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        let ptr = Global.allocate(layout)?;
        self.ledger.add(layout.size());
        Ok(ptr)
    }

    fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        let ptr = Global.allocate_zeroed(layout)?;
        self.ledger.add(layout.size());
        Ok(ptr)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        self.ledger.sub(layout.size());
        unsafe { Global.deallocate(ptr, layout) }
    }

    unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old: Layout,
        new: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        let ptr = unsafe { Global.grow(ptr, old, new)? };
        self.ledger.add(new.size() - old.size());
        Ok(ptr)
    }

    unsafe fn grow_zeroed(
        &self,
        ptr: NonNull<u8>,
        old: Layout,
        new: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        let ptr = unsafe { Global.grow_zeroed(ptr, old, new)? };
        self.ledger.add(new.size() - old.size());
        Ok(ptr)
    }

    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old: Layout,
        new: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        let ptr = unsafe { Global.shrink(ptr, old, new)? };
        self.ledger.sub(old.size() - new.size());
        Ok(ptr)
    }
}

/// A container allocated with [`MetricsAlloc`] that the collector can trace.
///
/// `gc-arena` implements `Collect` only for containers in the global allocator.
#[derive(Debug, Clone)]
pub struct Traced<C>(pub C);

impl<C> Deref for Traced<C> {
    type Target = C;

    fn deref(&self) -> &C {
        &self.0
    }
}

impl<C> DerefMut for Traced<C> {
    fn deref_mut(&mut self) -> &mut C {
        &mut self.0
    }
}

impl<C> From<C> for Traced<C> {
    fn from(container: C) -> Self {
        Self(container)
    }
}

// SAFETY (all four): every element is traced, and the allocator holds no `Gc`.
unsafe impl<'gc, T: Collect<'gc>> Collect<'gc> for Traced<vec::Vec<T, MetricsAlloc<'gc>>> {
    const NEEDS_TRACE: bool = T::NEEDS_TRACE;

    fn trace<C: Trace<'gc>>(&self, cc: &mut C) {
        cc.trace(self.0.as_slice());
    }
}

unsafe impl<'gc, T: Collect<'gc>> Collect<'gc> for Traced<boxed::Box<[T], MetricsAlloc<'gc>>> {
    const NEEDS_TRACE: bool = T::NEEDS_TRACE;

    fn trace<C: Trace<'gc>>(&self, cc: &mut C) {
        cc.trace(&*self.0);
    }
}

unsafe impl<'gc, T: Collect<'gc>> Collect<'gc> for Traced<HashTable<T, MetricsAlloc<'gc>>> {
    const NEEDS_TRACE: bool = T::NEEDS_TRACE;

    fn trace<C: Trace<'gc>>(&self, cc: &mut C) {
        for v in self.0.iter() {
            cc.trace(v);
        }
    }
}

unsafe impl<'gc, K, V, S> Collect<'gc> for Traced<HashMap<K, V, S, MetricsAlloc<'gc>>>
where
    K: Collect<'gc> + Eq + Hash,
    V: Collect<'gc>,
    S: 'static,
{
    const NEEDS_TRACE: bool = K::NEEDS_TRACE || V::NEEDS_TRACE;

    fn trace<C: Trace<'gc>>(&self, cc: &mut C) {
        for (k, v) in self.0.iter() {
            cc.trace(k);
            cc.trace(v);
        }
    }
}

/// What the heap held when it was entered, to tell the collector what the visit cost.
///
/// `gc-arena` charges one unit of debt for each `Gc`, so a state that makes a few large buffers
/// owes almost nothing. A visit here owes the larger of the `Gc`s it made and its bytes' share of
/// the heap, in `Gc`s: a visit that doubles the bytes owes as much as one that doubles the `Gc`s.
pub(crate) struct Visit {
    bytes: usize,
    gcs: usize,
}

impl Visit {
    pub(crate) fn start(ledger: &Ledger, metrics: &Metrics) -> Self {
        Self {
            bytes: ledger.bytes(),
            gcs: metrics.total_gc_count(),
        }
    }

    pub(crate) fn finish(self, ledger: &Ledger, metrics: &Metrics) {
        let (bytes, gcs) = (ledger.bytes(), metrics.total_gc_count());
        let grown = bytes.saturating_sub(self.bytes);
        if grown == 0 {
            return;
        }
        let made = (gcs - self.gcs) as f64;
        let share = grown as f64 / bytes as f64 * gcs as f64;
        // One cycle's work is less than one unit a `Gc`. Debt past that would only be inherited,
        // and keep the collector running after the allocation stops.
        let room = gcs as f64 - metrics.allocation_debt();
        let extra = (share - made).min(room);
        if extra > 0.0 {
            metrics.adjust_debt(extra);
        }
    }
}
