//! OFX property sets: string-keyed, multi-dimensional int / double / string / pointer values.
//!
//! Plug-ins hold on to the `char *` they read from a string property, so strings are stored as
//! `CString`s, whose heap buffers stay put until that value is replaced or the set is dropped.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_void};
use std::sync::{Mutex, PoisonError};

use crate::ffi::*;
use crate::handles::{self, Kind};

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Int(Vec<i32>),
    Double(Vec<f64>),
    Str(Vec<CString>),
    Ptr(Vec<usize>),
}

impl Value {
    pub fn len(&self) -> usize {
        match self {
            Value::Int(v) => v.len(),
            Value::Double(v) => v.len(),
            Value::Str(v) => v.len(),
            Value::Ptr(v) => v.len(),
        }
    }
}

/// A property set. Created boxed so its address, the handle plug-ins see, never moves.
#[derive(Debug, Default)]
pub struct PropertySet {
    values: Mutex<BTreeMap<String, Value>>,
}

impl PropertySet {
    pub fn new() -> Box<PropertySet> {
        let set = Box::new(PropertySet::default());
        handles::register(set.as_ref() as *const PropertySet as usize, Kind::PropertySet);
        set
    }
    pub fn handle(&self) -> OfxPropertySetHandle {
        self as *const PropertySet as OfxPropertySetHandle
    }
    /// The live set behind `h`, or `None` for a pointer we never handed out.
    pub fn from_handle<'a>(h: OfxPropertySetHandle) -> Option<&'a PropertySet> {
        if !handles::is_live(h as usize, Kind::PropertySet) {
            return None;
        }
        // SAFETY: `h` is the address of a live boxed `PropertySet`: it is registered in `new`
        // and unregistered in `Drop` before the box is freed. Callers use the reference within
        // one suite call, while the owning object is alive.
        #[allow(unsafe_code)]
        Some(unsafe { &*(h as *const PropertySet) })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Value>> {
        self.values.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set(&self, name: &str, value: Value) {
        self.lock().insert(name.to_string(), value);
    }
    pub fn set_int(&self, name: &str, v: i32) {
        self.set(name, Value::Int(vec![v]));
    }
    pub fn set_ints(&self, name: &str, v: &[i32]) {
        self.set(name, Value::Int(v.to_vec()));
    }
    pub fn set_double(&self, name: &str, v: f64) {
        self.set(name, Value::Double(vec![v]));
    }
    pub fn set_doubles(&self, name: &str, v: &[f64]) {
        self.set(name, Value::Double(v.to_vec()));
    }
    pub fn set_str(&self, name: &str, v: &str) {
        self.set(name, Value::Str(vec![cstring(v)]));
    }
    pub fn set_strs(&self, name: &str, v: &[&str]) {
        self.set(name, Value::Str(v.iter().map(|s| cstring(s)).collect()));
    }
    pub fn set_ptr(&self, name: &str, v: *const c_void) {
        self.set(name, Value::Ptr(vec![v as usize]));
    }
    /// Removes a property (a plug-in reading it gets `kOfxStatErrUnknown`).
    pub fn remove(&self, name: &str) {
        self.lock().remove(name);
    }
    #[cfg(test)]
    pub fn get(&self, name: &str) -> Option<Value> {
        self.lock().get(name).cloned()
    }
    pub fn int(&self, name: &str) -> Option<i32> {
        match self.lock().get(name)? {
            Value::Int(v) => v.first().copied(),
            Value::Double(v) => v.first().map(|d| *d as i32),
            _ => None,
        }
    }
    pub fn ints(&self, name: &str) -> Vec<i32> {
        match self.lock().get(name) {
            Some(Value::Int(v)) => v.clone(),
            Some(Value::Double(v)) => v.iter().map(|d| *d as i32).collect(),
            _ => Vec::new(),
        }
    }
    pub fn doubles(&self, name: &str) -> Vec<f64> {
        match self.lock().get(name) {
            Some(Value::Double(v)) => v.clone(),
            Some(Value::Int(v)) => v.iter().map(|i| f64::from(*i)).collect(),
            _ => Vec::new(),
        }
    }
    /// A pointer property's first value (0 when unset or NULL).
    pub fn ptr(&self, name: &str) -> usize {
        match self.lock().get(name) {
            Some(Value::Ptr(v)) => v.first().copied().unwrap_or(0),
            _ => 0,
        }
    }
    pub fn string(&self, name: &str) -> Option<String> {
        match self.lock().get(name)? {
            Value::Str(v) => v.first().map(|s| s.to_string_lossy().into_owned()),
            _ => None,
        }
    }
    pub fn strings(&self, name: &str) -> Vec<String> {
        match self.lock().get(name) {
            Some(Value::Str(v)) => v.iter().map(|s| s.to_string_lossy().into_owned()).collect(),
            _ => Vec::new(),
        }
    }
    pub fn copy_from(&self, other: &PropertySet) {
        let theirs = other.lock().clone();
        self.lock().extend(theirs);
    }

    // ---------------------------------------------------------------- suite operations

    /// `propSet*` at `index`, growing the property as needed. A value of another type replaces
    /// the property, except that ints and doubles convert (plug-ins mix them up).
    fn set_at(&self, name: &str, index: usize, value: Value) -> OfxStatus {
        // Properties are small; refuse an index that would allocate silly amounts.
        if index > 4096 {
            return kOfxStatErrBadIndex;
        }
        let mut map = self.lock();
        let entry = map.entry(name.to_string()).or_insert_with(|| empty_like(&value));
        let value = match (&*entry, value) {
            (Value::Double(_), Value::Int(v)) => Value::Double(v.iter().map(|i| f64::from(*i)).collect()),
            (Value::Int(_), Value::Double(v)) => Value::Int(v.iter().map(|d| *d as i32).collect()),
            (_, v) => v,
        };
        if std::mem::discriminant(entry) != std::mem::discriminant(&value) {
            *entry = empty_like(&value);
        }
        match (entry, value) {
            (Value::Int(dst), Value::Int(src)) => put(dst, index, src, 0),
            (Value::Double(dst), Value::Double(src)) => put(dst, index, src, 0.0),
            (Value::Str(dst), Value::Str(src)) => put(dst, index, src, CString::default()),
            (Value::Ptr(dst), Value::Ptr(src)) => put(dst, index, src, 0),
            _ => return kOfxStatErrValue,
        }
        kOfxStatOK
    }

    fn reset(&self, name: &str) -> OfxStatus {
        // Lists whose default is empty go back to empty (a plug-in rebuilding a choice's options
        // resets them first: the old ones must not linger past the new ones).
        if VARIABLE_LISTS.contains(&name) {
            return match self.lock().get_mut(name) {
                Some(v) => {
                    *v = empty_like(v);
                    kOfxStatOK
                }
                None => kOfxStatErrUnknown,
            };
        }
        match self.lock().get_mut(name) {
            Some(Value::Int(v)) => v.iter_mut().for_each(|x| *x = 0),
            Some(Value::Double(v)) => v.iter_mut().for_each(|x| *x = 0.0),
            Some(Value::Str(v)) => v.iter_mut().for_each(|x| *x = CString::default()),
            Some(Value::Ptr(v)) => v.iter_mut().for_each(|x| *x = 0),
            None => return kOfxStatErrUnknown,
        }
        kOfxStatOK
    }
}

impl Drop for PropertySet {
    fn drop(&mut self) {
        handles::unregister(self as *const PropertySet as usize);
    }
}

/// Properties of variable dimension whose default is no values (`propReset` empties them).
const VARIABLE_LISTS: [&str; 4] = ["OfxParamPropChoiceOption", "OfxParamPropChoiceOrder", "OfxParamPropPageChild", "OfxInteractPropSlaveToParam"];

fn empty_like(v: &Value) -> Value {
    match v {
        Value::Int(_) => Value::Int(Vec::new()),
        Value::Double(_) => Value::Double(Vec::new()),
        Value::Str(_) => Value::Str(Vec::new()),
        Value::Ptr(_) => Value::Ptr(Vec::new()),
    }
}

/// Writes `src` starting at `index`, padding with `fill`.
fn put<T: Clone>(dst: &mut Vec<T>, index: usize, src: Vec<T>, fill: T) {
    let end = index.saturating_add(src.len());
    if dst.len() < end {
        dst.resize(end, fill);
    }
    for (i, v) in src.into_iter().enumerate() {
        if let Some(slot) = dst.get_mut(index.saturating_add(i)) {
            *slot = v;
        }
    }
}

/// A C string for a property; interior NULs (which C can't see anyway) truncate.
pub fn cstring(s: &str) -> CString {
    let end = s.find('\0').unwrap_or(s.len());
    CString::new(s.get(..end).unwrap_or_default()).unwrap_or_default()
}

/// Reads a C string argument; `None` for NULL.
///
/// # Safety
/// `p` is NULL or a NUL-terminated string valid for the duration of the call.
#[allow(unsafe_code)]
pub unsafe fn c_str<'a>(p: *const std::ffi::c_char) -> Option<&'a str> {
    if p.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees `p` is a valid NUL-terminated string.
    unsafe { CStr::from_ptr(p) }.to_str().ok()
}

// ------------------------------------------------------------------ the property suite

#[allow(unsafe_code)]
pub mod suite {
    use super::*;
    use std::ffi::{c_char, c_int};

    pub static PROPERTY_SUITE: OfxPropertySuiteV1 = OfxPropertySuiteV1 {
        propSetPointer: set_pointer,
        propSetString: set_string,
        propSetDouble: set_double,
        propSetInt: set_int,
        propSetPointerN: set_pointer_n,
        propSetStringN: set_string_n,
        propSetDoubleN: set_double_n,
        propSetIntN: set_int_n,
        propGetPointer: get_pointer,
        propGetString: get_string,
        propGetDouble: get_double,
        propGetInt: get_int,
        propGetPointerN: get_pointer_n,
        propGetStringN: get_string_n,
        propGetDoubleN: get_double_n,
        propGetIntN: get_int_n,
        propReset: reset,
        propGetDimension: get_dimension,
    };

    /// Runs `f` with the set and property name, guarding against bad handles and panics.
    fn with(h: OfxPropertySetHandle, name: *const c_char, f: impl FnOnce(&PropertySet, &str) -> OfxStatus) -> OfxStatus {
        crate::guard(|| {
            let Some(set) = PropertySet::from_handle(h) else {
                return kOfxStatErrBadHandle;
            };
            // SAFETY: OFX passes property names as NUL-terminated string literals.
            let Some(name) = (unsafe { c_str(name) }) else {
                return kOfxStatErrUnknown;
            };
            let status = f(set, name);
            log::trace!("property {name}: {status}");
            status
        })
    }

    /// A property the plug-in reads and nobody set: often the reason a plug-in says the host
    /// lacks a feature, so it is logged when debugging.
    fn missing(name: &str) -> OfxStatus {
        log::debug!("plug-in read unknown property {name}");
        kOfxStatErrUnknown
    }

    fn index(i: c_int) -> Option<usize> {
        usize::try_from(i).ok()
    }

    unsafe extern "C" fn set_pointer(h: OfxPropertySetHandle, name: *const c_char, i: c_int, v: *mut c_void) -> OfxStatus {
        with(h, name, |s, n| index(i).map_or(kOfxStatErrBadIndex, |i| s.set_at(n, i, Value::Ptr(vec![v as usize]))))
    }
    unsafe extern "C" fn set_string(h: OfxPropertySetHandle, name: *const c_char, i: c_int, v: *const c_char) -> OfxStatus {
        // SAFETY: OFX string arguments are NUL-terminated.
        let s = unsafe { c_str(v) }.unwrap_or_default().to_string();
        with(h, name, |set, n| index(i).map_or(kOfxStatErrBadIndex, |i| set.set_at(n, i, Value::Str(vec![cstring(&s)]))))
    }
    unsafe extern "C" fn set_double(h: OfxPropertySetHandle, name: *const c_char, i: c_int, v: f64) -> OfxStatus {
        with(h, name, |s, n| index(i).map_or(kOfxStatErrBadIndex, |i| s.set_at(n, i, Value::Double(vec![v]))))
    }
    unsafe extern "C" fn set_int(h: OfxPropertySetHandle, name: *const c_char, i: c_int, v: c_int) -> OfxStatus {
        with(h, name, |s, n| index(i).map_or(kOfxStatErrBadIndex, |i| s.set_at(n, i, Value::Int(vec![v]))))
    }

    /// Copies `count` values from a C array.
    ///
    /// # Safety
    /// `p` points to `count` readable values (or `count` is 0).
    unsafe fn read_n<T: Copy>(p: *const T, count: c_int) -> Option<Vec<T>> {
        let n = usize::try_from(count).ok()?;
        if n == 0 {
            return Some(Vec::new());
        }
        if p.is_null() || n > 4096 {
            return None;
        }
        // SAFETY: the caller guarantees `count` readable values at `p`.
        Some(unsafe { std::slice::from_raw_parts(p, n) }.to_vec())
    }

    unsafe extern "C" fn set_pointer_n(h: OfxPropertySetHandle, name: *const c_char, count: c_int, v: *const *mut c_void) -> OfxStatus {
        // SAFETY: OFX: `v` holds `count` pointers.
        let Some(v) = (unsafe { read_n(v, count) }) else { return kOfxStatErrValue };
        with(h, name, |s, n| {
            s.set(n, Value::Ptr(v.iter().map(|p| *p as usize).collect()));
            kOfxStatOK
        })
    }
    unsafe extern "C" fn set_string_n(h: OfxPropertySetHandle, name: *const c_char, count: c_int, v: *const *const c_char) -> OfxStatus {
        // SAFETY: OFX: `v` holds `count` string pointers.
        let Some(v) = (unsafe { read_n(v, count) }) else { return kOfxStatErrValue };
        // SAFETY: each is a NUL-terminated string.
        let v: Vec<CString> = v.iter().map(|p| cstring(unsafe { c_str(*p) }.unwrap_or_default())).collect();
        with(h, name, |s, n| {
            s.set(n, Value::Str(v));
            kOfxStatOK
        })
    }
    unsafe extern "C" fn set_double_n(h: OfxPropertySetHandle, name: *const c_char, count: c_int, v: *const f64) -> OfxStatus {
        // SAFETY: OFX: `v` holds `count` doubles.
        let Some(v) = (unsafe { read_n(v, count) }) else { return kOfxStatErrValue };
        with(h, name, |s, n| s.set_at(n, 0, Value::Double(v)))
    }
    unsafe extern "C" fn set_int_n(h: OfxPropertySetHandle, name: *const c_char, count: c_int, v: *const c_int) -> OfxStatus {
        // SAFETY: OFX: `v` holds `count` ints.
        let Some(v) = (unsafe { read_n(v, count) }) else { return kOfxStatErrValue };
        with(h, name, |s, n| s.set_at(n, 0, Value::Int(v)))
    }

    /// Reads one value at `i` into `out`.
    fn get_one<T>(h: OfxPropertySetHandle, name: *const c_char, i: c_int, out: *mut T, pick: impl Fn(&Value, usize) -> Option<T>) -> OfxStatus {
        if out.is_null() {
            return kOfxStatErrValue;
        }
        with(h, name, |s, n| {
            let Some(v) = s.lock().get(n).cloned() else { return missing(n) };
            let Some(i) = index(i) else { return kOfxStatErrBadIndex };
            match pick(&v, i) {
                Some(x) => {
                    // SAFETY: `out` is the plug-in's non-null return location for one value.
                    unsafe { out.write(x) };
                    kOfxStatOK
                }
                None if i >= v.len() => kOfxStatErrBadIndex,
                None => kOfxStatErrValue,
            }
        })
    }

    fn pick_ptr(v: &Value, i: usize) -> Option<*mut c_void> {
        match v {
            Value::Ptr(p) => p.get(i).map(|p| *p as *mut c_void),
            _ => None,
        }
    }
    /// The returned pointer stays valid until the value is replaced (`PropertySet` doc).
    fn pick_str(v: &Value, i: usize) -> Option<*mut c_char> {
        match v {
            Value::Str(s) => s.get(i).map(|s| s.as_ptr() as *mut c_char),
            _ => None,
        }
    }
    fn pick_double(v: &Value, i: usize) -> Option<f64> {
        match v {
            Value::Double(d) => d.get(i).copied(),
            Value::Int(d) => d.get(i).map(|x| f64::from(*x)),
            _ => None,
        }
    }
    fn pick_int(v: &Value, i: usize) -> Option<c_int> {
        match v {
            Value::Int(d) => d.get(i).copied(),
            Value::Double(d) => d.get(i).map(|x| *x as c_int),
            _ => None,
        }
    }

    unsafe extern "C" fn get_pointer(h: OfxPropertySetHandle, name: *const c_char, i: c_int, out: *mut *mut c_void) -> OfxStatus {
        get_one(h, name, i, out, pick_ptr)
    }
    unsafe extern "C" fn get_string(h: OfxPropertySetHandle, name: *const c_char, i: c_int, out: *mut *mut c_char) -> OfxStatus {
        // Strings must point into the live set, not a clone: look the value up under the lock.
        if out.is_null() {
            return kOfxStatErrValue;
        }
        with(h, name, |s, n| {
            let map = s.lock();
            let Some(v) = map.get(n) else { return missing(n) };
            let Some(i) = index(i) else { return kOfxStatErrBadIndex };
            match pick_str(v, i) {
                Some(p) => {
                    // SAFETY: `out` is the plug-in's non-null return location.
                    unsafe { out.write(p) };
                    kOfxStatOK
                }
                None if i >= v.len() => kOfxStatErrBadIndex,
                None => kOfxStatErrValue,
            }
        })
    }
    unsafe extern "C" fn get_double(h: OfxPropertySetHandle, name: *const c_char, i: c_int, out: *mut f64) -> OfxStatus {
        get_one(h, name, i, out, pick_double)
    }
    unsafe extern "C" fn get_int(h: OfxPropertySetHandle, name: *const c_char, i: c_int, out: *mut c_int) -> OfxStatus {
        get_one(h, name, i, out, pick_int)
    }

    /// Reads `count` values into `out`.
    fn get_n<T>(h: OfxPropertySetHandle, name: *const c_char, count: c_int, out: *mut T, pick: impl Fn(&Value, usize) -> Option<T>) -> OfxStatus {
        let Some(n) = index(count) else { return kOfxStatErrBadIndex };
        if n > 0 && out.is_null() {
            return kOfxStatErrValue;
        }
        with(h, name, |s, name| {
            let map = s.lock();
            let Some(v) = map.get(name) else { return missing(name) };
            if n > v.len() {
                return kOfxStatErrBadIndex;
            }
            for i in 0..n {
                let Some(x) = pick(v, i) else { return kOfxStatErrValue };
                // SAFETY: the plug-in passes room for `count` values at `out`.
                unsafe { out.add(i).write(x) };
            }
            kOfxStatOK
        })
    }

    unsafe extern "C" fn get_pointer_n(h: OfxPropertySetHandle, name: *const c_char, count: c_int, out: *mut *mut c_void) -> OfxStatus {
        get_n(h, name, count, out, pick_ptr)
    }
    unsafe extern "C" fn get_string_n(h: OfxPropertySetHandle, name: *const c_char, count: c_int, out: *mut *mut c_char) -> OfxStatus {
        get_n(h, name, count, out, pick_str)
    }
    unsafe extern "C" fn get_double_n(h: OfxPropertySetHandle, name: *const c_char, count: c_int, out: *mut f64) -> OfxStatus {
        get_n(h, name, count, out, pick_double)
    }
    unsafe extern "C" fn get_int_n(h: OfxPropertySetHandle, name: *const c_char, count: c_int, out: *mut c_int) -> OfxStatus {
        get_n(h, name, count, out, pick_int)
    }
    unsafe extern "C" fn reset(h: OfxPropertySetHandle, name: *const c_char) -> OfxStatus {
        with(h, name, |s, n| s.reset(n))
    }
    unsafe extern "C" fn get_dimension(h: OfxPropertySetHandle, name: *const c_char, out: *mut c_int) -> OfxStatus {
        if out.is_null() {
            return kOfxStatErrValue;
        }
        with(h, name, |s, n| {
            let Some(len) = s.lock().get(n).map(Value::len) else { return missing(n) };
            // SAFETY: `out` is the plug-in's non-null return location.
            unsafe { out.write(c_int::try_from(len).unwrap_or(c_int::MAX)) };
            kOfxStatOK
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_grows_and_converts() {
        let s = PropertySet::new();
        assert_eq!(s.set_at("a", 2, Value::Int(vec![5])), kOfxStatOK);
        assert_eq!(s.get("a"), Some(Value::Int(vec![0, 0, 5])));
        s.set_doubles("d", &[1.0]);
        assert_eq!(s.set_at("d", 1, Value::Int(vec![3])), kOfxStatOK);
        assert_eq!(s.doubles("d"), vec![1.0, 3.0]);
        assert_eq!(s.set_at("d", 0, Value::Str(vec![cstring("x")])), kOfxStatOK);
        assert_eq!(s.string("d").as_deref(), Some("x"));
        assert_eq!(s.set_at("big", 1 << 20, Value::Int(vec![1])), kOfxStatErrBadIndex);
    }

    #[test]
    fn handles_are_checked() {
        let s = PropertySet::new();
        let h = s.handle();
        assert!(PropertySet::from_handle(h).is_some());
        drop(s);
        assert!(PropertySet::from_handle(h).is_none());
        assert!(PropertySet::from_handle(std::ptr::null_mut()).is_none());
    }

    #[test]
    fn resetting_a_choice_s_options_empties_them() {
        let s = PropertySet::new();
        s.set_strs("OfxParamPropChoiceOption", &["A", "B", "C"]);
        s.set_ints("OfxParamPropDefault", &[2, 3]);
        assert_eq!(s.reset("OfxParamPropChoiceOption"), kOfxStatOK);
        assert!(s.strings("OfxParamPropChoiceOption").is_empty(), "the old options don't linger");
        assert_eq!(s.set_at("OfxParamPropChoiceOption", 0, Value::Str(vec![cstring("One")])), kOfxStatOK);
        assert_eq!(s.strings("OfxParamPropChoiceOption"), vec!["One".to_string()]);
        // other properties keep their dimension, as zeros
        assert_eq!(s.reset("OfxParamPropDefault"), kOfxStatOK);
        assert_eq!(s.ints("OfxParamPropDefault"), vec![0, 0]);
        assert_eq!(s.reset("missing"), kOfxStatErrUnknown);
    }

    #[test]
    fn strings_stop_at_nul() {
        assert_eq!(cstring("ab\0cd").to_str().unwrap(), "ab");
    }
}
