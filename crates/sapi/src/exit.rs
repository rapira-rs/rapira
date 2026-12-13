//! Process cleanup for resources that can outlive the server.

use std::sync::{Mutex, MutexGuard};

struct Hook {
    id: u64,
    action: Box<dyn FnOnce() + Send>,
}

impl Hook {
    fn run(self) {
        // A panic in one hook must not skip the remaining hooks.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(self.action));
    }
}

struct Registry {
    next: u64,
    hooks: Vec<Hook>,
}

impl Registry {
    fn run_all(&mut self) {
        while let Some(hook) = self.hooks.pop() {
            hook.run();
        }
    }
}

fn registry() -> MutexGuard<'static, Registry> {
    static CLEANUPS: Mutex<Registry> = Mutex::new(Registry {
        next: 0,
        hooks: Vec::new(),
    });
    CLEANUPS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Run the hook on drop if process cleanup did not run it first.
pub struct CleanupGuard {
    id: u64,
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        let mut registry = registry();
        if let Some(pos) = registry.hooks.iter().position(|hook| hook.id == self.id) {
            registry.hooks.remove(pos).run();
        }
    }
}

/// Hooks run under the registry lock. A forced exit waits for a hook in progress.
/// A hook must not call the registry or drop another guard.
#[must_use]
pub fn register(action: impl FnOnce() + Send + 'static) -> CleanupGuard {
    let mut registry = registry();
    let id = registry.next;
    registry.next += 1;
    registry.hooks.push(Hook {
        id,
        action: Box::new(action),
    });
    CleanupGuard { id }
}

/// A blocking task can still hold a guard after its runtime stops.
pub fn cleanup() {
    registry().run_all();
}

/// Keep the lock until process exit so a concurrent exit waits for cleanup.
pub fn exit(code: i32) -> ! {
    let mut registry = registry();
    registry.run_all();
    // SAFETY: Immediate termination skips C and Rust exit handlers.
    unsafe { libc::_exit(code) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_runs_one_hook_and_exit_runs_the_rest_in_reverse_order() {
        let (tx, rx) = std::sync::mpsc::channel();
        let record = |name| {
            let tx = tx.clone();
            register(move || tx.send(name).unwrap())
        };
        let first = record("first");
        let middle = record("middle");
        let failing = register(|| panic!("failed cleanup"));
        let last = record("last");

        drop(middle);
        assert_eq!(rx.try_recv().unwrap(), "middle");
        cleanup();
        drop([first, failing, last]);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), ["last", "first"]);
    }
}
