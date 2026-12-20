use super::{Error, Result};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

#[derive(Default)]
pub(crate) struct Control {
    pub cancelled: AtomicBool,
    pub jobs: Mutex<BTreeSet<i64>>,
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Control>>> = const { RefCell::new(None) };
}

pub(crate) fn run<T>(control: Arc<Control>, f: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            CURRENT.with(|current| current.replace(None));
        }
    }
    CURRENT.with(|current| current.replace(Some(control)));
    let _reset = Reset;
    f()
}

pub(crate) fn is_managed() -> bool {
    CURRENT.with(|current| current.borrow().is_some())
}

pub(crate) fn checkpoint() -> Result<()> {
    CURRENT.with(|current| {
        if current
            .borrow()
            .as_ref()
            .is_some_and(|c| c.cancelled.load(Ordering::Relaxed))
        {
            Err(Error::Command("后台任务已取消".into()))
        } else {
            Ok(())
        }
    })
}

pub(crate) fn record(id: i64) {
    CURRENT.with(|current| {
        if let Some(control) = current.borrow().as_ref() {
            control.jobs.lock().unwrap().insert(id);
        }
    })
}

/// A scoped planner worker must observe the same cancellation as its caller.
pub(crate) fn current() -> Option<Arc<Control>> {
    CURRENT.with(|current| current.borrow().clone())
}
