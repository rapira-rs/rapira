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

/// Register a cleanup hook that runs on guard drop or process cleanup.
/// Hooks run under the registry lock so a forced exit waits for a hook in progress.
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

/// Run all remaining cleanup hooks in reverse registration order.
/// A blocking task can still hold a guard after its runtime stops.
pub fn cleanup() {
    registry().run_all();
}

/// Run all remaining cleanup hooks and terminate the process with `libc::_exit`.
/// Keep the registry lock until process exit so a concurrent exit waits for cleanup.
pub fn exit(code: i32) -> ! {
    let mut registry = registry();
    registry.run_all();
    // SAFETY: Immediate termination skips C and Rust exit handlers.
    unsafe { libc::_exit(code) }
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn drop_runs_one_hook_and_cleanup_runs_the_rest_in_reverse_order() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        cleanup();

        let (tx, rx) = std::sync::mpsc::channel();
        let record = |name| {
            let tx = tx.clone();
            register(move || tx.send(name).unwrap())
        };
        let first = record("first");
        let middle = record("middle");
        let failing_drop = register(|| panic!("failed drop cleanup"));
        let failing_exit = register(|| panic!("failed exit cleanup"));
        let last = record("last");

        drop(middle);
        assert_eq!(rx.try_recv().unwrap(), "middle");
        drop(failing_drop);
        assert!(rx.try_recv().is_err());

        cleanup();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), ["last", "first"]);

        drop([first, failing_exit, last]);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn guard_drop_preserves_lifo_order_for_remaining_hooks() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        cleanup();

        struct Case {
            name: &'static str,
            drop_index: usize,
            want_dropped: &'static str,
            want_order: &'static [&'static str],
        }
        let cases = [
            Case {
                name: "dropping first of three runs A then C before B",
                drop_index: 0,
                want_dropped: "A",
                want_order: &["C", "B"],
            },
            Case {
                name: "dropping middle of three runs B then C before A",
                drop_index: 1,
                want_dropped: "B",
                want_order: &["C", "A"],
            },
            Case {
                name: "dropping last of three runs C then B before A",
                drop_index: 2,
                want_dropped: "C",
                want_order: &["B", "A"],
            },
        ];

        for case in cases {
            let (tx, rx) = std::sync::mpsc::channel();
            let mut guards: Vec<Option<CleanupGuard>> = ["A", "B", "C"]
                .into_iter()
                .map(|label| {
                    let tx = tx.clone();
                    Some(register(move || tx.send(label).unwrap()))
                })
                .collect();
            drop(guards[case.drop_index].take());
            assert_eq!(rx.try_recv().unwrap(), case.want_dropped, "{}", case.name);
            cleanup();
            assert_eq!(
                rx.try_iter().collect::<Vec<_>>(),
                case.want_order,
                "{}",
                case.name
            );
            drop(guards);
            assert!(rx.try_recv().is_err(), "{}", case.name);
        }
    }
}
