//! Every handle given to a plug-in is the address of a boxed host object. Plug-ins pass them back
//! and sometimes pass the wrong one (an image where a clip goes, a handle after its release), so
//! each is registered with its kind and checked before it is dereferenced.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, PoisonError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    PropertySet,
    Effect,
    ParamSet,
    Param,
    Clip,
    Memory,
    Mutex,
    /// An overlay interact (descriptor or instance).
    Interact,
    /// A Draw Suite context, live during one draw action.
    DrawContext,
}

fn table() -> std::sync::MutexGuard<'static, HashMap<usize, Kind>> {
    static TABLE: OnceLock<Mutex<HashMap<usize, Kind>>> = OnceLock::new();
    TABLE.get_or_init(Default::default).lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn register(addr: usize, kind: Kind) {
    table().insert(addr, kind);
}

pub fn unregister(addr: usize) {
    table().remove(&addr);
}

pub fn is_live(addr: usize, kind: Kind) -> bool {
    addr != 0 && table().get(&addr) == Some(&kind)
}
