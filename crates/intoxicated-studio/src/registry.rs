//! The table of Windows functions we implement, and how faithful each is.

use crate::abi::{self, ThunkArena, TRACED};
use crate::diag;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// How far an implementation can be trusted. A function that is merely
/// missing is not listed at all: calling it stops the process with a report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fidelity {
    /// Behaves as documented for every use we know of.
    Full,
    /// Correct for part of its documented behaviour; the text says which part
    /// is missing. Must fail loudly or return an error outside of it.
    Partial(&'static str),
    /// Does nothing or reports failure, and Windows itself allows that
    /// outcome. The text says why it is harmless.
    Optional(&'static str),
}

pub struct Export {
    pub dll: &'static str,
    pub name: &'static str,
    pub addr: usize,
    pub fidelity: Fidelity,
    /// Enters through `transition_entry`: calls back, raises, or unwinds.
    pub callback: bool,
}

/// Declares Windows functions. The bracket gives fidelity and, with `cb`,
/// marks functions that call into Windows code or raise exceptions.
#[macro_export]
macro_rules! api {
    ($list:ident $dll:literal; $( $(#[$m:meta])* [$($f:tt)*] fn $n:ident($($a:ident: $t:ty),* $(,)?) $(-> $r:ty)? $b:block )*) => {
        $( $(#[$m])* #[allow(non_snake_case, clippy::missing_safety_doc, clippy::too_many_arguments)]
           pub unsafe extern "win64" fn $n($($a: $t),*) $(-> $r)? $b )*
        pub fn $list() -> Vec<$crate::registry::Export> {
            vec![ $( $crate::api!(@e $dll, $n, $($f)*) ),* ]
        }
    };
    (@e $d:literal, $n:ident, $k:ident $($s:literal)? cb) => { $crate::api!(@x $d, $n, true, $k $($s)?) };
    (@e $d:literal, $n:ident, $k:ident $($s:literal)?) => { $crate::api!(@x $d, $n, false, $k $($s)?) };
    (@x $d:literal, $n:ident, $c:literal, $k:ident $($s:literal)?) => {
        $crate::registry::Export {
            dll: $d, name: stringify!($n), addr: $n as usize, callback: $c,
            fidelity: $crate::api!(@f $k $($s)?),
        }
    };
    (@f full) => { $crate::registry::Fidelity::Full };
    (@f partial $s:literal) => { $crate::registry::Fidelity::Partial($s) };
    (@f optional $s:literal) => { $crate::registry::Fidelity::Optional($s) };
}

pub struct Table {
    exports: Vec<Export>,
    by_dll: HashMap<&'static str, HashMap<&'static str, usize>>,
    any: HashMap<&'static str, usize>,
    /// Names given to ids past the export list: imports nobody implements,
    /// and COM methods.
    missing: Mutex<Vec<String>>,
    thunks: Mutex<HashMap<usize, usize>>,
    pub arena: ThunkArena,
}

pub fn table() -> &'static Table {
    static T: OnceLock<Table> = OnceLock::new();
    T.get_or_init(|| {
        let exports = crate::dll::all();
        let mut by_dll: HashMap<_, HashMap<_, _>> = HashMap::new();
        let mut any = HashMap::new();
        for (i, e) in exports.iter().enumerate() {
            let old = by_dll.entry(e.dll).or_default().insert(e.name, i);
            assert!(old.is_none(), "{}!{} is declared twice", e.dll, e.name);
            any.entry(e.name).or_insert(i);
        }
        Table {
            exports,
            by_dll,
            any,
            missing: Mutex::new(Vec::new()),
            thunks: Mutex::new(HashMap::new()),
            arena: ThunkArena::new().expect("cannot map memory for call thunks"),
        }
    })
}

impl Table {
    pub fn exports(&self) -> &[Export] {
        &self.exports
    }
    pub fn has_dll(&self, dll: &str) -> bool {
        self.by_dll.contains_key(dll)
    }
    pub fn find(&self, dll: &str, name: &str) -> Option<usize> {
        self.by_dll.get(dll)?.get(name).copied()
    }
    /// For API sets, whose names do not say which DLL is behind them.
    pub fn find_any(&self, name: &str) -> Option<usize> {
        self.any.get(name).copied()
    }
    /// The address to hand to Windows code for export `i`.
    pub fn address(&self, i: usize) -> usize {
        let e = &self.exports[i];
        let traced = diag::traces_api(e.name);
        if !e.callback && !traced {
            return e.addr;
        }
        *self.thunks.lock().unwrap().entry(i).or_insert_with(|| {
            self.arena.transition(e.addr, i as u32 | if traced { TRACED } else { 0 })
        })
    }
    /// The address of a COM method that calls back into Windows code.
    pub fn method(&self, addr: usize, label: String) -> usize {
        let mut m = self.missing.lock().unwrap();
        let id = self.exports.len() + m.len();
        m.push(label);
        self.arena.transition(addr, id as u32)
    }
    /// An address that reports `label` as missing when it is called.
    pub fn missing(&self, label: String) -> usize {
        let mut m = self.missing.lock().unwrap();
        let id = self.exports.len() + m.len();
        m.push(label);
        self.arena.transition(abi::unimplemented_entry(), id as u32)
    }
}

pub fn by_id(id: u32) -> String {
    let t = table();
    match t.exports.get(id as usize) {
        Some(e) => format!("{}!{}", e.dll, e.name),
        None => t
            .missing
            .try_lock()
            .ok()
            .and_then(|m| m.get(id as usize - t.exports.len()).cloned())
            .unwrap_or_else(|| "an unknown import".into()),
    }
}
