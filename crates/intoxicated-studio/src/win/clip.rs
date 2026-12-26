//! The clipboard: Windows formats on our side, X selections on the other.

use super::user::{registered, registered_name};
use super::x11::{self, x};
use crate::dll::{fail, give_wide, heap};
use crate::{api, trace};
use std::collections::BTreeMap;
use std::sync::{Condvar, Mutex};
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as _, *};
use x11rb::wrapper::ConnectionExt as _;

const TEXT: u32 = 13;

#[derive(Default)]
struct Clip {
    window: u32,
    ours: bool,
    data: BTreeMap<u32, (usize, Vec<u8>)>,
    order: Vec<u32>,
    sequence: u32,
    /// Text another program answered with; None while waiting.
    answer: Option<Option<String>>,
}
static C: Mutex<Option<Clip>> = Mutex::new(None);
static ANSWERED: Condvar = Condvar::new();

fn with<R>(f: impl FnOnce(&mut Clip) -> R) -> R { f(C.lock().unwrap().get_or_insert_with(Clip::default)) }

fn window() -> u32 {
    let w = with(|c| c.window);
    if w != 0 { return w }
    let x = x();
    let id = x.c.generate_id().unwrap_or(0);
    let _ = x.c.create_window(0, id, x.root, -10, -10, 1, 1, 0, WindowClass::INPUT_ONLY, x11rb::COPY_FROM_PARENT, &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE));
    with(|c| c.window = id);
    id
}

/// Puts data on the clipboard; for the OLE functions too.
pub fn set(format: u32, handle: usize, bytes: Vec<u8>) {
    let w = window();
    with(|c| { c.order.retain(|f| *f != format); c.order.push(format); c.data.insert(format, (handle, bytes)); c.ours = true; c.sequence += 1 });
    let _ = x().c.set_selection_owner(w, x().atoms.CLIPBOARD, x11rb::CURRENT_TIME);
    x11::flush();
}
pub fn clear() { with(|c| { c.data.clear(); c.order.clear(); c.sequence += 1 }) }

fn text() -> Option<String> {
    with(|c| c.data.get(&TEXT).map(|(_, b)| {
        let v: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|c| *c != 0).collect();
        String::from_utf16_lossy(&v).replace("\r\n", "\n")
    }))
}

/// Text from whoever owns the X clipboard.
pub fn foreign() -> Option<String> {
    if with(|c| c.ours) { return None }
    let (x, w) = (x(), window());
    if x.c.get_selection_owner(x.atoms.CLIPBOARD).ok()?.reply().ok()?.owner == 0 { return None }
    with(|c| c.answer = None);
    let _ = x.c.convert_selection(w, x.atoms.CLIPBOARD, x.atoms.UTF8_STRING, x.atoms.INTOX_CLIPBOARD, x11rb::CURRENT_TIME);
    x11::flush();
    let g = C.lock().unwrap();
    let (mut g, _) = ANSWERED.wait_timeout_while(g, Duration::from_millis(500), |c| c.as_ref().is_some_and(|c| c.answer.is_none())).unwrap();
    g.as_mut()?.answer.take().flatten()
}

pub fn on_notify(e: &SelectionNotifyEvent) {
    let x = x();
    let t = if e.property == 0 { None } else {
        x.c.get_property(true, e.requestor, e.property, AtomEnum::ANY, 0, 1 << 24).ok().and_then(|c| c.reply().ok())
            // Transfers in pieces are left alone: that is megabytes of text.
            .filter(|r| r.type_ != x.atoms.INCR).map(|r| String::from_utf8_lossy(&r.value).into_owned())
    };
    with(|c| c.answer = Some(t));
    ANSWERED.notify_all();
}

pub fn on_lost() {
    trace!("window", "another program took the clipboard");
    with(|c| { c.ours = false; c.data.clear(); c.order.clear(); c.sequence += 1 });
}

pub fn on_request(e: &SelectionRequestEvent) {
    let x = x();
    let a = &x.atoms;
    let p = if e.property == 0 { e.target } else { e.property };
    let mut ok = true;
    if e.target == a.TARGETS { x11::set_atoms(e.requestor, p, &[a.TARGETS, a.UTF8_STRING, AtomEnum::STRING.into()]) }
    else if let (true, Some(t)) = (e.target == a.UTF8_STRING || e.target == u32::from(AtomEnum::STRING), text()) { let _ = x.c.change_property8(PropMode::REPLACE, e.requestor, p, e.target, t.as_bytes()); }
    else { ok = false }
    let n = SelectionNotifyEvent { response_type: SELECTION_NOTIFY_EVENT, sequence: 0, time: e.time, requestor: e.requestor, selection: e.selection, target: e.target, property: if ok { p } else { 0 } };
    let _ = x.c.send_event(false, e.requestor, EventMask::NO_EVENT, n);
    x11::flush();
}

/// Brings text from outside in as if it had been set here.
fn import() {
    if let Some(t) = foreign() {
        let b: Vec<u8> = crate::dll::to_wide(&t.replace("\r\n", "\n").replace('\n', "\r\n")).iter().flat_map(|c| c.to_le_bytes()).collect();
        // SAFETY: a fresh block of the right size.
        let h = unsafe { let h = heap::alloc(b.len(), false); std::ptr::copy_nonoverlapping(b.as_ptr(), h as *mut u8, b.len()); h };
        with(|c| { c.data.insert(TEXT, (h, b)); c.order = vec![TEXT] });
    }
}

api! { exports "user32.dll";
    [partial "one user at a time is not enforced"] fn OpenClipboard(_h: usize) -> i32 { import(); 1 }
    [full] fn CloseClipboard() -> i32 { 1 }
    [full] fn EmptyClipboard() -> i32 { clear(); 1 }
    [partial "memory formats only; other programs see text"] fn SetClipboardData(f: u32, h: usize) -> usize {
        if h == 0 { return 0 }
        let n = heap::GlobalSize(h);
        let p = heap::GlobalLock(h);
        let b = if p == 0 { vec![] } else { std::slice::from_raw_parts(p as *const u8, n).to_vec() };
        set(f, h, b);
        h
    }
    [full] fn GetClipboardData(f: u32) -> usize { with(|c| c.data.get(&f).map(|d| d.0)).unwrap_or_else(|| fail(1418) as usize) }
    [full] fn IsClipboardFormatAvailable(f: u32) -> i32 { import(); with(|c| c.data.contains_key(&f)) as i32 }
    [full] fn GetClipboardSequenceNumber() -> u32 { with(|c| c.sequence) }
    [full] fn RegisterClipboardFormatW(n: *const u16) -> u32 { registered(&crate::dll::wide(n)) }
    [full] fn GetClipboardFormatNameW(f: u32, out: *mut u16, n: i32) -> i32 { registered_name(f).map_or(0, |s| give_wide(&s, out, n as u32) as i32) }
    [optional "changes are not announced"] fn SetClipboardViewer(_h: usize) -> usize { 0 }
    [optional "changes are not announced"] fn ChangeClipboardChain(_h: usize, _n: usize) -> i32 { 1 }
    [optional "changes are not announced"] fn AddClipboardFormatListener(_h: usize) -> i32 { 1 }
    [optional "changes are not announced"] fn RemoveClipboardFormatListener(_h: usize) -> i32 { 1 }
}
