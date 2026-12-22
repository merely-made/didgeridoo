use std::ops;

use gc_arena::{
    arena::{CollectionPhase, Root},
    lock::Lock,
    metrics::{Metrics, Pacing},
    Arena, Collect, Finalization, Gc, Mutation, Rootable,
};

use crate::{
    finalizers::Finalizers,
    memory::{self, Counted, Ledger, Visit},
    stash::{Fetchable, Stashable},
    stdlib::{load_base, load_coroutine, load_io, load_math, load_string, load_table, load_utf8},
    string::InternedStringSet,
    thread::BadThreadMode,
    Error, ExternError, FromMultiValue, FromValue, Fuel, IntoValue, Registry, RuntimeError,
    Singleton, StashedExecutor, String, Table, TypeError, Value,
};

/// The longest string a script may build until the embedder says otherwise.
pub const DEFAULT_MAX_STRING_BYTES: usize = 1 << 30;

/// A value representing the main "execution context" of a Lua state.
///
/// It provides access to the table of global variables, the registry, the string interner, and
/// other state that most every piece of running Lua code will need access to.
///
/// It is a cheap, copyable reference type that references internal state variables inside a [`Lua`]
/// instance.
///
/// As a convenience, it also contains the [`gc_arena::Mutation`] reference provided by `gc-arena`
/// when mutating a [`gc_arena::Arena`]. This allows code that uses piccolo to accept a single `ctx:
/// Context<'gc>` parameter, rather than having to accept both the piccolo `ctx` *and* the usual
/// `mc: &Mutation<'gc>` parameter.
///
/// To access the contained [`Mutation`] context, there is a `Deref` impl on `Context` that derefs
/// to `Mutation` that can be used like so:
///
/// ```
/// # use didgeridoo::{memory, Lua};
/// # let mut lua = Lua::empty();
/// lua.enter(|ctx| {
///     // Create a new `Gc<'gc, i32>` pointer using the `&Mutation` held inside `ctx`
///     let p = memory::alloc(&ctx, 13);
/// });
/// ```
#[derive(Copy, Clone)]
pub struct Context<'gc> {
    mutation: &'gc Mutation<'gc>,
    state: &'gc State<'gc>,
}

impl<'gc> Context<'gc> {
    /// Get a reference to [`Mutation`] (the `gc-arena` mutation handle) out of the `Context`
    /// object.
    ///
    /// This can also be done automatically with `Deref` coercion.
    pub fn mutation(self) -> &'gc Mutation<'gc> {
        self.mutation
    }

    pub fn globals(self) -> Table<'gc> {
        self.state.globals
    }

    pub fn registry(self) -> Registry<'gc> {
        self.state.registry
    }

    pub fn interned_strings(self) -> InternedStringSet<'gc> {
        self.state.strings
    }

    pub fn finalizers(self) -> Finalizers<'gc> {
        self.state.finalizers
    }

    /// Allocate a value in the state's heap, counted against its memory. Calls [`memory::alloc`].
    pub fn alloc<T: Collect<'gc> + 'gc>(self, value: T) -> Gc<'gc, Counted<T>> {
        memory::alloc(&self, value)
    }

    /// The bytes this state holds, as [`Lua::total_memory`].
    pub fn total_memory(self) -> usize {
        Ledger::of(&self).bytes()
    }

    /// The longest string, in bytes, a script may build with `..`, `string.rep`,
    /// `string.format`, `string.gsub` or `table.concat`. A longer result is an error.
    pub fn max_string_bytes(self) -> usize {
        self.state.max_string_bytes.get()
    }

    /// Sets [`Context::max_string_bytes`]. Strings the embedder interns itself are not checked.
    pub fn set_max_string_bytes(self, bytes: usize) {
        Counted::write(&self, self.state.max_string_bytes)
            .unlock()
            .set(bytes);
    }

    // Calls `ctx.globals().get(key)`
    pub fn get_global<V: FromValue<'gc>>(self, key: &'static str) -> Result<V, TypeError> {
        self.state.globals.get(self, key)
    }

    // Calls `ctx.globals().get_value(key)`
    pub fn get_global_value(self, key: &'static str) -> Value<'gc> {
        self.state.globals.get_value(self, key)
    }

    // Calls `ctx.globals().set_field(key, value)`
    pub fn set_global<V: IntoValue<'gc>>(self, key: &'static str, value: V) -> Value<'gc> {
        self.state.globals.set_field(self, key, value)
    }

    /// Calls `ctx.registry().singleton::<S>(ctx)`.
    pub fn singleton<S>(self) -> &'gc Root<'gc, S>
    where
        S: for<'a> Rootable<'a> + 'static,
        Root<'gc, S>: Sized + Singleton<'gc> + Collect<'gc>,
    {
        self.state.registry.singleton::<S>(self)
    }

    /// Calls `ctx.registry().stash(ctx, s)`.
    pub fn stash<S: Stashable<'gc>>(self, s: S) -> S::Stashed {
        self.state.registry.stash(&self, s)
    }

    /// Calls `ctx.registry().fetch(f)`.
    pub fn fetch<F: Fetchable>(self, f: &F) -> F::Fetched<'gc> {
        self.state.registry.fetch(f)
    }

    /// Calls `ctx.interned_strings().intern(&ctx, s)`.
    pub fn intern(self, s: &[u8]) -> String<'gc> {
        self.state.strings.intern(&self, s)
    }

    /// Calls `ctx.interned_strings().intern_static(&ctx, s)`.
    pub fn intern_static(self, s: &'static [u8]) -> String<'gc> {
        self.state.strings.intern_static(&self, s)
    }
}

impl<'gc> ops::Deref for Context<'gc> {
    type Target = Mutation<'gc>;

    fn deref(&self) -> &Self::Target {
        self.mutation
    }
}

/// A Lua execution environment.
///
/// This is the top-level `piccolo` type. In order to load and call any Lua code, the first step is
/// to create a `Lua` instance.
pub struct Lua {
    arena: Arena<Rootable![State<'_>]>,
    ledger: Ledger,
}

impl Default for Lua {
    fn default() -> Self {
        Lua::core()
    }
}

// `gc-arena`'s own minimum sleep suits a state with the stdlib loaded. A state with a few dozen
// objects would sleep through many times its size in large strings.
const PACING: Pacing = Pacing {
    min_sleep: 32,
    ..Pacing::DEFAULT
};

impl Lua {
    /// Create a new `Lua` instance with no parts of the stdlib loaded.
    pub fn empty() -> Self {
        let ledger = Ledger::default();
        let arena =
            Arena::<Rootable![State<'_>]>::new(|mc| memory::within(mc, &ledger, || State::new(mc)));
        arena.metrics().set_pacing(PACING);
        Lua { arena, ledger }
    }

    /// Create a new `Lua` instance with the core stdlib loaded.
    pub fn core() -> Self {
        let mut lua = Self::empty();
        lua.load_core();
        lua
    }

    /// Create a new `Lua` instance with all of the stdlib loaded.
    pub fn full() -> Self {
        let mut lua = Lua::core();
        lua.load_io();
        lua
    }

    /// Load the core parts of the stdlib that do not allow performing any I/O.
    ///
    /// Calls:
    ///   - `load_base`
    ///   - `load_coroutine`
    ///   - `load_math`
    ///   - `load_string`
    ///   - `load_table`
    ///   - `load_utf8`
    pub fn load_core(&mut self) {
        self.enter(|ctx| {
            load_base(ctx);
            load_coroutine(ctx);
            load_math(ctx);
            load_string(ctx);
            load_table(ctx);
            load_utf8(ctx);
        })
    }

    /// Load the parts of the stdlib that allow I/O.
    pub fn load_io(&mut self) {
        self.enter(|ctx| {
            load_io(ctx);
        })
    }

    /// Size, in bytes, of all memory used by this Lua context.
    ///
    /// This counts every Lua value and the buffers they own. What an embedder allocates counts
    /// too, if it does so through this crate; see [`memory::alloc`].
    pub fn total_memory(&self) -> usize {
        self.ledger.bytes()
    }

    /// Finish the current collection cycle completely, calls `gc_arena::Arena::finish_cycle()`.
    pub fn gc_collect(&mut self) {
        if self.arena.collection_phase() != CollectionPhase::Sweeping {
            self.arena.finish_marking().unwrap().finalize(|fc, root| {
                root.finalizers.prepare(fc);
            });
            let ledger = &self.ledger;
            self.arena.finish_marking().unwrap().finalize(|fc, root| {
                root.finalize(fc, ledger);
            });
        }

        self.arena.finish_cycle();
        self.ledger.swept(self.arena.metrics(), &PACING);
        assert!(self.arena.collection_phase() == CollectionPhase::Sleeping);
    }

    /// The collector's own metrics, which count `Gc` pointers; [`Lua::total_memory`] counts bytes.
    pub fn gc_metrics(&self) -> &Metrics {
        self.arena.metrics()
    }

    /// Enter the garbage collection arena and perform some operation.
    ///
    /// In order to interact with Lua or do any useful work with Lua values, you must do so from
    /// *within* the garbage collection arena. All values branded with the `'gc` branding lifetime
    /// must forever live *inside* the arena, and cannot escape it.
    ///
    /// Garbage collection takes place *in-between* calls to `Lua::enter`, no garbage will be
    /// collected concurrently with accessing the arena.
    ///
    /// Automatically triggers garbage collection before returning if the allocation debt is larger
    /// than a small constant.
    pub fn enter<F, T>(&mut self, f: F) -> T
    where
        F: for<'gc> FnOnce(Context<'gc>) -> T,
    {
        // In `Gc` pointers.
        const COLLECTOR_GRANULARITY: f64 = 16.0;

        let ledger = &self.ledger;
        let visit = Visit::start(ledger, self.arena.metrics());
        let r = self
            .arena
            .mutate(|mc, state| memory::within(mc, ledger, || f(state.ctx(mc))));
        visit.finish(ledger, self.arena.metrics());
        if self.arena.metrics().allocation_debt() > COLLECTOR_GRANULARITY {
            if self.arena.collection_phase() == CollectionPhase::Sweeping {
                // Not `collect_debt`, which can run on through the next mark phase and miss the
                // finalizers.
                self.arena.cycle_debt();
                if self.arena.collection_phase() == CollectionPhase::Sleeping {
                    ledger.swept(self.arena.metrics(), &PACING);
                }
            } else {
                if let Some(marked) = self.arena.mark_debt() {
                    marked.finalize(|fc, root| {
                        root.finalizers.prepare(fc);
                    });
                    self.arena.finish_marking().unwrap().finalize(|fc, root| {
                        root.finalize(fc, ledger);
                    });
                    // Immediately transition to `CollectionPhase::Sweeping`.
                    self.arena.finish_marking().unwrap().start_sweeping();
                }
            }
        }
        r
    }

    /// A version of `Lua::enter` that expects failure and automatically converts [`Error`] into
    /// [`ExternError`], allowing the error type to escape the arena.
    pub fn try_enter<F, R>(&mut self, f: F) -> Result<R, ExternError>
    where
        F: for<'gc> FnOnce(Context<'gc>) -> Result<R, Error<'gc>>,
    {
        self.enter(move |ctx| f(ctx).map_err(Error::into_extern))
    }

    /// Run the given executor to completion.
    ///
    /// This will periodically exit the arena in order to collect garbage concurrently with running
    /// Lua code.
    pub fn finish(&mut self, executor: &StashedExecutor) -> Result<(), BadThreadMode> {
        const FUEL_PER_GC: i32 = 4096;

        loop {
            let mut fuel = Fuel::with(FUEL_PER_GC);

            if self.enter(|ctx| ctx.fetch(executor).step(ctx, &mut fuel))? {
                break;
            }
        }

        Ok(())
    }

    /// Run the given executor to completion and then take return values from the returning thread.
    ///
    /// This is equivalent to calling `Lua::finish` on an executor and then calling
    /// `Executor::take_result` yourself.
    pub fn execute<R: for<'gc> FromMultiValue<'gc>>(
        &mut self,
        executor: &StashedExecutor,
    ) -> Result<R, ExternError> {
        self.finish(executor).map_err(RuntimeError::new)?;
        self.try_enter(|ctx| ctx.fetch(executor).take_result::<R>(ctx)?)
    }
}

#[derive(Copy, Clone, Collect)]
#[collect(no_drop)]
struct State<'gc> {
    globals: Table<'gc>,
    registry: Registry<'gc>,
    strings: InternedStringSet<'gc>,
    finalizers: Finalizers<'gc>,
    max_string_bytes: Gc<'gc, Counted<Lock<usize>>>,
}

impl<'gc> State<'gc> {
    fn new(mc: &Mutation<'gc>) -> State<'gc> {
        Self {
            globals: Table::new(mc),
            registry: Registry::new(mc),
            strings: InternedStringSet::new(mc),
            finalizers: Finalizers::new(mc),
            max_string_bytes: memory::alloc(mc, Lock::new(DEFAULT_MAX_STRING_BYTES)),
        }
    }

    /// Let go of everything that is about to be freed. The arena must be fully marked, and must begin
    /// to sweep before it is next mutated.
    fn finalize(&self, fc: &Finalization<'gc>, ledger: &Ledger) {
        memory::within(fc, ledger, || {
            self.finalizers.finalize(fc);
            self.strings.forget_dead(fc);
        });
    }

    fn ctx(&'gc self, mutation: &'gc Mutation<'gc>) -> Context<'gc> {
        Context {
            mutation,
            state: self,
        }
    }
}
