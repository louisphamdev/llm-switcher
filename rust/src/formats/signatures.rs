//! Gemini 3 refuses a function call that comes back without its thought signature, and no client
//! carries one. The gateway keeps the newest ones by call id, in memory only.
//! <https://ai.google.dev/gemini-api/docs/generate-content/thought-signatures>

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};

/// Google accepts this in place of a signature that is lost.
pub const DUMMY: &str = "skip_thought_signature_validator";
const MAX: usize = 5000;

#[derive(Default)]
struct Store {
    by_id: HashMap<String, (u64, String)>,
    by_age: BTreeMap<u64, String>,
    next: u64,
}

thread_local! {
    static STORE: RefCell<Store> = RefCell::default();
}

pub fn remember(id: &str, signature: &str) {
    if id.is_empty() || signature.is_empty() {
        return;
    }
    STORE.with_borrow_mut(|s| {
        let age = s.next;
        s.next += 1;
        if let Some((old, _)) = s.by_id.insert(id.to_owned(), (age, signature.to_owned())) {
            s.by_age.remove(&old);
        }
        s.by_age.insert(age, id.to_owned());
        if s.by_id.len() > MAX
            && let Some((_, oldest)) = s.by_age.pop_first()
        {
            s.by_id.remove(&oldest);
        }
    });
}

pub fn lookup(id: &str) -> Option<String> {
    STORE.with_borrow(|s| s.by_id.get(id).map(|(_, signature)| signature.clone()))
}
