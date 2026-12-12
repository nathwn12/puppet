use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

static REGISTRY: LazyLock<Mutex<HashMap<String, Arc<AtomicBool>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

thread_local! {
    static CURRENT: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

fn reg() -> MutexGuard<'static, HashMap<String, Arc<AtomicBool>>> {
    REGISTRY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn register(id_key: &str) -> Arc<AtomicBool> {
    let token = Arc::new(AtomicBool::new(false));
    reg().insert(id_key.to_string(), token.clone());
    token
}

pub fn remove(id_key: &str) {
    reg().remove(id_key);
}

pub fn cancel(id_key: &str) {
    if let Some(t) = reg().get(id_key) {
        t.store(true, Ordering::SeqCst);
    }
}

pub fn get(id_key: &str) -> Option<Arc<AtomicBool>> {
    reg().get(id_key).cloned()
}

pub fn current_token() -> Option<Arc<AtomicBool>> {
    CURRENT.with(|c| c.borrow().clone())
}

pub fn token_cancelled(token: &AtomicBool) -> bool {
    token.load(Ordering::SeqCst)
}

pub fn set_current(token: Arc<AtomicBool>) {
    CURRENT.with(|c| *c.borrow_mut() = Some(token));
}

pub fn clear_current() {
    CURRENT.with(|c| *c.borrow_mut() = None);
}

pub fn cancelled() -> bool {
    CURRENT.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(|t| t.load(Ordering::SeqCst))
    })
}
