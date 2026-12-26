//! Message queues.
//!
//! The X thread only sorts events into the queue of the thread that owns the
//! window. Everything that runs a window procedure happens on that thread,
//! while it looks for messages, as on Windows.

use super::gdi::Rect;
use super::x11::{self, x};
use super::{keys, user};
use crate::object::{self, Object, State};
use crate::{abi, teb, trace};
use std::cell::OnceCell;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use x11rb::protocol::xproto::{self, ButtonMask, NotifyDetail, NotifyMode};
use x11rb::protocol::Event;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Msg {
    pub hwnd: usize,
    pub msg: u32,
    pub w: usize,
    pub l: isize,
    pub time: u32,
    pub pt: [i32; 2],
}

/// An X event on its way to the owner of the window.
#[derive(Debug)]
pub enum Raw {
    Configure { hwnd: usize, rect: Rect },
    Mapped { hwnd: usize, on: bool },
    State { hwnd: usize },
    Focus { hwnd: usize, on: bool },
    Close { hwnd: usize },
    Leave { hwnd: usize },
    Motion { hwnd: usize, at: [i32; 2], state: u16 },
    Button { hwnd: usize, at: [i32; 2], state: u16, button: u8, down: bool, time: u32 },
    Key { state: u16, code: u8, down: bool },
    Delta { x: i32, y: i32 },
}

struct Sent {
    m: Msg,
    reply: Option<Arc<Reply>>,
}

struct Reply {
    value: AtomicUsize,
    done: Arc<Object>,
}

struct Timer {
    hwnd: usize,
    id: usize,
    every: Duration,
    due: Instant,
    f: usize,
}

/// Virtual keys as the thread has seen them through its messages.
struct Keys([u8; 256]);
impl Default for Keys {
    fn default() -> Self {
        Keys([0; 256])
    }
}

/// An input message with the keyboard as it was at that moment. The thread
/// sees that state once it takes the message, not before.
type Cooked = (Msg, Option<Box<[u8; 256]>>);

#[derive(Default)]
struct Inner {
    posted: VecDeque<Msg>,
    sent: VecDeque<Sent>,
    raw: VecDeque<Raw>,
    cooked: VecDeque<Cooked>,
    timers: Vec<Timer>,
    quit: Option<usize>,
    /// Something arrived since the thread last looked.
    fresh: bool,
    pub focus: usize,
    pub active: usize,
    pub capture: usize,
    pub hover: usize,
    track: usize,
    keys: Keys,
    /// The same including input still waiting in `cooked`.
    ahead: Keys,
    click: (usize, u32, u8, [i32; 2]),
}
pub struct Queue {
    pub tid: u32,
    inner: Mutex<Inner>,
    /// Set while there may be something to look at.
    event: Arc<Object>,
    /// The same for sent messages only.
    call: Arc<Object>,
    pub last: Mutex<Msg>,
    pub extra: AtomicUsize,
    pub depth: AtomicI32,
}

static QUEUES: Mutex<Option<HashMap<u32, Arc<Queue>>>> = Mutex::new(None);
thread_local! { static MINE: OnceCell<Arc<Queue>> = const { OnceCell::new() }; }

fn event() -> Arc<Object> {
    Object::new(State::Event { manual: true, set: false })
}
fn signal(o: &Object, on: bool) {
    o.update(|s| { if let State::Event { set, .. } = s { *set = on } ((), on) });
}

/// The calling thread's queue, made on first use.
pub fn mine() -> Arc<Queue> {
    MINE.with(|m| {
        m.get_or_init(|| {
            let q = Arc::new(Queue { tid: teb::tid(), inner: Default::default(), event: event(), call: event(), last: Default::default(), extra: 0.into(), depth: 0.into() });
            QUEUES.lock().unwrap().get_or_insert_with(HashMap::new).insert(q.tid, q.clone());
            q
        }).clone()
    })
}
pub fn of(tid: u32) -> Option<Arc<Queue>> {
    QUEUES.lock().unwrap().as_ref()?.get(&tid).cloned()
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn wake(&self) {
        self.lock().fresh = true;
        signal(&self.event, true);
    }
    pub fn focus(&self) -> usize { self.lock().focus }
    pub fn active(&self) -> usize { self.lock().active }
    pub fn capture(&self) -> usize { self.lock().capture }
    pub fn hover(&self) -> usize { self.lock().hover }
    pub fn set_focus(&self, h: usize) -> usize { std::mem::replace(&mut self.lock().focus, h) }
    pub fn set_active(&self, h: usize) -> usize { std::mem::replace(&mut self.lock().active, h) }
    pub fn set_capture(&self, h: usize) -> usize { std::mem::replace(&mut self.lock().capture, h) }
    pub fn track(&self, h: usize) { self.lock().track = h }
    pub fn tracking(&self) -> usize { self.lock().track }
    pub fn keys(&self) -> [u8; 256] { self.lock().keys.0 }
    /// Drops everything that refers to a destroyed window.
    pub fn forget(&self, h: usize) {
        let mut g = self.lock();
        let q = &mut *g;
        q.posted.retain(|m| m.hwnd != h);
        q.cooked.retain(|m| m.0.hwnd != h);
        q.timers.retain(|t| t.hwnd != h);
        for s in [&mut q.capture, &mut q.hover, &mut q.track] { if *s == h { *s = 0 } }
    }
}

pub fn now() -> u32 {
    // SAFETY: no preconditions.
    unsafe { crate::dll::winmm::timeGetTime() }
}

pub fn message(hwnd: usize, msg: u32, w: usize, l: isize) -> Msg {
    let (px, py) = CURSOR.load();
    Msg { hwnd, msg, w, l, time: now(), pt: [px, py] }
}

/// The last known pointer position, without asking the server.
pub struct Pos(AtomicI32, AtomicI32);
impl Pos {
    pub fn load(&self) -> (i32, i32) { (self.0.load(Relaxed), self.1.load(Relaxed)) }
    pub fn store(&self, p: [i32; 2]) { self.0.store(p[0], Relaxed); self.1.store(p[1], Relaxed) }
}
pub static CURSOR: Pos = Pos(AtomicI32::new(0), AtomicI32::new(0));

pub fn post_thread(tid: u32, m: Msg) -> bool {
    let Some(q) = of(tid) else { return false };
    q.lock().posted.push_back(m);
    q.wake();
    true
}

pub fn post(hwnd: usize, msg: u32, w: usize, l: isize) -> bool {
    trace!("messages", "post {msg:#x} to {hwnd:#x}: {w:#x}, {l:#x}");
    if hwnd == 0xffff { return true }
    if hwnd == 0 { return post_thread(teb::tid(), message(0, msg, w, l)) }
    user::with(hwnd, |v| v.tid).is_some_and(|t| post_thread(t, message(hwnd, msg, w, l)))
}
/// For threads that have no TEB.
pub fn post_from_anywhere(hwnd: usize, msg: u32, w: usize, l: usize) {
    let _ = user::with(hwnd, |v| v.tid).is_some_and(|t| post_thread(t, message(hwnd, msg, w, l as isize)));
}

pub fn quit(code: i32) {
    let q = mine();
    q.lock().quit = Some(code as usize);
    q.wake();
}

/// Calls a window procedure.
pub unsafe fn call(f: usize, hwnd: usize, msg: u32, w: usize, l: isize) -> isize {
    if f == 0 { return 0 }
    abi::call_pe(f, hwnd, msg as usize, w, l as usize) as isize
}

pub unsafe fn send(hwnd: usize, msg: u32, w: usize, l: isize) -> isize {
    send_for(hwnd, msg, w, l, u32::MAX).unwrap_or(0)
}

/// SendMessage with a time limit. None: no such window, or too late.
pub unsafe fn send_for(hwnd: usize, msg: u32, w: usize, l: isize, ms: u32) -> Option<isize> {
    let (tid, f) = user::with(hwnd, |v| (v.tid, v.proc))?;
    if tid == teb::tid() {
        trace!("messages", "send {msg:#x} to {hwnd:#x}: {w:#x}, {l:#x}");
        let r = call(f, hwnd, msg, w, l);
        trace!("messages", "send {msg:#x} to {hwnd:#x} = {r:#x}");
        return Some(r);
    }
    let q = of(tid)?;
    let r = Arc::new(Reply { value: 0.into(), done: event() });
    q.lock().sent.push_back(Sent { m: message(hwnd, msg, w, l), reply: Some(r.clone()) });
    signal(&q.call, true);
    q.wake();
    // While waiting, calls from other threads are answered, or two threads
    // sending to each other would never finish.
    let me = mine();
    let until = crate::futex::deadline(ms);
    let both = [r.done.clone(), me.call.clone()];
    loop {
        match object::wait(&both, false, until, false) {
            0 => return Some(r.value.load(Acquire) as isize),
            1 => run_sent(&me),
            _ => return None,
        }
    }
}

/// SendNotifyMessage: like post, but ahead of posted messages.
pub fn notify(hwnd: usize, msg: u32, w: usize, l: isize) -> bool {
    let Some(q) = user::with(hwnd, |v| v.tid).and_then(of) else { return false };
    q.lock().sent.push_back(Sent { m: message(hwnd, msg, w, l), reply: None });
    signal(&q.call, true);
    q.wake();
    true
}

unsafe fn run_sent(q: &Queue) {
    loop {
        let s = {
            let mut l = q.lock();
            let s = l.sent.pop_front();
            if s.is_none() { signal(&q.call, false) }
            s
        };
        let Some(s) = s else { return };
        let f = user::with(s.m.hwnd, |v| v.proc).unwrap_or(0);
        let r = call(f, s.m.hwnd, s.m.msg, s.m.w, s.m.l);
        if let Some(p) = s.reply {
            p.value.store(r as usize, Release);
            signal(&p.done, true);
        }
    }
}

#[derive(Clone, Copy)]
pub struct Filter { pub hwnd: usize, pub min: u32, pub max: u32 }

impl Filter {
    fn window(&self, h: usize) -> bool {
        match self.hwnd { 0 => true, usize::MAX => h == 0, w => h == w || user::is_child(w, h) }
    }
    fn takes(&self, m: &Msg) -> bool {
        self.window(m.hwnd) && (self.min == 0 && self.max == 0 || (self.min..=self.max).contains(&m.msg))
    }
}

const WM_PAINT: u32 = 0xf;
const WM_QUIT: u32 = 0x12;
const WM_TIMER: u32 = 0x113;

/// PeekMessage.
pub unsafe fn peek(f: Filter, remove: bool) -> Option<Msg> {
    let q = mine();
    q.lock().fresh = false;
    loop {
        run_sent(&q);
        {
            let mut l = q.lock();
            for posted in [true, false] {
                if posted {
                    if let Some(i) = l.posted.iter().position(|m| f.takes(m)) {
                        let m = l.posted[i];
                        if remove { l.posted.remove(i); }
                        drop(l);
                        return Some(taken(&q, m));
                    }
                } else if let Some(i) = l.cooked.iter().position(|m| f.takes(&m.0)) {
                    let m = l.cooked[i].0;
                    if remove { if let Some((_, Some(k))) = l.cooked.remove(i) { l.keys.0 = *k } }
                    drop(l);
                    return Some(taken(&q, m));
                }
                if posted {
                    if let Some(c) = l.quit {
                        if remove { l.quit = None }
                        return Some(message(0, WM_QUIT, c, 0));
                    }
                }
            }
        }
        // Bound first: the lock must not be held while the event is handled.
        let raw = q.lock().raw.pop_front();
        if let Some(r) = raw {
            digest(&q, r);
            continue;
        }
        if let Some(h) = user::dirty(q.tid, |h| f.takes(&Msg { hwnd: h, msg: WM_PAINT, ..Msg::default() })) {
            return Some(taken(&q, message(h, WM_PAINT, 0, 0)));
        }
        let mut l = q.lock();
        let t = Instant::now();
        if let Some(i) = l.timers.iter().position(|x| x.due <= t && f.takes(&Msg { hwnd: x.hwnd, msg: WM_TIMER, ..Msg::default() })) {
            let x = &mut l.timers[i];
            let m = message(x.hwnd, WM_TIMER, x.id, x.f as isize);
            if remove {
                x.due = (x.due + x.every).max(t);
                // Behind others that are due, so none is starved.
                let x = l.timers.remove(i);
                l.timers.push(x);
            }
            drop(l);
            return Some(taken(&q, m));
        }
        if l.sent.is_empty() && l.posted.is_empty() && l.raw.is_empty() && l.cooked.is_empty() && l.quit.is_none() {
            signal(&q.event, false);
        }
        return None;
    }
}

fn taken(q: &Queue, m: Msg) -> Msg {
    *q.last.lock().unwrap() = m;
    m
}

impl Queue {
    fn next_timer(&self) -> Option<Instant> { self.lock().timers.iter().map(|t| t.due).min() }
    pub fn pending(&self, fresh_only: bool) -> bool {
        let l = self.lock();
        if fresh_only { return l.fresh }
        !(l.sent.is_empty() && l.posted.is_empty() && l.raw.is_empty() && l.cooked.is_empty() && l.quit.is_none())
    }
    /// GetQueueStatus bits.
    pub fn status(&self) -> u32 {
        let l = self.lock();
        let mut s = 0;
        if !l.raw.is_empty() || !l.cooked.is_empty() { s |= 0x7 }
        if !l.posted.is_empty() { s |= 0x108 }
        if !l.sent.is_empty() { s |= 0x40 }
        if l.timers.iter().any(|t| t.due <= Instant::now()) { s |= 0x10 }
        drop(l);
        if user::dirty(self.tid, |_| true).is_some() { s |= 0x20 }
        s
    }
}

/// Waits for objects or messages: an object's index, `objs.len()` for a
/// message, or one of the WAIT_ codes.
pub unsafe fn wait(objs: &[Arc<Object>], all: bool, ms: u32, alertable: bool, available: bool) -> u32 {
    let q = mine();
    let until = crate::futex::deadline(ms);
    let n = objs.len() as u32;
    let mut v = objs.to_vec();
    v.push(q.event.clone());
    loop {
        let timer = q.next_timer();
        let due = timer.is_some_and(|t| t <= Instant::now());
        if due || user::dirty(q.tid, |_| true).is_some() || q.pending(!available) {
            // Objects that are ready already go first.
            let r = object::wait(objs, all, Some(Instant::now()), false);
            return if !objs.is_empty() && r != object::WAIT_TIMEOUT { r } else { n };
        }
        signal(&q.event, false);
        if q.pending(!available) { continue }
        let limit = match (until, timer) { (Some(a), Some(b)) => Some(a.min(b)), (a, b) => a.or(b) };
        let r = if all && n > 0 {
            object::wait(objs, true, Some(limit.map_or(Instant::now() + Duration::from_millis(5), |l| l.min(Instant::now() + Duration::from_millis(5)))), alertable)
        } else {
            object::wait(&v, false, limit, alertable)
        };
        match r {
            object::WAIT_TIMEOUT => if until.is_some_and(|u| u <= Instant::now()) { return object::WAIT_TIMEOUT },
            r if r == n && !all => {}
            r => return r,
        }
    }
}

pub unsafe fn get(f: Filter) -> Msg {
    loop {
        if let Some(m) = peek(f, true) { return m }
        wait(&[], false, u32::MAX, false, false);
    }
}

static TIMER_IDS: AtomicUsize = AtomicUsize::new(0x7000);

pub fn set_timer(hwnd: usize, id: usize, ms: u32, f: usize) -> usize {
    let Some(q) = (if hwnd == 0 { Some(mine()) } else { user::with(hwnd, |v| v.tid).and_then(of) }) else { return 0 };
    let every = Duration::from_millis(ms.clamp(10, 0x7fff_ffff) as u64);
    let mut l = q.lock();
    let id = if hwnd == 0 && !l.timers.iter().any(|t| t.hwnd == 0 && t.id == id) { TIMER_IDS.fetch_add(1, Relaxed) } else { id };
    l.timers.retain(|t| (t.hwnd, t.id) != (hwnd, id));
    l.timers.push(Timer { hwnd, id, every, due: Instant::now() + every, f });
    drop(l);
    q.wake();
    if hwnd != 0 { id.max(1) } else { id }
}

pub fn kill_timer(hwnd: usize, id: usize) -> bool {
    let Some(q) = (if hwnd == 0 { Some(mine()) } else { user::with(hwnd, |v| v.tid).and_then(of) }) else { return false };
    let mut l = q.lock();
    let n = l.timers.len();
    l.timers.retain(|t| (t.hwnd, t.id) != (hwnd, id));
    l.timers.len() != n
}

// ---- from the X thread -----------------------------------------------------

fn push(tid: u32, r: Raw) {
    let Some(q) = of(tid) else { return };
    {
        let mut l = q.lock();
        match (l.raw.back_mut(), &r) {
            // Only the newest position matters; a slow frame must not build a
            // backlog of movement.
            (Some(Raw::Motion { hwnd: a, at, state: s }), Raw::Motion { hwnd: b, at: to, state: t }) if a == b && s == t => { *at = *to; return }
            (Some(Raw::Configure { hwnd: a, rect }), Raw::Configure { hwnd: b, rect: to }) if a == b => { *rect = *to; return }
            (Some(Raw::Delta { x, y }), Raw::Delta { x: a, y: b }) => { *x += a; *y += b; return }
            _ => l.raw.push_back(r),
        }
    }
    q.wake();
}

pub fn wake(tid: u32) {
    if let Some(q) = of(tid) { q.wake() }
}

/// X time of the last click, which proves to the window manager that a
/// program started now was asked for.
pub static CLICKED: AtomicU32 = AtomicU32::new(0);

/// Whether any of our windows has the X focus.
pub static FOCUSED: AtomicBool = AtomicBool::new(false);

pub fn on_event(e: Event) {
    let to = |xid: u32, f: &dyn Fn(usize) -> Raw| if let Some((h, t)) = user::by_xid(xid) { push(t, f(h)) };
    match e {
        Event::Expose(e) => user::expose(e.window, [e.x as i32, e.y as i32, (e.x + e.width) as i32, (e.y + e.height) as i32]),
        Event::ConfigureNotify(e) => {
            // A real event is relative to the frame the manager put around
            // the window; a sent one is already in screen coordinates.
            let at = if e.response_type & 0x80 != 0 || user::unmanaged(e.window) { Some((e.x as i32, e.y as i32)) } else { None };
            let at = at.or_else(|| x11::origin(e.window)).unwrap_or((e.x as i32, e.y as i32));
            to(e.window, &|hwnd| Raw::Configure { hwnd, rect: [at.0, at.1, at.0 + e.width as i32, at.1 + e.height as i32] });
        }
        Event::MapNotify(e) => to(e.window, &|hwnd| Raw::Mapped { hwnd, on: true }),
        Event::UnmapNotify(e) => to(e.window, &|hwnd| Raw::Mapped { hwnd, on: false }),
        Event::PropertyNotify(e) => {
            let a = &x().atoms;
            if e.atom == a._NET_WM_STATE || e.atom == a.WM_STATE { to(e.window, &|hwnd| Raw::State { hwnd }) }
        }
        Event::FocusIn(e) | Event::FocusOut(e) => {
            if matches!(e.mode, NotifyMode::GRAB | NotifyMode::UNGRAB) || matches!(e.detail, NotifyDetail::POINTER | NotifyDetail::INFERIOR) { return }
            // Here and not on the owner's thread: a busy program must not keep the pointer.
            if e.response_type & 0x7f == xproto::FOCUS_OUT_EVENT { user::unclip() }
            to(e.event, &|hwnd| Raw::Focus { hwnd, on: e.response_type & 0x7f == xproto::FOCUS_IN_EVENT });
        }
        Event::LeaveNotify(e) if e.mode == NotifyMode::NORMAL => to(e.event, &|hwnd| Raw::Leave { hwnd }),
        Event::EnterNotify(e) if e.mode == NotifyMode::NORMAL => {
            CURSOR.store([e.root_x as i32, e.root_y as i32]);
            to(e.event, &|hwnd| Raw::Motion { hwnd, at: [e.root_x as i32, e.root_y as i32], state: u16::from(e.state) });
        }
        Event::MotionNotify(e) => {
            CURSOR.store([e.root_x as i32, e.root_y as i32]);
            to(e.event, &|hwnd| Raw::Motion { hwnd, at: [e.root_x as i32, e.root_y as i32], state: u16::from(e.state) });
        }
        Event::ButtonPress(e) | Event::ButtonRelease(e) => {
            let down = e.response_type & 0x7f == xproto::BUTTON_PRESS_EVENT;
            let vk = match e.detail { 1 => 1, 2 => 4, 3 => 2, 8 => 5, 9 => 6, _ => 0 };
            if vk != 0 { keys::press(vk, down) }
            CLICKED.store(e.time, Relaxed);
            CURSOR.store([e.root_x as i32, e.root_y as i32]);
            to(e.event, &|hwnd| Raw::Button { hwnd, at: [e.root_x as i32, e.root_y as i32], state: u16::from(e.state), button: e.detail, down, time: e.time });
        }
        Event::KeyPress(e) | Event::KeyRelease(e) => {
            let down = e.response_type & 0x7f == xproto::KEY_PRESS_EVENT;
            keys::follow(u16::from(e.state));
            keys::press(keys::vk(e.detail, u16::from(e.state)), down);
            to(e.event, &|_| Raw::Key { state: u16::from(e.state), code: e.detail, down });
        }
        Event::XinputRawMotion(e) => {
            let mut v = e.axisvalues_raw.iter();
            let mut d = [0i32; 2];
            // Movement comes in fractions; what is left over counts next time.
            static REST: Mutex<[i64; 2]> = Mutex::new([0; 2]);
            let mut rest = REST.lock().unwrap();
            for (i, d) in d.iter_mut().enumerate() {
                if e.valuator_mask.first().is_some_and(|m| m >> i & 1 != 0) {
                    if let Some(f) = v.next() { let t = rest[i] + ((f.integral as i64) << 32 | f.frac as i64); *d = (t / (1 << 32)) as i32; rest[i] = t % (1 << 32) }
                }
            }
            if let Some((_, t)) = user::raw_target() { if d != [0, 0] { push(t, Raw::Delta { x: d[0], y: d[1] }) } }
        }
        Event::ClientMessage(e) => {
            let a = &x().atoms;
            let d = e.data.as_data32();
            if e.type_ != a.WM_PROTOCOLS { return }
            if d[0] == a.WM_DELETE_WINDOW { to(e.window, &|hwnd| Raw::Close { hwnd }) }
            if d[0] == a._NET_WM_PING { x11::ask_manager(x().root, a.WM_PROTOCOLS, d) }
        }
        Event::MappingNotify(_) => keys::reload(),
        Event::SelectionRequest(e) => super::clip::on_request(&e),
        Event::SelectionClear(_) => super::clip::on_lost(),
        Event::SelectionNotify(e) => super::clip::on_notify(&e),
        _ => {}
    }
}

// ---- on the owner's thread --------------------------------------------------

fn lparam(p: [i32; 2]) -> isize { ((p[1] as u32 & 0xffff) << 16 | p[0] as u32 & 0xffff) as i32 as isize }

fn buttons(state: u16) -> usize {
    let mut w = 0;
    for (m, v) in [(ButtonMask::M1, 1), (ButtonMask::M3, 2), (ButtonMask::M2, 0x10)] { if state & u16::from(m) != 0 { w |= v } }
    if state & 1 != 0 { w |= 4 }
    if state & 4 != 0 { w |= 8 }
    for (vk, v) in [(5, 0x20), (6, 0x40)] { if keys::NOW[vk].load(Relaxed) & 0x80 != 0 { w |= v } }
    w
}

unsafe fn digest(q: &Queue, r: Raw) {
    trace!("events", "{r:?}");
    match r {
        Raw::Configure { hwnd, rect } => user::configured(hwnd, rect),
        Raw::Mapped { hwnd, on } => user::mapped(hwnd, on),
        Raw::State { hwnd } => user::state_changed(hwnd),
        Raw::Focus { hwnd, on } => user::x_focus(hwnd, on),
        Raw::Close { hwnd } => { cook(q, message(hwnd, 0x112, 0xf060, 0)) }
        Raw::Leave { hwnd } => {
            let mut l = q.lock();
            if l.hover == hwnd { l.hover = 0 }
            if l.track == hwnd {
                l.track = 0;
                drop(l);
                cook(q, message(hwnd, 0x2a3, 0, 0));
            }
        }
        Raw::Motion { hwnd, at, state } => mouse(q, hwnd, at, 0x200, buttons(state), None),
        Raw::Button { hwnd, at, state, button, down, time } => {
            let keys = buttons(state);
            if (4..=7).contains(&button) {
                if !down { return }
                let delta: i32 = if button == 4 || button == 7 { 120 } else { -120 };
                let m = if button < 6 { 0x20a } else { 0x20e };
                let t = deepest(q, hwnd, at).0;
                cook(q, message(t, m, (delta as u32 as usize & 0xffff) << 16 | keys, lparam(at)));
                return;
            }
            let (base, bit, high) = match button { 1 => (0x201, 1, 0), 3 => (0x204, 2, 0), 2 => (0x207, 0x10, 0), 8 => (0x20b, 0x20, 1), 9 => (0x20b, 0x40, 2), _ => return };
            let keys = if down { keys | bit } else { keys & !bit } | high << 16;
            {
                let mut l = q.lock();
                let vk = match button { 1 => 1, 3 => 2, 2 => 4, 8 => 5, _ => 6 };
                l.ahead.0[vk] = if down { 0x80 | (l.ahead.0[vk] ^ 1) & 1 } else { l.ahead.0[vk] & 1 };
            }
            mouse(q, hwnd, at, base + !down as u32, keys, Some((button, down, time)));
        }
        Raw::Key { state, code, down } => key(q, state, code, down),
        Raw::Delta { x, y } => user::raw_input(x, y),
    }
}

fn cook(q: &Queue, m: Msg) {
    let mut l = q.lock();
    let k = Some(Box::new(l.ahead.0));
    l.cooked.push_back((m, k));
}

/// The window that gets a mouse message and the part of it that was hit.
unsafe fn deepest(q: &Queue, hwnd: usize, at: [i32; 2]) -> (usize, isize) {
    let c = q.capture();
    if c != 0 { return (c, 1) }
    let mut h = hwnd;
    loop {
        let hit = send(h, 0x84, 0, lparam(at));
        let p = user::with(h, |v| v.parent).unwrap_or(0);
        // HTTRANSPARENT passes it to what is behind.
        if hit != -1 || p == 0 { return (h, hit) }
        h = p;
    }
}

unsafe fn mouse(q: &Queue, hwnd: usize, at: [i32; 2], msg: u32, w: usize, press: Option<(u8, bool, u32)>) {
    let captured = q.capture() != 0;
    let (h, hit) = deepest(q, hwnd, at);
    if user::with(h, |_| ()).is_none() { return }
    q.lock().hover = h;
    let mut msg = msg;
    if let Some((b, true, time)) = press {
        let double = user::with(h, |v| v.class.style & 8 != 0).unwrap_or(false) || hit != 1;
        let mut l = q.lock();
        let (ph, pt, pb, p) = l.click;
        let near = (p[0] - at[0]).abs() <= 2 && (p[1] - at[1]).abs() <= 2;
        if ph == h && pb == b && near && time.wrapping_sub(pt) <= 500 {
            if double { msg += 2 }
            l.click = Default::default();
        } else {
            l.click = (h, time, b, at);
        }
        drop(l);
        if !captured { user::clicked(h, hit, msg) }
    }
    if !captured { send(h, 0x20, h, ((msg as isize) << 16) | hit & 0xffff); }
    user::follow_cursor(q);
    if hit == 1 || captured {
        let o = user::client_origin(h);
        cook(q, message(h, msg, w, lparam([at[0] - o.0, at[1] - o.1])));
    } else if hit != 0 && hit != -2 {
        let w = if msg >= 0x20b { hit as usize & 0xffff | w & 0xffff_0000 } else { hit as usize };
        cook(q, message(h, msg - 0x200 + 0xa0, w, lparam(at)));
    }
    // The pointer position travels with the message.
    if let Some(m) = q.lock().cooked.back_mut() { if m.0.hwnd == h { m.0.pt = at } }
}

unsafe fn key(q: &Queue, state: u16, code: u8, down: bool) {
    let vk = keys::vk(code, state);
    if vk == 0 && !down { return }
    let (scan, ext) = keys::scan(code);
    let plain = keys::plain(vk);
    let (was, alt, ctrl, target);
    {
        let mut l = q.lock();
        was = l.ahead.0[vk as usize] & 0x80 != 0;
        for v in [vk, plain] {
            let k = &mut l.ahead.0[v as usize];
            *k = if down { if *k & 0x80 == 0 { (*k ^ 1) | 0x80 } else { *k } } else { *k & 1 };
            if v == plain && vk == plain { break }
        }
        if !down && vk != plain && l.ahead.0[(vk ^ 1) as usize] & 0x80 != 0 { l.ahead.0[plain as usize] |= 0x80 }
        (alt, ctrl) = (l.ahead.0[0x12] & 0x80 != 0, l.ahead.0[0x11] & 0x80 != 0);
        target = if l.focus != 0 { l.focus } else { l.active };
    }
    if target == 0 { return }
    let sys = (alt && !ctrl) || plain == 0x12 && !ctrl || vk == 0x79;
    let msg = if down { 0x100 } else { 0x101 } + if sys { 4 } else { 0 };
    let l = 1u32 | (scan as u32) << 16 | (ext as u32) << 24 | ((alt && sys) as u32) << 29 | ((was || !down) as u32) << 30 | (!down as u32) << 31;
    cook(q, message(target, msg, plain as usize, l as i32 as isize));
}

/// Keys held while the focus goes away never send their release.
pub fn release_keys(q: &Queue) {
    let mut l = q.lock();
    let Inner { keys, ahead, .. } = &mut *l;
    keys.0.iter_mut().chain(ahead.0.iter_mut()).for_each(|k| *k &= 1);
    drop(l);
    keys::release_all();
}

/// TranslateMessage: key presses to characters, ahead of later input.
pub fn translate(m: &Msg) -> bool {
    if !matches!(m.msg, 0x100 | 0x104) { return false }
    let q = mine();
    let l = m.l as u32;
    if let Some(c) = keys::text((l >> 16) as u8, l >> 24 & 1 != 0, &q.keys()) {
        let mut b = [0u16; 2];
        let msg = if m.msg == 0x100 { 0x102 } else { 0x106 };
        let mut g = q.lock();
        for u in c.encode_utf16(&mut b).iter().rev() { g.cooked.push_front((Msg { msg, w: *u as usize, ..*m }, None)) }
    }
    true
}

/// Input that does not come from the X server; see `control`.
pub fn inject(tid: u32, r: Raw) { push(tid, r) }
