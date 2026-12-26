//! COM objects of our own: a method table, a reference count and a Rust value.

use super::ole::{parse_guid, Guid};
use crate::trace;
use std::any::Any;
use std::sync::atomic::{AtomicU32, Ordering::*};

pub const NO_INTERFACE: u32 = 0x8000_4002;
pub const POINTER: u32 = 0x8000_4003;

/// The table of methods comes first, as callers expect.
#[repr(C)]
pub struct Com { table: *const usize, refs: AtomicU32, ids: &'static [&'static str], other: fn(&Guid) -> usize, body: Box<dyn Any> }

impl Com {
    /// The value behind the object. The tables decide which type it has.
    pub fn body<T: 'static>(&self) -> &T { self.body.downcast_ref().expect("an object of this kind") }
}

/// A new object with one reference, which answers to `ids`.
pub fn give(table: &'static [usize], ids: &'static [&'static str], body: impl Any) -> usize { give_with(table, ids, body, |_| 0) }

/// As [`give`]; `other` makes the objects for further interfaces, or 0.
pub fn give_with(table: &'static [usize], ids: &'static [&'static str], body: impl Any, other: fn(&Guid) -> usize) -> usize {
    Box::into_raw(Box::new(Com { table: table.as_ptr(), refs: AtomicU32::new(1), ids, other, body: Box::new(body) })) as usize
}

const UNKNOWN: &str = "{00000000-0000-0000-C000-000000000046}";

pub fn is(g: &Guid, s: &str) -> bool { parse_guid(s).as_ref() == Some(g) }

pub unsafe extern "win64" fn query(this: *const Com, id: *const Guid, out: *mut usize) -> u32 {
    if out.is_null() || id.is_null() { return POINTER }
    if is(&*id, UNKNOWN) || (*this).ids.iter().any(|s| is(&*id, s)) {
        add(this);
        *out = this as usize;
        return 0;
    }
    *out = ((*this).other)(&*id);
    if *out != 0 { return 0 }
    trace!("com", "no interface {}", *id);
    NO_INTERFACE
}
pub unsafe extern "win64" fn add(this: *const Com) -> u32 { (*this).refs.fetch_add(1, Relaxed) + 1 }
pub unsafe extern "win64" fn release(this: *mut Com) -> u32 {
    let n = (*this).refs.fetch_sub(1, AcqRel) - 1;
    if n == 0 { drop(Box::from_raw(this)) }
    n
}

/// Hands a new object out as the interface asked for.
pub unsafe fn hand_out(object: usize, id: &Guid, out: *mut usize) -> u32 {
    let r = query(object as *const Com, id, out);
    release(object as *mut Com);
    r
}

/// Calls method `i` of an object of the program.
pub unsafe fn call(object: usize, i: usize, args: &[usize]) -> usize {
    let f = *(*(object as *const *const usize)).add(i);
    let mut v = vec![object];
    v.extend(args);
    crate::abi::call_pe_n(f, &v) as usize
}

/// A function that returns the table of an interface: the three methods of
/// IUnknown and the ones given, in the order of the interface. With `cb` they
/// may call into Windows code.
macro_rules! table {
    (cb $name:ident: $($f:expr),* $(,)?) => {
        fn $name() -> &'static [usize] {
            static T: std::sync::OnceLock<Vec<usize>> = std::sync::OnceLock::new();
            T.get_or_init(|| {
                let own = [$(($f as *const () as usize, stringify!($f))),*];
                let first = [$crate::dll::com::query as *const () as usize, $crate::dll::com::add as *const () as usize, $crate::dll::com::release as *const () as usize];
                first.into_iter().chain(own.map(|(f, n)| $crate::registry::table().method(f, format!("{}::{n}", stringify!($name))))).collect()
            })
        }
    };
    ($name:ident: $($f:expr),* $(,)?) => {
        fn $name() -> &'static [usize] {
            static T: std::sync::OnceLock<Vec<usize>> = std::sync::OnceLock::new();
            T.get_or_init(|| vec![$crate::dll::com::query as *const () as usize, $crate::dll::com::add as *const () as usize, $crate::dll::com::release as *const () as usize $(, $f as *const () as usize)*])
        }
    };
}
pub(crate) use table;
