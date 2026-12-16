# Packed runtime atoms

This patch is based on the single-core performance update, after the previous
combinational memoisation update. It is a host representation change, not a
new simulated hardware encoding or a pipeline timing change.

## Image versus runtime

- `program::Atom` remains the compiler-image enum, so existing MicroHs images
  using `use Atom::*` and `Program { heap_img, comb_img }` still work. The
  unused `Spe` and `SpeCell` have been removed (including the old Reducer
  speculation helpers and playground import). Images using speculation are
  not supported. `Con`, `Tab`, `Try`, and `E` are retained: the simulator has
  legacy execution cases for the first three, and existing images use `E`.
- `program::PackedAtom` is the runtime type. Hardware modules import it as
  `Atom` where convenient, and import the image enum as `SourceAtom` for
  image-loading methods and tests. `pack_app()` converts and NOP-pads image
  cells exactly once at heap/ROM initialization, rather than per step.
- `App = [PackedAtom; APP_LENGTH]`. With APP_LENGTH=8, this is exactly 64
  bytes. All existing registers, RAMs, FIFOs, cache keys and packet payloads
  storing an App now use this layout. The standalone spark FIFO also stores
  PackedAtom. GlobalAddr outside packed atoms retains its existing API.

## Host bit layout (not the future RTL wire format)

| Bits | Meaning |
|---|---|
| 3:0 | Tag (NOP = 0) |
| 35:4 | 32-bit payload: full signed i32 bits or unsigned address/index; PRM opcode or error byte in low bits |
| 43:36 | Auxiliary byte: COM/CON arity, TAB free vars, FETCHME X coordinate, or flags |
| 51:44 | Auxiliary byte: FETCHME Y coordinate or CON field count |
| 63:52 | Reserved zero |

PTR uses bits 36 and 37 for unique and new-cell respectively. ARG uses bit
36 for unique; PRM uses bit 36 for reverse. The flags of other tags cannot
be confused with pointers because all tests include the tag. Each constructor
sets unused bits to zero. Negative i32 values are preserved through u32 bit
conversion. Address/index values above u32::MAX, and CON field counts above
255, fail explicitly even in release mode. Existing heap/ROM configurations
are far smaller than these bounds. There is no unsafe code or transmutation.

## Cycle-equivalence contract

- Hot paths inspect the packed tag and payload directly. Pointer dashing
  clears the unique bit only on a local non-template pointer, exactly as
  before. The Reducer uses this same rule when instantiating ARGs.
- All constructors are canonical, so whole-word equality compares the
  full original logical atom (including both PTR flags). Memoisation keys
  therefore retain their original dependency semantics.
- `Debug` and `Display` delegate to the original enum's formatting, keeping
  protocol traces and statistics output compatible. Decoding is not needed
  during ordinary graph reduction or GC.
- No changes to the two-pass wiring order, clocked RAM/stack operations,
  GC policy, FISH scheduling, NoC arbitration, stats settings or main timer.
  No new dependencies.

## Validation on the development machine

Run `cargo test --bin ouros-simulator` and `cargo test --bin noc_eval`.
The new packed-atom tests assert sizes, compare encode/decode and predicates
against enum semantics, exercise integer/address extremes and all flag
combinations, and test dashing and par. Existing GC, cached/uncached,
dereference and FISH integration tests are retained and use the packed type.
Then run the same Fib 27 configuration and compare the simulated cycle
count, result, reductions, allocation/GC statistics and measured host time
against the 4.0s baseline. Also run the FISH smoke test and compare the trace.

The patch is statically reviewed but has not been compiled/run in the
artifact environment (no Rust toolchain or Cargo manifest in the source ZIP).
