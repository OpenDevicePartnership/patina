# Mocking

## Testing component parameters

To test a component without running the dispatcher, call its `entry_point` from a unit test in the
component's module. Keep the mocks in the test and pass **borrowed parameters** to the component.
The component consumes the parameters, but you can still inspect the mocks when it returns.

Enable `mockall` on `patina` in your crate's **dev-dependencies**. Use the same Patina version as
your normal dependency. This keeps the test helpers and their `std` dependency out of firmware builds.

```toml
[dev-dependencies]
patina = { version = "25", features = ["mockall"] }
```

Import both helpers from `patina::component::prelude`:

- `MockConfig::new(value)` starts unlocked. Pass `as_config_mut()` to a writer, then check the
  value with `as_config()` and the lock state with `is_locked()`.
- `MockCommands::default()` starts empty. Pass `as_commands()` to a component, then use
  `apply(&mut storage)` to run the queued commands in order. Applying the queue drains it.

### Checking the handoff between two components

Suppose a platform limits the boot menu timeout to 30 seconds. `LimitTimeout` enforces that policy
and locks the configuration. `PublishBootMenu` reads the result and registers a service. By checking
the timeout **before** calling the publisher, the test distinguishes a policy error from a service
registration error.

```rust
# extern crate patina;
use patina::component::{Storage, component, prelude::*};

#[derive(Default)]
struct BootTimeout(u32);

struct LimitTimeout;

#[component]
impl LimitTimeout {
    fn entry_point(self, mut timeout: ConfigMut<BootTimeout>) -> Result<()> {
        timeout.0 = timeout.0.min(30);
        timeout.lock();
        Ok(())
    }
}

#[derive(IntoService)]
#[service(BootMenu)]
struct BootMenu {
    timeout_seconds: u32,
}

struct PublishBootMenu;

#[component]
impl PublishBootMenu {
    fn entry_point(self, timeout: Config<BootTimeout>, mut commands: Commands) -> Result<()> {
        commands.add_service(BootMenu { timeout_seconds: timeout.0 });
        Ok(())
    }
}

# fn main() {
let mut timeout = MockConfig::new(BootTimeout(90));
let mut commands = MockCommands::default();
let mut storage = Storage::new();

LimitTimeout.entry_point(timeout.as_config_mut()).unwrap();

// Check what the next component will see, without recreating the configuration.
assert!(timeout.is_locked());
assert_eq!(timeout.as_config().0, 30);

PublishBootMenu.entry_point(timeout.as_config(), commands.as_commands()).unwrap();

// Registration is deferred until the test applies the commands.
assert!(!commands.is_empty());
assert!(storage.get_service::<BootMenu>().is_none());
commands.apply(&mut storage);
assert!(commands.is_empty());
let menu = storage.get_service::<BootMenu>().expect("boot menu was not registered");
assert_eq!(menu.timeout_seconds, 30);
# }
```

Direct calls bypass the dispatcher's availability checks. `as_config()` lets you inspect even an
unlocked value, so checking `is_locked()` catches a missing `lock()` that would otherwise go
unnoticed. Calling `as_config_mut()` after locking panics.

For an error path where the component should not register anything, start with an empty queue,
assert the expected error, then check `commands.is_empty()` **before** calling `apply()`. An empty
queue after `apply()` only tells you that the commands were drained.

## Mocking traits and other dependencies

Mocking is supported through the [`mockall`](https://crates.io/crates/mockall) crate. This crate provides multiple
ways to mock throughout your crate, including:

- [Mocking Local Traits](https://docs.rs/mockall/latest/mockall/index.html#getting-started)
- [Mocking External Traits](https://docs.rs/mockall/latest/mockall/index.html#external-traits)
- [Mocking Structs](https://docs.rs/mockall/latest/mockall/#mocking-structs)
- [Mocking Modules](https://docs.rs/mockall/latest/mockall/index.html#modules)
- [Mocking FFI Functions](https://docs.rs/mockall/latest/mockall/index.html#foreign-functions)

> **Note:** This documentation does not cover the specifics of each approach, as the `mockall` crate itself has
> extensive documentation and [examples](https://docs.rs/mockall/latest/mockall/index.html#examples) for different
> types of mocking.
