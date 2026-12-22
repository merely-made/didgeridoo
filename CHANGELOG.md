## [Unreleased]

* The count of a state's memory no longer needs `unsafe` pointer casts, and
  interned strings and threads are held by `GcWeak` instead of by address:
  * `Context::alloc` and `memory::alloc` return `Gc<Counted<T>>`. It derefs to
    `T`; to write, `p.borrow_mut(&ctx)` on a `Gc<RefLock<T>>` becomes
    `Counted::write(&ctx, p).unlock().borrow_mut()`.
  * `UpValueInner` is a struct, and `StringInner` is not `Copy`. `TableState`
    and `FunctionPrototype` have a private field, so only their constructors make
    them.
  * The box of a dead interned string or thread is freed in the collection after
    the one that finds it. It counts as held until then, and brings that
    collection forward.

## [0.4.0]

The first release under this name, and the first of the fork. It begins at
piccolo 0.3.3.

* `gc-arena` is 0.7, from crates.io. That version counts live pointers and not
  bytes, so each state now keeps its own count of the memory it holds:
  * `Lua::total_memory`, `collectgarbage("count")` and the heap ceiling of
    `drive` still report bytes. `Lua::gc_metrics` counts pointers only.
  * `Context::alloc` and `memory::alloc` allocate a value the count includes. An
    embedder should use them in place of `Gc::new`, which it does not see.
  * `memory::MetricsAlloc` replaces `gc_arena::allocator_api::MetricsAlloc`, in
    `Stack::new`, `Stack::drain` and `Closure::from_parts` among others. The
    boxed slices of a `FunctionPrototype` are wrapped in `memory::Traced`.
  * `CallbackFn`, `Singleton`, `Any` and `UserData` take `Collect<'gc>`, and
    `Sequence` has `gc_arena::collect::DynCollect<'gc>` as its supertrait.
  * `InternedStringSet::new` is private; use `Context::interned_strings`.
* Collection is paced by bytes as well as by pointers, so a script that makes a
  few large strings is collected as readily as one that makes many small tables.
  A dead interned string is freed in the first collection to find it, not the
  second.

* The packages are `didgeridoo` and `didgeridoo-util`, and the library paths are
  `didgeridoo::` and `didgeridoo_util::`. They were `piccolo` and `piccolo-util`,
  the names of the upstream this fork tracks. `_VERSION` still reads `piccolo`.

* `table.sort` and `table.move` compile on first use. Each state registers native
  placeholders under both names; the first call compiles the Lua source, replaces
  the placeholder in the `table` table (unless the script has already replaced it)
  and calls the compiled function. A state that never sorts or moves skips the
  compile: `Lua::core()` drops from about 220 us to about 24 us. `pairs(table)`,
  `rawget` and `type` see a function under both names throughout; behaviour is
  otherwise the same.

* `didgeridoo::drive` steps an executor under `DriveLimits` (a fuel budget, `None`
  for none, and a heap ceiling in bytes) and returns the fuel spent, or a
  `DriveError`: `OutOfFuel`, `OverHeap` or `Runtime`. It spends fuel in slices
  of 4,096, so the collector runs between them. The heap ceiling is the host's
  to choose; there is no default.
* `rand` moves from 0.8 to 0.10. `math.random` and `math.randomseed` sit behind
  the `random` feature, on by default; a host that wants repeatable scripts,
  or a target with no entropy source, leaves it off.
* String library: string method lookup (`s:sub(1, 2)`; indexing a string reads
  the `string` table), `string.rep`, `string.format` (`%d %i %u %c %x %X %o %e %E
  %f %F %g %G %a %A %q %s %%`, with flags, width and precision; `%s` honours
  `__tostring`), and the Lua 5.4 pattern functions `string.find`, `match`,
  `gmatch` and `gsub`. The matcher has no native recursion; a call that takes
  more than 32 million matcher steps fails with an error, a pattern with more
  than 200 pending backtracking points fails with "pattern too complex", and
  matcher work is charged to fuel. `pack`, `unpack`, `packsize`, `dump` and
  `utf8` are still absent.
* Float maths is libm's: `^` and `math.exp`, `log`, `sin`, `cos`, `tan`, `asin`,
  `acos` and `atan` call the `libm` crate, not the platform's C library, so a
  script computes the same bits on every target. The two differ by one unit in
  the last place in up to a tenth of results. `math.log(x, 2)` and
  `math.log(x, 10)` use `log2` and `log10`, as Lua 5.4 does.
* `utf8.len(s [, i [, j]])` counts characters, where `#s` counts bytes; it is the
  `utf8` library's only function so far, and has no `lax` argument.
* A state carries a string limit, `Context::max_string_bytes`, 1 GiB
  (`DEFAULT_MAX_STRING_BYTES`) until the embedder calls
  `set_max_string_bytes`. `..`, `string.rep`, `string.format`,
  `string.gsub` and `table.concat` refuse a longer result with an error a
  script can catch. Strings the embedder interns itself are not checked.

## [0.3.3]
* Bugfix to not reset live threads held in upvalues of dead threads.

## [0.3.2]

* Bugfix for tail-calling uncallable values. Fixes internal panics.
* Major bugfix for finalization, make sure to transition the collector
  immediately to `Collecting` after finalization is done. Fixes lost `Thread`
  finalization and unclosed upvalues.
* Make the `type` builtin match PUC-Rio Lua by @Jengamon.
* Fix Lua stack corruption during tail calls with less arguments than expected.
* Make function statements act like local / upvalue assignment when appropriate.
* Fix `math.random` and `math.log` to better match PUC-Rio Lua by @Jengamon.
* Fix `select` to better match PUC-Rio Lua by @Jengamon.
* Implement `math.randomseed` by @Jengamon.
* Let `__index` and `__newindex` chain through `UserData` in addition to
  `Table`.
* Implement "dead keys" to make table iteration behavior match PUC-Rio Lua.
* Implement `gc_arena::Collect` for `piccolo_util::UserDataMethods` and
  `piccolo_util::StaticUserDataMethods`.
* Implement `string.sub`, `string.lower`, `string.upper`, `string.reverse` by
  @Jengamon.
* Better match PUC-Rio Lua behavior with longstring newlines.

## [0.3.1]

Small fixups from 0.3

* Actually export `ExecutorInner`
* Add a missing `#[doc(hidden)]` around an internal macro.

## [0.3]

Huge release! Much safer `Executor` API that no longer requires recursion
from Rust -> Lua -> Rust for Rust callbacks to call Lua functions, eliminating
problems with unrestricted Rust stack usage. The `Executor` API also has a
bunch more weird powers that other implementations of Lua can't have, like "tail
resuming" other coroutines and "tail yield".

There is a new `piccolo-util` crate that adds support for some very common use
cases that are not trivial to do in `piccolo` proper:

* Serde support for convenient conversion between Rust types and Lua tables.
* "Freeze" system to safely support the common case where you need to pass
  a non-'static (and non-'gc) value into Lua. Not specific to piccolo, it is
  actually a general way of safely erasing a single lifetime parameter from a
  type (and replacing it with a runtime check).
* Super quick and simple way to wrap Rust types into a Lua userdata with
  methods.

`piccolo-util` will always be an **optional** dependency, and it may contain
code that is more opinionated or limited than vanilla `piccolo` should be.
`piccolo-util` will have opionions about things, and those opinions may be
different than yours... if it is in your way or incomplete for your use, you can
always use it as a starting point for something better.

Also includes a lot of quality of life API improvements, error message
improvements, and more!

- New `Executor` API that enables safe thread recursion and "tail resume" /
  "tail yield".
- New `piccolo-util` crate with very commonly requested, useful features that
  are too opinionated or limited to belong in `piccolo` proper.
- API changes to `Stack` to support a single, unified thread stack shared
  between Lua and callbacks, similar to PUC-Rio Lua et al.
- Upvalues no longer keep entire threads alive and instead use new gc-arena
  finalization support to become closed when threads are garbage collected.
- `IntoMultiValue` / `FromMultiValue` conversion for tuples now allows every
  element to be multi-converted rather than just the last element.
- Support the `__eq` metamethod.
- Error message improvements in lexer / parser errors (they now have line
  numbers at least!).
- API changes to second callback parameter, now an `Execution` type with `Fuel`
  access *and* also calling thread information.
- Add "chunk name" information to compiled chunks for future use in runtime
  errors / tracebacks.
- Simplified `ctx` access, most methods are now directly implemented on `Context`.
- Lots of type renames for clarity, `AnyCallback` -> `Callback`, `AnyUserData`
  -> `UserData`, `AnyValue` -> `Any`, and others.
- Add line number annotations to opcodes for future tracebacks.
- Clean up general ptr handling and allow the user to access internal `Gc`
  pointers in all cases, allows for weak pointers to all pointer types.

## [0.2]
- Allow `Thread` to be forcibly reset to a stopped state.
- Improve the `Table` API, add functions that skip `IntoValue` conversion and
  simplify `Table::next`.
- Support `__newindex`.
- Auto conversion improvements, add a `Variadic` wrapper type to indicate
  variadic multi-values instead of bare arrays.
- Add `Function::compose` and `Function::bind` for easier generic function
  handling from Rust.
- Completely track used memory within interpreter instances. Tracks both
  `gc-arena` allocated `Gc` pointers as well as all normal heap allocations
  using `gc-arena` external allocation tracking.
- `Fuel` system to limit the execution time of Lua code.
- Properly handle `...` in table constructors.
- Implement `table.select('#')`, `table.pack`, and `table.unpack`.
- Fix local function declarations to be visible in their own function body.
- Guard against arbitrary recursion depth of callbacks (only ever a risk for
  Threads calling callbacks on *other* Threads, aka Lua coroutines).

## [0.1.1]
- Initial crates.io release
