# API Design

This page describes some general philosophies about API design that Patina attempts to uphold in order to create
safe dependable interfaces.

## Type Constrained APIs

Patina seeks to enforce parameter restrictions in the API definition to prevent the API from ever being called with
an incorrect parameter; the Rust type system enforces this at compile time instead of validating it with runtime
code. This is of course not always possible, but the below lists some common cases to design APIs with.

### Enums Instead of Unbounded Values

Rust [enums](https://doc.rust-lang.org/book/ch06-01-defining-an-enum.html) are a type unto themselves, unlike C enums
which are simply integers. Using them in API definitions allows for the compiler to enforce that a valid enum value
is being passed instead of a runtime check that a primitive type is in the correct range. These are incredibly powerful
for enforcing expectations at compile time and Patina recommends using them heavily in APIs.

For example:

```rust
# extern crate patina;
# use patina::error::EfiError;
# fn perform_action_a() {}
# fn perform_action_b() {}
# fn perform_action_c() {}
const ACTION_A:   u8 = 0;
const ACTION_B:   u8 = 1;
const ACTION_C:   u8 = 2;

fn take_action (action: u8) -> Result<(), EfiError> {
  match action {
    ACTION_A => perform_action_a(),
    ACTION_B => perform_action_b(),
    ACTION_C => perform_action_c(),
    // darn! Someone passed something not in our expected values
    _ => return Err(EfiError::InvalidParameter),
  }

  Ok(())
}
```

becomes:

```rust
# fn perform_action_a() {}
# fn perform_action_b() {}
# fn perform_action_c() {}
enum ValidActions {
  ActionA,
  ActionB,
  ActionC,
}

fn take_action (action: ValidActions) -> () {
  // hey, the compiler validated we have a valid action for us and they can't fail, so we don't even need to
  // return a result!
  match action {
    ValidActions::ActionA => perform_action_a(),
    ValidActions::ActionB => perform_action_b(),
    ValidActions::ActionC => perform_action_c(),
  }
}
```

### `NonNull` Instead of Raw Pointers

[`NonNull`](https://doc.rust-lang.org/std/ptr/struct.NonNull.html) is a Rust type that is essentially a raw pointer
that can never be `NULL`. It has properties that must be carefully considered when using it
(see the Rust documentation), but is often useful in APIs that take a raw pointer but expect the pointer to be
non-null.

For example:

```rust
# extern crate patina;
# use patina::error::EfiError;
fn free_pages (buffer: *mut usize, page_count: usize) -> Result<(), EfiError>{
  if buffer.is_null() {
    return Err(EfiError::InvalidParameter);
  }

  // free

  Ok(())
}
```

can bake that parameter expectation into the API by doing the following:

```rust
# extern crate patina;
# use core::ptr::NonNull;
# use patina::error::EfiError;
fn free_pages (buffer: NonNull<usize>, page_count: usize) -> Result<(), EfiError> {
  // No need to check if buffer is null, the compiler won't let this function be called with a null pointer!

  // free

  Ok(())
}
```

Doing this has turned a runtime error into a compile time error, which is much easier to debug and fix.

Many APIs that accept raw pointers do anticipate that the pointer could be `NULL` (for instance in the case of
optional parameters) or in `extern "efiapi" fns`, i.e. FFI functions, (because we cannot control what the external
function passes). These APIs, including all FFI functions, should not use `NonNull` but continue to accept raw pointers
and check for `NULL` at runtime.

For FFI functions, a common pattern would be to accept a raw pointer in the FFI function, validate it for being
non-null, create the `NonNull` and pass that to an internal Patina function.

### `NonZero` Instead of Primitive Types

[`NonZero`](https://doc.rust-lang.org/std/num/struct.NonZero.html) is a class of types that corresponds to primitives,
e.g. `NonZero<u8>` corresponds to `u8`, `NonZero<usize>` corresponds to `usize`, etc. These types ensure that the given
value cannot be zero. This can be used as an API parameter to have a compile time check for 0 being passed in and
fail it at that time, instead of at runtime.

Taking our earlier example:

```rust
# extern crate patina;
# use core::ptr::NonNull;
# use patina::error::EfiError;
fn free_pages (buffer: NonNull<usize>, page_count: usize) -> Result<(), EfiError> {
  if page_count == 0 {
    return Err(EfiError::InvalidParameter);
  }

  // free

  Ok(())
}
```

can become:

```rust
# extern crate patina;
# use core::{num::NonZero, ptr::NonNull};
# use patina::error::EfiError;
fn free_pages (buffer: NonNull<usize>, page_count: NonZero<usize>) -> Result<(), EfiError> {
  // No need to check page_count here, the compiler has guaranteed it is non-zero!

  // free

  Ok(())
}
```

Many APIs that take primitive types do envision having zero passed as a parameter, of course, so it is not applicable
for every API.

`NonZero` should not be used for FFI functions because we cannot check what will be passed by the caller at compile
time, which could allow for undefined behavior. Instead, FFI functions should accept the primitive type, check for zero,
then construct the `NonZero` to pass to internal Patina functions.

### Page Frame Numbers Instead of Expected Page Aligned Addresses

Page Frame Numbers (PFNs) are units of 4KB pages, e.g. address 0x1000 is PFN 0x1, address 0x12345000 is PFN 0x12345.
Many UEFI APIs operate on address that are expected to be page aligned, but they take a full address as the argument.
This leaves open the possibility of non-page aligned parameters being passed, allowing for the function to fail.

When an API expects an address parameter to be page aligned, it should instead use `PageFrameNumber` as the type.
This prevents that API from failing due to misalignment.

e.g.

```rust
# use patina::UEFI_PAGE_MASK;
# use patina::error::EfiError;
fn free_pages (address: usize, page_count: usize) -> Result<(), EfiError> {
  if address & UEFI_PAGE_MASK != 0 {
    // darn! I was hoping they wouldn't do that...
    return Err(EfiError::InvalidParameter);
  }

  // free

  Ok(())
}
```

becomes:

```rust
# use patina::error::EfiError;
# use patina::PageFrameNumber;
fn free_pages (address: PageFrameNumber, page_count: usize) -> Result<(), EfiError> {
  // hey, the API makes sure that this is a page aligned address, that's nice!

  // free

  Ok(())
}
```

`PageFrameNumber` can be used in FFI functions; in that case it will operate the same as a `usize` for the
external caller. This caller must of course have the expectation of passing a PFN and not the full address.

## Convention Constrained APIs

Patina also follows other patterns that are not compiler enforced, but are convention enforced, i.e. the compiler won't
validate that the values are within bounds, but the developer is encouraged to prevent using APIs incorrectly by the
way they are designed.

### Page Counts Instead of Expected Page Aligned Sizes

Many APIs in UEFI expect to operate on page aligned sizes. In all cases, a page count should be accepted as the
parameter instead of a size.

e.g.

```rust
# use patina::UEFI_PAGE_MASK;
# use patina::error::EfiError;
# type MemoryAttributes = u64;
# const SOME_ARBITRARY_SIZE: usize = 0x10000;
fn map_memory_range(base: usize, size: usize, attributes: MemoryAttributes) -> Result<(), EfiError> {
  if size & UEFI_PAGE_MASK != 0 {
    // non-page aligned size
    return Err(EfiError::InvalidParameter);
  }

  if size > SOME_ARBITRARY_SIZE {
    // let's also make sure this isn't too big
    return Err(EfiError::InvalidParameter);
  }

  // map

  Ok(())
}
```

becomes

```rust
# use patina::error::EfiError;
# type MemoryAttributes = u64;
# const SOME_ARBITRARY_PAGE_COUNT: usize = 16;
fn map_memory_range(base: usize, page_count: usize, attributes: MemoryAttributes) -> Result<(), EfiError> {
  if page_count > SOME_ARBITRARY_PAGE_COUNT {
    // even though we are guaranteed to have a page count here, we should still check this isn't outrageously large
    return Err(EfiError::InvalidParameter);
  }

  // map

  Ok(())
}
```

This design pattern may be used wherever page aligned sizes are expected, including in FFI code.
