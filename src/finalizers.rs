use std::cell::RefCell;

use gc_arena::{Collect, Finalization, Gc, Mutation};

use crate::{memory, thread::ThreadInner, Thread};

#[derive(Copy, Clone, Collect)]
#[collect(no_drop)]
pub struct Finalizers<'gc>(Gc<'gc, FinalizersState<'gc>>);

impl<'gc> Finalizers<'gc> {
    pub(crate) fn new(mc: &Mutation<'gc>) -> Self {
        Finalizers(memory::alloc(
            mc,
            FinalizersState {
                threads: RefCell::default(),
            },
        ))
    }

    pub(crate) fn register_thread(&self, ptr: Gc<'gc, ThreadInner<'gc>>) {
        self.0.threads.borrow_mut().push(Gc::as_ptr(ptr));
    }

    /// First stage of two-stage finalization.
    ///
    /// This stage can cause resurrection, so the arena must be *fully re-marked* before stage two
    /// (`Finalizers::finalize`).
    pub(crate) fn prepare(&self, fc: &Finalization<'gc>) {
        for &ptr in self.0.threads.borrow().iter() {
            // SAFETY: See `FinalizersState`.
            let thread = Thread::from_inner(unsafe { Gc::from_ptr(ptr) });
            thread.resurrect_live_upvalues(fc).unwrap();
        }
    }

    /// Second stage of two-stage finalization.
    ///
    /// Assuming stage one was called (`Finalizers::prepare`) and the arena fully re-marked, this
    /// method will *not* cause any resurrection.
    ///
    /// The arena must *immediately* transition to `CollectionPhase::Collecting` afterwards to not
    /// miss any finalizers.
    pub(crate) fn finalize(&self, fc: &Finalization<'gc>) {
        self.0.threads.borrow_mut().retain(|&ptr| {
            // SAFETY: See `FinalizersState`.
            let ptr = unsafe { Gc::from_ptr(ptr) };
            if Gc::is_dead(fc, ptr) {
                Thread::from_inner(ptr).reset(fc).unwrap();
                false
            } else {
                true
            }
        });
    }
}

// Threads are held by address and not kept alive. `Lua` calls `Finalizers::finalize` between the
// end of marking and the start of every sweep, so a thread leaves the list before it is freed, and
// every address in it is good.
struct FinalizersState<'gc> {
    threads: RefCell<Vec<*const ThreadInner<'gc>>>,
}

// SAFETY: There is no `Gc` or `GcWeak` in the list, as above.
unsafe impl<'gc> Collect<'gc> for FinalizersState<'gc> {
    const NEEDS_TRACE: bool = false;
}
