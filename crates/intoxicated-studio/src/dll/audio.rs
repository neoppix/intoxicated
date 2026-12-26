//! Sound output: the Windows audio session API (WASAPI) over FreeBSD's
//! /dev/dsp.
//!
//! Every playback device of the kernel is an endpoint, and the kernel mixes
//! and converts, so a stream is a ring buffer and a thread that feeds it to
//! the device in periods of 10 ms. A device that goes away (a headset that
//! is switched off) does not end the stream: time goes on in silence and the
//! device is tried again. Recording is not offered.

use super::ole::{parse_guid, task_string, Guid};
use super::{heap, wide};
use crate::object::{self, Object, State};
use crate::{trace, warn_once};
use std::fs::File;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

const OK: u32 = 0;
const NO_INTERFACE: u32 = 0x8000_4002;
const POINTER: u32 = 0x8000_4003;
const NOT_FOUND: u32 = 0x8007_0490;
const INVALID: u32 = 0x8007_0057;
const NOT_INITIALIZED: u32 = 0x8889_0001;
const ALREADY: u32 = 0x8889_0002;
const DEVICE_GONE: u32 = 0x8889_0004;
const NOT_STOPPED: u32 = 0x8889_0005;
const TOO_LARGE: u32 = 0x8889_0006;
const OUT_OF_ORDER: u32 = 0x8889_0007;
const BAD_FORMAT: u32 = 0x8889_0008;
const EVENT_NOT_EXPECTED: u32 = 0x8889_0011;
const EVENT_NOT_SET: u32 = 0x8889_0014;

// ---- objects ---------------------------------------------------------------

/// A COM object: the table of its methods comes first.
#[repr(C)]
struct Com { table: *const usize, refs: AtomicU32, ids: &'static [&'static str], body: Body }

enum Body {
    Enumerator,
    Collection(Vec<Device>),
    Device(Device),
    Endpoint,
    Properties(Device),
    Client(Client),
    /// Render, clock and volume all belong to the stream of a client.
    Stream(Arc<Stream>),
}

fn give(table: &'static [usize], ids: &'static [&'static str], body: Body) -> usize {
    Box::into_raw(Box::new(Com { table: table.as_ptr(), refs: AtomicU32::new(1), ids, body })) as usize
}

const UNKNOWN: &str = "{00000000-0000-0000-C000-000000000046}";
const AGILE: &str = "{94EA2B94-E9CC-49E0-C0FF-EE64CA8F5B90}";

fn is(g: &Guid, s: &str) -> bool { parse_guid(s).as_ref() == Some(g) }

unsafe extern "win64" fn query(this: *const Com, id: *const Guid, out: *mut usize) -> u32 {
    if out.is_null() { return POINTER }
    if is(&*id, UNKNOWN) || is(&*id, AGILE) || (*this).ids.iter().any(|s| is(&*id, s)) {
        add(this);
        *out = this as usize;
        return OK;
    }
    if matches!((*this).body, Body::Device(_)) && is(&*id, ENDPOINT_ID) {
        *out = give(endpoint_table(), &[ENDPOINT_ID], Body::Endpoint);
        return OK;
    }
    *out = 0;
    trace!("audio", "no interface {}", *id);
    NO_INTERFACE
}
unsafe extern "win64" fn add(this: *const Com) -> u32 { (*this).refs.fetch_add(1, Relaxed) + 1 }
unsafe extern "win64" fn release(this: *mut Com) -> u32 {
    let n = (*this).refs.fetch_sub(1, AcqRel) - 1;
    if n == 0 { drop(Box::from_raw(this)) }
    n
}

macro_rules! table {
    ($name:ident: $($f:expr),*) => {
        fn $name() -> &'static [usize] {
            static T: OnceLock<Vec<usize>> = OnceLock::new();
            T.get_or_init(|| vec![query as *const () as usize, add as *const () as usize, release as *const () as usize $(, $f as *const () as usize)*])
        }
    };
}

// ---- devices ---------------------------------------------------------------

#[derive(Clone)]
struct Device { unit: u32, name: String, default: bool }

impl Device {
    fn id(&self) -> String { format!("{{0.0.0.00000000}}.{{696e746f-7869-6361-7465-{:012x}}}", self.unit) }
    /// The default follows the system's setting.
    fn path(&self) -> String { if self.default { "/dev/dsp".into() } else { format!("/dev/dsp{}", self.unit) } }
}

/// Playback devices in the lines of /dev/sndstat.
fn parse(text: &str) -> Vec<Device> {
    let mut v: Vec<Device> = text.lines().filter_map(|l| {
        let (unit, rest) = l.strip_prefix("pcm")?.split_once(": <")?;
        let (name, rest) = rest.rsplit_once("> (")?;
        let (modes, tail) = rest.split_once(')')?;
        modes.split('/').any(|m| m == "play").then(|| Device { unit: unit.parse().unwrap_or(0), name: name.into(), default: tail.contains("default") })
    }).collect();
    // The default may only record; then the first one that plays has to do.
    if !v.iter().any(|d| d.default) { if let Some(d) = v.first_mut() { d.default = true } }
    v
}

fn devices() -> Vec<Device> { parse(&std::fs::read_to_string("/dev/sndstat").unwrap_or_default()) }

pub const ENUMERATOR_CLASS: &str = "{BCDE0395-E52F-467C-8E3D-C4579291692E}";
const ENUMERATOR_ID: &str = "{A95664D2-9614-4F35-A746-DE8DB63617E6}";
const COLLECTION_ID: &str = "{0BD7A1BE-7A1A-44DB-8397-CC5392387B5E}";
const DEVICE_ID: &str = "{D666063F-1587-4E43-81F1-B948E807363F}";
const ENDPOINT_ID: &str = "{1BE09788-6894-4089-8586-9A2A6C265AC5}";
const PROPERTIES_ID: &str = "{886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99}";
const CLIENT_ID: &str = "{1CB9AD4C-DBFA-4C32-B178-C2F568A703B2}";
const CLIENT2_ID: &str = "{726778CD-F60A-4EDA-82DE-E47610CD78AA}";
const RENDER_ID: &str = "{F294ACFC-3146-4483-A7BF-ADDCA7C260E2}";
const CLOCK_ID: &str = "{CD63314F-3FBA-4A1B-812C-EF96358728E7}";
const VOLUME_ID: &str = "{87CE5498-68D6-44E5-9215-6DA47EF883D8}";

/// CoCreateInstance for the device enumerator.
pub unsafe fn enumerator(id: &Guid, out: *mut usize) -> u32 {
    let o = give(enumerator_table(), &[ENUMERATOR_ID], Body::Enumerator);
    let r = query(o as *const Com, id, out);
    release(o as *mut Com);
    r
}

fn device(d: Device) -> usize { give(device_table(), &[DEVICE_ID], Body::Device(d)) }

table!(enumerator_table: enum_endpoints, default_endpoint, get_device, notify, notify);
table!(collection_table: count, item);
table!(device_table: activate, open_properties, get_id, get_state);
table!(endpoint_table: data_flow);
table!(properties_table: property_count, property_at, get_value, denied, commit);

unsafe extern "win64" fn enum_endpoints(_t: *const Com, flow: u32, mask: u32, out: *mut usize) -> u32 {
    // eCapture has none; DEVICE_STATE_ACTIVE is 1.
    let v = if flow == 1 || mask & 1 == 0 { vec![] } else { devices() };
    trace!("audio", "{} devices for direction {flow}", v.len());
    *out = give(collection_table(), &[COLLECTION_ID], Body::Collection(v));
    OK
}
unsafe extern "win64" fn default_endpoint(_t: *const Com, flow: u32, _role: u32, out: *mut usize) -> u32 {
    *out = 0;
    if flow != 0 { return NOT_FOUND }
    let Some(d) = devices().into_iter().find(|d| d.default) else { return NOT_FOUND };
    *out = device(d);
    OK
}
unsafe extern "win64" fn get_device(_t: *const Com, id: *const u16, out: *mut usize) -> u32 {
    *out = 0;
    let id = wide(id);
    let Some(d) = devices().into_iter().find(|d| d.id().eq_ignore_ascii_case(&id)) else { return NOT_FOUND };
    *out = device(d);
    OK
}
/// Callbacks about changed devices: accepted, but changes are not reported.
unsafe extern "win64" fn notify(_t: *const Com, _client: usize) -> u32 { OK }

unsafe extern "win64" fn count(t: *const Com, out: *mut u32) -> u32 { if let Body::Collection(v) = &(*t).body { *out = v.len() as u32 } OK }
unsafe extern "win64" fn item(t: *const Com, i: u32, out: *mut usize) -> u32 {
    *out = 0;
    let Body::Collection(v) = &(*t).body else { return INVALID };
    let Some(d) = v.get(i as usize) else { return INVALID };
    *out = device(d.clone());
    OK
}

unsafe fn of(t: *const Com) -> &'static Device { match &(*t).body { Body::Device(d) | Body::Properties(d) => d, _ => unreachable!("not a device") } }

unsafe extern "win64" fn activate(t: *const Com, id: *const Guid, _ctx: u32, _params: usize, out: *mut usize) -> u32 {
    *out = 0;
    if is(&*id, CLIENT_ID) || is(&*id, CLIENT2_ID) {
        *out = give(client_table(), &[CLIENT_ID, CLIENT2_ID], Body::Client(Client { device: of(t).clone(), stream: OnceLock::new() }));
        return OK;
    }
    trace!("audio", "a device has no interface {}", *id);
    NO_INTERFACE
}
unsafe extern "win64" fn open_properties(t: *const Com, _mode: u32, out: *mut usize) -> u32 { *out = give(properties_table(), &[PROPERTIES_ID], Body::Properties(of(t).clone())); OK }
unsafe extern "win64" fn get_id(t: *const Com, out: *mut usize) -> u32 { *out = task_string(&of(t).id()); OK }
unsafe extern "win64" fn get_state(_t: *const Com, out: *mut u32) -> u32 { *out = 1; OK }
unsafe extern "win64" fn data_flow(_t: *const Com, out: *mut u32) -> u32 { *out = 0; OK }

const NAMES: &str = "{A45C254E-DF1C-4EFD-8020-67D146A850E0}";
const ADAPTER: &str = "{026E516E-B814-414B-83CD-856D6FEF4822}";
const ENGINE: &str = "{F19F064D-082C-4E27-BC73-6882A1BB8E4C}";
const PLACE: &str = "{1DA5D803-D492-4EDD-8C23-E0C0FFEE7F0E}";
const KEYS: [(&str, u32); 6] = [(NAMES, 14), (NAMES, 2), (ADAPTER, 2), (ENGINE, 0), (PLACE, 0), (PLACE, 3)];

unsafe extern "win64" fn property_count(_t: *const Com, out: *mut u32) -> u32 { *out = KEYS.len() as u32; OK }
unsafe extern "win64" fn property_at(_t: *const Com, i: u32, out: *mut (Guid, u32)) -> u32 {
    let Some((g, n)) = KEYS.get(i as usize) else { return INVALID };
    *out = (parse_guid(g).unwrap(), *n);
    OK
}
unsafe extern "win64" fn get_value(t: *const Com, key: *const (Guid, u32), out: *mut u8) -> u32 {
    std::ptr::write_bytes(out, 0, 24);
    let (g, n) = &*key;
    let Some((g, n)) = KEYS.iter().find(|k| k.1 == *n && is(g, k.0)) else { return OK };
    let at = |o: usize| out.add(o) as *mut usize;
    let kind = match (*g, *n) {
        // VT_LPWSTR
        (NAMES | ADAPTER, _) => { *at(8) = task_string(&of(t).name); 31 }
        // VT_BLOB: a wave format
        (ENGINE, _) => { *(out.add(8) as *mut u32) = 40; *at(16) = mix_format(); 65 }
        // VT_UI4: loudspeakers, front left and right
        (_, 0) => { *(out.add(8) as *mut u32) = 1; 19 }
        _ => { *(out.add(8) as *mut u32) = 3; 19 }
    };
    *(out as *mut u16) = kind;
    OK
}
unsafe extern "win64" fn denied(_t: *const Com, _k: usize, _v: usize) -> u32 { 0x8007_0005 }
unsafe extern "win64" fn commit(_t: *const Com) -> u32 { OK }

// ---- formats ---------------------------------------------------------------

const RATE: u32 = 48000;

#[derive(Clone, Copy, PartialEq, Debug)]
struct Format { channels: u32, rate: u32, bits: u32, float: bool }
impl Format { fn frame(&self) -> usize { (self.channels * self.bits / 8) as usize } }

/// What streams are best given in: 48 kHz stereo in floating point.
unsafe fn mix_format() -> usize {
    let p = heap::alloc(40, true);
    if p != 0 {
        let w = |o: usize, v: u16| ((p + o) as *mut u16).write_unaligned(v);
        let d = |o: usize, v: u32| ((p + o) as *mut u32).write_unaligned(v);
        w(0, 0xfffe); w(2, 2); d(4, RATE); d(8, RATE * 8); w(12, 8); w(14, 32); w(16, 22); w(18, 32); d(20, 3);
        ((p + 24) as *mut Guid).write_unaligned(parse_guid("{00000003-0000-0010-8000-00AA00389B71}").unwrap());
    }
    p
}

/// Reads a WAVEFORMATEX or WAVEFORMATEXTENSIBLE.
unsafe fn format(p: *const u8) -> Option<Format> {
    if p.is_null() { return None }
    let w = |o: usize| (p.add(o) as *const u16).read_unaligned() as u32;
    let tag = if w(0) == 0xfffe && w(16) >= 22 { w(24) } else { w(0) };
    let f = Format { channels: w(2), rate: (p.add(4) as *const u32).read_unaligned(), bits: w(14), float: tag == 3 };
    let good = matches!((tag, f.bits), (3, 32) | (1, 16 | 32)) && (1..=8).contains(&f.channels) && (8000..=192_000).contains(&f.rate) && w(12) as usize == f.frame();
    good.then_some(f)
}

// ---- the device --------------------------------------------------------------

// _IOWR('P', n, int) and _IOR('P', n, int)
const fn both(n: u64) -> u64 { 0xc004_5000 | n }
const SPEED: u64 = both(2);
const SETFMT: u64 = both(5);
const CHANNELS: u64 = both(6);
const SETFRAGMENT: u64 = both(10);
const GETODELAY: u64 = 0x4004_5000 | 23;

fn control(f: &File, what: u64, v: i32) -> Option<i32> {
    let mut v = v;
    // SAFETY: all of these take a pointer to one int.
    (unsafe { libc::ioctl(f.as_raw_fd(), what as _, &mut v) } == 0).then_some(v)
}

/// Opens the device for a format; the kernel converts to what it can do.
fn open(d: &Device, f: Format) -> std::io::Result<File> {
    let o = File::options().write(true).custom_flags(libc::O_CLOEXEC).open(d.path())?;
    // About 40 ms in pieces of a period, rounded to a power of two.
    let piece = (f.rate as usize / 100 * f.frame()).next_power_of_two().trailing_zeros() as i32;
    control(&o, SETFRAGMENT, 4 << 16 | piece);
    // AFMT_F32_LE, AFMT_S32_LE, AFMT_S16_LE
    let kind = match (f.float, f.bits) { (true, _) => 0x1000_0000, (_, 32) => 0x1000, _ => 0x10 };
    let good = control(&o, SETFMT, kind) == Some(kind) && control(&o, CHANNELS, f.channels as i32) == Some(f.channels as i32) && control(&o, SPEED, f.rate as i32).is_some_and(|r| r.abs_diff(f.rate as i32) <= f.rate / 100);
    if good { Ok(o) } else { Err(std::io::Error::other("the device refuses the format")) }
}

// ---- streams ---------------------------------------------------------------

#[derive(Default)]
struct Ring {
    data: Vec<u8>,
    /// Where the next frame to play is, and how many wait; in frames.
    at: usize,
    queued: usize,
    /// What GetBuffer lent out.
    lent: Vec<u8>,
    lent_frames: usize,
    playing: bool,
    event: Option<Arc<Object>>,
}

struct Stream {
    format: Format,
    frames: usize,
    wants_event: bool,
    ring: Mutex<Ring>,
    changed: Condvar,
    quit: AtomicBool,
    /// Frames handed to the device, and those already heard.
    written: AtomicU64,
    heard: AtomicU64,
    /// Bits of an f32.
    volume: AtomicU32,
    mute: AtomicBool,
}

impl Stream {
    fn period(&self) -> usize { self.format.rate as usize / 100 }

    /// Moves up to one period out of the ring and fills up with silence.
    fn next(&self, out: &mut [u8]) -> bool {
        let n = self.format.frame();
        let mut r = self.ring.lock().unwrap();
        while !r.playing {
            if self.quit.load(Acquire) { return false }
            r = self.changed.wait(r).unwrap();
        }
        let have = r.queued.min(self.period());
        for i in 0..have {
            let from = (r.at + i) % self.frames * n;
            out[i * n..(i + 1) * n].copy_from_slice(&r.data[from..from + n]);
        }
        out[have * n..].fill(0);
        r.at = (r.at + have) % self.frames;
        r.queued -= have;
        self.written.fetch_add(have as u64, Release);
        !self.quit.load(Acquire)
    }

    fn scale(&self, b: &mut [u8]) {
        let v = if self.mute.load(Relaxed) { 0.0 } else { f32::from_bits(self.volume.load(Relaxed)) };
        if v == 1.0 { return }
        match (self.format.float, self.format.bits) {
            (true, _) => b.chunks_exact_mut(4).for_each(|c| { let x = f32::from_le_bytes([c[0], c[1], c[2], c[3]]) * v; c.copy_from_slice(&x.to_le_bytes()) }),
            (_, 32) => b.chunks_exact_mut(4).for_each(|c| { let x = i32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f64 * v as f64; c.copy_from_slice(&(x as i32).to_le_bytes()) }),
            _ => b.chunks_exact_mut(2).for_each(|c| { let x = i16::from_le_bytes([c[0], c[1]]) as f32 * v; c.copy_from_slice(&(x as i16).to_le_bytes()) }),
        }
    }

    /// Runs on a thread of its own, without a TEB.
    fn feed(self: Arc<Self>, d: Device, mut dsp: Option<File>) {
        let mut b = vec![0; self.period() * self.format.frame()];
        let mut retry = Instant::now();
        while self.next(&mut b) {
            self.scale(&mut b);
            let event = self.ring.lock().unwrap().event.clone();
            if let Some(e) = event { e.update(|s| { if let State::Event { set, .. } = s { *set = true } ((), true) }) }
            if dsp.is_none() && retry.elapsed() > Duration::from_secs(1) {
                dsp = open(&d, self.format).ok();
                retry = Instant::now();
                if dsp.is_some() { trace!("audio", "{} is back", d.name) }
            }
            let good = dsp.as_mut().is_some_and(|f| f.write_all(&b).is_ok());
            if !good {
                if dsp.take().is_some() { trace!("audio", "{} is gone", d.name) }
                std::thread::sleep(Duration::from_millis(10));
            }
            let late = dsp.as_ref().and_then(|f| control(f, GETODELAY, 0)).unwrap_or(0).max(0) as usize / self.format.frame();
            self.heard.fetch_max(self.written.load(Acquire).saturating_sub(late as u64), AcqRel);
        }
    }
}

struct Client { device: Device, stream: OnceLock<Arc<Stream>> }
impl Drop for Client {
    fn drop(&mut self) {
        if let Some(s) = self.stream.get() {
            s.quit.store(true, Release);
            s.ring.lock().unwrap().playing = false;
            s.changed.notify_all();
        }
    }
}

table!(client_table: initialize, buffer_size, latency, padding, supported, get_mix_format, periods, start, stop, reset, set_event, service, offload, set_properties, size_limits);
table!(render_table: get_buffer, release_buffer);
table!(clock_table: frequency, position, characteristics);
table!(volume_table: set_volume, get_volume, set_mute, get_mute);

unsafe fn client(t: *const Com) -> &'static Client { match &(*t).body { Body::Client(c) => c, _ => unreachable!("not a client") } }
unsafe fn stream(t: *const Com) -> &'static Arc<Stream> { match &(*t).body { Body::Stream(s) => s, _ => unreachable!("not a stream") } }
macro_rules! ready { ($t:ident) => { match client($t).stream.get() { Some(s) => s, None => return NOT_INITIALIZED } }; }

unsafe extern "win64" fn initialize(t: *const Com, share: u32, flags: u32, length: i64, _period: i64, f: *const u8, _session: usize) -> u32 {
    let c = client(t);
    if c.stream.get().is_some() { return ALREADY }
    // AUDCLNT_SHAREMODE_EXCLUSIVE would lock other programs out.
    if share != 0 { return 0x8889_000e }
    // Loopback records what others play.
    if flags & 0x2_0000 != 0 { return INVALID }
    let Some(f) = format(f) else { return BAD_FORMAT };
    let dsp = match open(&c.device, f) {
        Ok(d) => d,
        Err(e) => { warn_once!("{} cannot be opened: {e}", c.device.path()); return DEVICE_GONE }
    };
    let frames = (length.clamp(0, 20_000_000) as usize * f.rate as usize).div_ceil(10_000_000).max(f.rate as usize / 50);
    trace!("audio", "playing on {} ({}): {f:?}, buffer of {frames} frames", c.device.name, c.device.path());
    let s = Arc::new(Stream {
        format: f, frames, wants_event: flags & 0x4_0000 != 0, changed: Condvar::new(), quit: false.into(), written: 0.into(), heard: 0.into(),
        ring: Mutex::new(Ring { data: vec![0; frames * f.frame()], ..Ring::default() }), volume: 1f32.to_bits().into(), mute: false.into(),
    });
    let (run, d) = (s.clone(), c.device.clone());
    if std::thread::Builder::new().name("audio".into()).spawn(move || run.feed(d, Some(dsp))).is_err() { return 0x8007_000e }
    if c.stream.set(s).is_err() { return ALREADY }
    OK
}
unsafe extern "win64" fn buffer_size(t: *const Com, out: *mut u32) -> u32 { *out = ready!(t).frames as u32; OK }
unsafe extern "win64" fn latency(t: *const Com, out: *mut i64) -> u32 { ready!(t); *out = 400_000; OK }
unsafe extern "win64" fn padding(t: *const Com, out: *mut u32) -> u32 { *out = ready!(t).ring.lock().unwrap().queued as u32; OK }
unsafe extern "win64" fn supported(_t: *const Com, share: u32, f: *const u8, closest: *mut usize) -> u32 {
    if !closest.is_null() { *closest = 0 }
    if share != 0 { return BAD_FORMAT }
    if format(f).is_some() { return OK }
    if closest.is_null() { return BAD_FORMAT }
    *closest = mix_format();
    1
}
unsafe extern "win64" fn get_mix_format(_t: *const Com, out: *mut usize) -> u32 { *out = mix_format(); if *out == 0 { 0x8007_000e } else { OK } }
unsafe extern "win64" fn periods(_t: *const Com, usual: *mut i64, least: *mut i64) -> u32 {
    if !usual.is_null() { *usual = 100_000 }
    if !least.is_null() { *least = 100_000 }
    OK
}
unsafe extern "win64" fn start(t: *const Com) -> u32 {
    let s = ready!(t);
    let mut r = s.ring.lock().unwrap();
    if r.playing { return NOT_STOPPED }
    if s.wants_event && r.event.is_none() { return EVENT_NOT_SET }
    r.playing = true;
    s.changed.notify_all();
    OK
}
unsafe extern "win64" fn stop(t: *const Com) -> u32 {
    let mut r = ready!(t).ring.lock().unwrap();
    // S_FALSE when it was stopped already.
    !std::mem::replace(&mut r.playing, false) as u32
}
unsafe extern "win64" fn reset(t: *const Com) -> u32 {
    let s = ready!(t);
    let mut r = s.ring.lock().unwrap();
    if r.playing { return NOT_STOPPED }
    (r.at, r.queued) = (0, 0);
    s.written.store(0, Release);
    s.heard.store(0, Release);
    OK
}
unsafe extern "win64" fn set_event(t: *const Com, h: usize) -> u32 {
    let s = ready!(t);
    if !s.wants_event { return EVENT_NOT_EXPECTED }
    let Some(o) = object::get(h) else { return INVALID };
    s.ring.lock().unwrap().event = Some(o);
    OK
}
unsafe extern "win64" fn service(t: *const Com, id: *const Guid, out: *mut usize) -> u32 {
    *out = 0;
    let s = ready!(t);
    let (table, ids): (_, &'static [&'static str]) = match &*id {
        g if is(g, RENDER_ID) => (render_table(), &[RENDER_ID]),
        g if is(g, CLOCK_ID) => (clock_table(), &[CLOCK_ID]),
        g if is(g, VOLUME_ID) => (volume_table(), &[VOLUME_ID]),
        g => { trace!("audio", "a stream has no interface {g}"); return NO_INTERFACE }
    };
    *out = give(table, ids, Body::Stream(s.clone()));
    OK
}
unsafe extern "win64" fn offload(_t: *const Com, _category: u32, out: *mut i32) -> u32 { *out = 0; OK }
unsafe extern "win64" fn set_properties(_t: *const Com, _p: usize) -> u32 { OK }
unsafe extern "win64" fn size_limits(_t: *const Com, _f: usize, _event: i32, _least: usize, _most: usize) -> u32 { 0x8889_0022 }

unsafe extern "win64" fn get_buffer(t: *const Com, n: u32, out: *mut usize) -> u32 {
    let s = stream(t);
    let mut r = s.ring.lock().unwrap();
    *out = 0;
    if r.lent_frames != 0 { return OUT_OF_ORDER }
    if n as usize > s.frames - r.queued { return TOO_LARGE }
    if n == 0 { return OK }
    // Never moves while it is lent: it has its full size from the start.
    if r.lent.is_empty() { r.lent = vec![0; s.frames * s.format.frame()] }
    r.lent_frames = n as usize;
    *out = r.lent.as_ptr() as usize;
    OK
}
unsafe extern "win64" fn release_buffer(t: *const Com, n: u32, flags: u32) -> u32 {
    let s = stream(t);
    let mut g = s.ring.lock().unwrap();
    let r = &mut *g;
    let n = n as usize;
    if n > r.lent_frames { return if r.lent_frames == 0 { OUT_OF_ORDER } else { INVALID } }
    r.lent_frames = 0;
    let z = s.format.frame();
    if flags & 2 != 0 { r.lent[..n * z].fill(0) }
    let at = (r.at + r.queued) % s.frames;
    let first = n.min(s.frames - at);
    r.data[at * z..(at + first) * z].copy_from_slice(&r.lent[..first * z]);
    r.data[..(n - first) * z].copy_from_slice(&r.lent[first * z..n * z]);
    r.queued += n;
    OK
}

unsafe extern "win64" fn frequency(t: *const Com, out: *mut u64) -> u32 { *out = stream(t).format.rate as u64; OK }
unsafe extern "win64" fn position(t: *const Com, out: *mut u64, when: *mut u64) -> u32 {
    *out = stream(t).heard.load(Acquire);
    // In 100 ns units of the performance counter.
    if !when.is_null() {
        let mut n: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut n);
        *when = n.tv_sec as u64 * 10_000_000 + n.tv_nsec as u64 / 100;
    }
    OK
}
unsafe extern "win64" fn characteristics(_t: *const Com, out: *mut u32) -> u32 { *out = 1; OK }

unsafe extern "win64" fn set_volume(t: *const Com, v: f32, _c: usize) -> u32 { if !(0.0..=1.0).contains(&v) { return INVALID } stream(t).volume.store(v.to_bits(), Relaxed); OK }
unsafe extern "win64" fn get_volume(t: *const Com, out: *mut f32) -> u32 { *out = f32::from_bits(stream(t).volume.load(Relaxed)); OK }
unsafe extern "win64" fn set_mute(t: *const Com, on: i32, _c: usize) -> u32 { stream(t).mute.store(on != 0, Relaxed); OK }
unsafe extern "win64" fn get_mute(t: *const Com, out: *mut i32) -> u32 { *out = stream(t).mute.load(Relaxed) as i32; OK }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sndstat_lists_playback_devices() {
        let v = parse("Installed devices:\npcm0: <Maker (HDMI/DP 8ch)> (play)\npcm3: <Mic> (rec)\npcm5: <Head Set> (play/rec) default\nNo devices installed from userspace.\n");
        assert_eq!(v.iter().map(|d| (d.unit, d.name.as_str(), d.default)).collect::<Vec<_>>(), [(0, "Maker (HDMI/DP 8ch)", false), (5, "Head Set", true)]);
        assert_eq!(v[1].path(), "/dev/dsp");
        assert!(parse_guid(v[0].id().rsplit_once('.').unwrap().1).is_some());
        assert!(parse("pcm1: <A> (play)")[0].default);
    }

    /// Frames come out in order across the end of the ring, then silence.
    #[test]
    fn frames_keep_their_order() {
        let f = Format { channels: 1, rate: 8000, bits: 16, float: false };
        let s = Arc::new(Stream { format: f, frames: 160, wants_event: false, changed: Condvar::new(), quit: false.into(), written: 0.into(), heard: 0.into(),
            ring: Mutex::new(Ring { data: vec![0; 320], playing: true, ..Ring::default() }), volume: 0.5f32.to_bits().into(), mute: false.into() });
        let o = give(render_table(), &[RENDER_ID], Body::Stream(s.clone())) as *mut Com;
        let (mut sent, mut got) = (0i16, vec![]);
        let mut b = vec![0u8; 160];
        // SAFETY: the object is live and used by this thread only.
        unsafe {
            for n in [100u32, 60, 60, 110, 30] {
                let mut p = 0;
                assert_eq!(get_buffer(o, n, &mut p), OK);
                for i in 0..n as usize { sent += 2; *(p as *mut i16).add(i) = sent }
                assert_eq!(release_buffer(o, n, 0), OK);
                assert!(s.next(&mut b));
                s.scale(&mut b);
                got.extend(b.chunks(2).map(|c| i16::from_le_bytes([c[0], c[1]])));
            }
            let mut p = 0;
            assert_eq!(get_buffer(o, 161, &mut p), TOO_LARGE);
            assert_eq!(release(o), 0);
        }
        got.retain(|v| *v != 0);
        assert_eq!(got, (1..=got.len() as i16).collect::<Vec<_>>());
        assert!(got.len() > 300);
    }
}
