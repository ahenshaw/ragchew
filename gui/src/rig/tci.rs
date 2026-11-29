//! TCI: Expert Electronics' Transceiver Control Interface.
//!
//! The rig is the server and this is a client. One WebSocket carries both the
//! control (text commands, the same shape as CAT: `vfo:0,0,14074000;`) and the
//! audio (binary blocks with a 64-byte header). So a SunSDR, a Thetis, or
//! anything else that serves TCI, such as sdroxide, can be keyed, tuned,
//! listened to and transmitted through with no audio cable at all, real or
//! virtual.
//!
//! Written against *TCI Protocol 2.1* (github.com/ExpertSDR3/TCI). Three things
//! in it shape everything here:
//!
//! * **It pushes.** The server sends every change of state to every client, so
//!   a dial turned on the radio arrives here without being asked. There is no
//!   question-and-answer to keep in step. A reader thread holds the latest
//!   value of each setting, and a [`Transmitter`] call reads from that
//!   instead of from the socket. Setting something means saying it and then
//!   watching for the state to come back changed.
//! * **The headers are the truth, not what was asked for.** A client can ask
//!   for 12 kHz mono float32, but the spec says an unsupported value is
//!   ignored, and sdroxide ignores all three and sends 48 kHz stereo. So every
//!   block is decoded by its own header.
//! * **Transmit audio is pulled.** The server sends `TX_CHRONO` blocks while
//!   it is transmitting from TCI, each asking for a given number of samples,
//!   and the client answers each with a `TX_AUDIO_STREAM` block that long.
//!   The transmit player in `tx.rs` already works this way for a sound card,
//!   filling whatever buffer it is handed, so a chrono simply hands it one.
//!
//! One connection per address, shared. The rig settings, the audio input and
//! the audio output are chosen separately in this app, and any of them can name
//! the same TCI server. They all attach to one [`Link`] rather than opening
//! three sockets, so the server sees one client.
//!
//! The WebSocket layer is written by hand, as the serial layer is. A client
//! that never offers extensions needs very little of the protocol: the upgrade,
//! SHA-1 and base64 to check the upgrade's answer, and a frame codec.
//!
//! **Power is not offered.** `drive:` is 0 to 100 percent, and nothing on the
//! wire says what 100 percent is in watts: a SunSDR2 PRO's 20 W and an MB1's
//! 100 W look the same. The power control here is in watts, so it is left
//! unimplemented rather than labelled with a number no radio said. The same
//! goes for a filter-width range: `if_limits` is the panorama's span, not the
//! filter's.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::{Fault, Transmitter, KEYING, REPLY_TIMEOUT, SETTING_MODE, SETTING_WIDTH};

/// The usual TCI port. The spec names none. This is sdroxide's default for its
/// own server and its client's hint, and its settings note it as the port a
/// local ExpertSDR3 or Thetis holds. Not 40001, which some older notes give.
pub const DEFAULT_PORT: u16 = 50001;

/// The modes worth offering, in TCI's words.
///
/// The server sends its own list on connect (`modulations_list:`). This is a
/// fixed list because the settings menu is drawn without a link (see
/// [`super::modes_for`]), and these are the ones ExpertSDR3, Thetis and
/// sdroxide all have. The data modes lead, as they do for every rig here.
pub const MODES: &[&str] = &["DIGU", "DIGL", "USB", "LSB", "CW", "AM", "NFM"];

/// The audio this client asks for: the decoders' own rate, one channel, float32.
///
/// A server that honours it, as ExpertSDR3 should, sends audio that needs no
/// resampling, and pulls transmit audio at the rate it is modulated at. Mono
/// also settles the one ambiguity in the spec: whether a stereo block's
/// `length` counts samples or frames. With one channel they are the same
/// number.
const ASK_RATE: u32 = ragchew::SAMPLE_RATE;

/// Binary block types, from the spec's `StreamType`.
const RX_AUDIO_STREAM: u32 = 1;
const TX_AUDIO_STREAM: u32 = 2;
const TX_CHRONO: u32 = 3;

/// Sample formats, from the spec's `SampleType`.
const INT16: u32 = 0;
const INT24: u32 = 1;
const INT32: u32 = 2;
const FLOAT32: u32 = 3;

/// The binary header is sixteen little-endian `u32`s.
const HEADER: usize = 64;

/// Largest WebSocket message this will put together. A TCI block is at most
/// 64 + 16384 bytes. This bound only stops a server gone wrong from making the
/// reader allocate without limit.
const LARGEST_MESSAGE: usize = 4 << 20;

/// How long the link waits, and how often it looks.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// Longest to wait for the server to answer: the TCP connect, the upgrade,
    /// and a setting coming back changed.
    pub reply: Duration,
    /// How long to leave a server that is not there before trying again.
    pub retry: Duration,
}

impl Default for Timing {
    fn default() -> Timing {
        Timing { reply: REPLY_TIMEOUT, retry: Duration::from_secs(2) }
    }
}

/// How often the reader wakes up with nothing to read, so it can notice it has
/// been told to stop.
const POLL: Duration = Duration::from_millis(100);

// ---- what the server has said ----

/// One setting, as the server last reported it, and how many times it has.
///
/// The count is what makes "set it and see" work. A set that the server
/// drops (the spec's 200 ms rule, while another client holds the setting)
/// still gets an answer, carrying the old value. A count that moved with the
/// value unchanged is a refusal. A count that did not move is silence.
#[derive(Clone, Debug)]
struct Field<T> {
    value: Option<T>,
    heard: u64,
}

impl<T> Default for Field<T> {
    fn default() -> Field<T> {
        Field { value: None, heard: 0 }
    }
}

impl<T> Field<T> {
    fn set(&mut self, v: T) {
        self.value = Some(v);
        self.heard += 1;
    }
}

#[derive(Default, Debug)]
struct Status {
    /// Connected and upgraded.
    up: bool,
    /// The server has finished its connect burst (`ready;`).
    ready: bool,
    /// Attempts to connect that have failed, ever, and why the last one did.
    failures: u64,
    why: Option<String>,
    /// Whether `audio_start` has been sent on this connection.
    streaming: bool,
    /// Questions already asked on this connection. See [`Link::value`].
    asked: Vec<String>,
    device: Option<String>,
    /// Receiver 0. Channel A, for the dial.
    trx: Field<bool>,
    vfo: Field<f64>,
    mode: Field<String>,
    filter: Field<(f64, f64)>,
}

impl Status {
    /// A new connection knows nothing yet. The counts carry on, so a waiter
    /// spanning a reconnect still sees that something happened.
    fn forget(&mut self) {
        self.ready = false;
        self.streaming = false;
        self.asked.clear();
        self.trx.value = None;
        self.vfo.value = None;
        self.mode.value = None;
        self.filter.value = None;
    }
}

/// Where receive audio goes: interleaved samples, their rate, and how many
/// channels they interleave.
pub type RxSink = Box<dyn FnMut(&[f32], u32, usize) + Send>;
/// Where transmit audio comes from: fill this interleaved buffer at this rate
/// with this many channels.
pub type TxSource = Box<dyn FnMut(&mut [f32], u32, usize) + Send>;

struct Shared {
    addr: String,
    timing: Timing,
    status: Mutex<Status>,
    changed: Condvar,
    out: Mutex<Option<Out>>,
    rx: Mutex<Option<RxSink>>,
    tx: Mutex<Option<TxSource>>,
    stop: AtomicBool,
}

/// Take a lock whether or not a thread panicked holding it. The data
/// behind these locks is a cache of what the server said, and a panic does not
/// make it any less true.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Wait on `cv` for at most `d`, the same way about a panic.
fn wait<'a, T>(cv: &Condvar, g: MutexGuard<'a, T>, d: Duration) -> MutexGuard<'a, T> {
    cv.wait_timeout(g, d).map(|(g, _)| g).unwrap_or_else(|e| e.into_inner().0)
}

// ---- the link ----

/// A connection to one TCI server, kept up for as long as anything holds it.
///
/// It connects on its own thread and reconnects when the link drops. Every
/// user (the [`Tci`] transmitter, the audio input, the audio output) holds an
/// `Arc` of the same one. When the last one is dropped the thread stops.
pub struct Link {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

/// Every link in the process, by address, so that the three users of one
/// server share it.
static LINKS: Mutex<Vec<Weak<Link>>> = Mutex::new(Vec::new());

/// The link to `addr` (`host:port`), shared with anything else using it.
pub fn link(addr: &str) -> Arc<Link> {
    let mut links = lock(&LINKS);
    links.retain(|w| w.strong_count() > 0);
    if let Some(l) = links.iter().filter_map(Weak::upgrade).find(|l| l.shared.addr == addr) {
        return l;
    }
    let l = Arc::new(Link::open(addr, Timing::default()));
    links.push(Arc::downgrade(&l));
    l
}

impl Link {
    /// A link of its own, not shared through [`link`]. For tests, which want
    /// their own timing and a server each.
    pub fn open(addr: &str, timing: Timing) -> Link {
        let shared = Arc::new(Shared {
            addr: addr.to_string(),
            timing,
            status: Mutex::new(Status::default()),
            changed: Condvar::new(),
            out: Mutex::new(None),
            rx: Mutex::new(None),
            tx: Mutex::new(None),
            stop: AtomicBool::new(false),
        });
        let mine = shared.clone();
        let worker = std::thread::Builder::new()
            .name("ragchew-tci".into())
            .spawn(move || run(mine))
            .ok();
        Link { shared, worker }
    }

    pub fn addr(&self) -> &str {
        &self.shared.addr
    }

    /// Wait until the server has finished saying hello, or has plainly
    /// not answered. `Err` carries why not.
    pub fn wait_ready(&self, within: Duration) -> Result<(), Fault> {
        let deadline = Instant::now() + within;
        let mut st = lock(&self.shared.status);
        loop {
            if st.up && st.ready {
                return Ok(());
            }
            // Down and already tried: say so now rather than wait out the
            // timeout for an attempt that is seconds away.
            if !st.up && st.failures > 0 {
                let why = st.why.clone().unwrap_or_else(|| "not connected".to_string());
                return Err(Fault::Link(format!("TCI at {}: {why}", self.shared.addr)));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(match st.up {
                    // Connected, and the server never finished its greeting.
                    true => Fault::Timeout,
                    false => Fault::Link(format!("TCI at {}: still connecting", self.shared.addr)),
                });
            }
            st = wait(&self.shared.changed, st, deadline - now);
        }
    }

    /// Send receive audio here. While the returned value lives, every receive
    /// block from receiver 0 is handed to `sink`.
    pub fn attach_rx(self: &Arc<Self>, sink: RxSink) -> Attached {
        *lock(&self.shared.rx) = Some(sink);
        self.shared.start_streaming();
        Attached { link: self.clone(), rx: true }
    }

    /// Take transmit audio from here. While the returned value lives, every
    /// chrono is answered from `source`, and keying asks the rig to transmit
    /// from TCI rather than from its microphone.
    pub fn attach_tx(self: &Arc<Self>, source: TxSource) -> Attached {
        *lock(&self.shared.tx) = Some(source);
        self.shared.start_streaming();
        Attached { link: self.clone(), rx: false }
    }

    fn has_tx(&self) -> bool {
        lock(&self.shared.tx).is_some()
    }

    fn send(&self, line: &str) -> Result<(), Fault> {
        self.shared
            .send_text(line)
            .map_err(|e| Fault::Link(format!("TCI at {}: {e}", self.shared.addr)))
    }

    /// Say `cmd`, then wait for the setting it changes to be reported back.
    ///
    /// `heard` picks the setting's count and `done` says whether its value is
    /// what was wanted. Waits the whole reply time for `done`, even after
    /// an answer that is not it. A server busy changing band can report the
    /// old value on its way to the new one, and giving up at the first wrong
    /// answer would call that a refusal.
    fn settle(
        &self,
        cmd: &str,
        heard: impl Fn(&Status) -> u64,
        done: impl Fn(&Status) -> bool,
    ) -> Settled {
        let before = heard(&lock(&self.shared.status));
        if let Err(Fault::Link(e)) = self.send(cmd) {
            return Settled::Down(e);
        }
        let deadline = Instant::now() + self.shared.timing.reply;
        let mut st = lock(&self.shared.status);
        loop {
            if !st.up {
                return Settled::Down(st.why.clone().unwrap_or_else(|| "link dropped".to_string()));
            }
            if done(&st) {
                return Settled::Done;
            }
            let now = Instant::now();
            if now >= deadline {
                return match heard(&st) > before {
                    true => Settled::Answered,
                    false => Settled::Silent,
                };
            }
            st = wait(&self.shared.changed, st, deadline - now);
        }
    }

    /// A setting's current value, asking for it if the server has not said.
    ///
    /// A server sends its state in the connect burst, so the question is
    /// rarely needed. It is asked once per connection, not on every poll. A
    /// server that leaves a setting out of its burst may well not answer the
    /// question either (sdroxide sends no `rx_filter_band` and ignores the
    /// query), and asking again would cost the supervisor a full reply
    /// timeout on every poll, with a key-down able to wait behind it.
    fn value<T: Clone>(&self, ask: &str, field: impl Fn(&Status) -> &Field<T>) -> Result<T, Fault> {
        {
            let mut st = lock(&self.shared.status);
            if let Some(v) = field(&st).value.clone() {
                return Ok(v);
            }
            if st.asked.iter().any(|a| a == ask) {
                return Err(Fault::Timeout);
            }
            st.asked.push(ask.to_string());
        }
        match self.settle(ask, |s| field(s).heard, |s| field(s).value.is_some()) {
            Settled::Done => field(&lock(&self.shared.status)).value.clone().ok_or(Fault::Timeout),
            Settled::Down(e) => Err(Fault::Link(e)),
            Settled::Answered | Settled::Silent => Err(Fault::Timeout),
        }
    }

    fn device(&self) -> Option<String> {
        lock(&self.shared.status).device.clone()
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        // Wakes a reader blocked in a read. The poll interval would do it
        // anyway, and this is quicker.
        if let Some(out) = lock(&self.shared.out).as_ref() {
            let _ = out.stream.shutdown(Shutdown::Both);
        }
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

/// How a set went.
#[derive(Debug, PartialEq)]
enum Settled {
    /// The server reported the value that was asked for.
    Done,
    /// The server answered, with something else.
    Answered,
    /// Nothing came back.
    Silent,
    /// No link, and why.
    Down(String),
}

/// Audio attached to a [`Link`], detached when this is dropped.
pub struct Attached {
    link: Arc<Link>,
    rx: bool,
}

impl Attached {
    pub fn link(&self) -> &Arc<Link> {
        &self.link
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        let shared = &self.link.shared;
        match self.rx {
            true => *lock(&shared.rx) = None,
            false => *lock(&shared.tx) = None,
        }
        let idle = lock(&shared.rx).is_none() && lock(&shared.tx).is_none();
        if idle {
            let mut st = lock(&shared.status);
            if st.streaming {
                st.streaming = false;
                drop(st);
                let _ = shared.send_text("audio_stop:0;");
            }
        }
    }
}

impl Shared {
    fn send_text(&self, line: &str) -> io::Result<()> {
        match lock(&self.out).as_mut() {
            Some(out) => out.send(OP_TEXT, line.as_bytes()),
            None => Err(io::Error::new(io::ErrorKind::NotConnected, "not connected")),
        }
    }

    /// Ask for audio, once per connection, once the server is ready and
    /// something wants it.
    ///
    /// Transmit needs this as much as receive does. The spec's `trx` note says
    /// a rig asked to transmit from TCI uses its microphone instead unless the
    /// audio stream is on.
    fn start_streaming(&self) {
        let wanted = lock(&self.rx).is_some() || lock(&self.tx).is_some();
        let mut st = lock(&self.status);
        if !wanted || !st.up || !st.ready || st.streaming {
            return;
        }
        st.streaming = true;
        // Sent with the status still locked. Every set takes that lock before
        // it sends, so nothing can go out between these lines. That matters
        // for `trx:0,true,tci`. Arriving between the format and `audio_start`
        // (the reader starting the stream on `ready;` while the supervisor
        // keys), it would find the stream off and transmit from the microphone.
        // The lock order is status, then the writer, which is what `settle`
        // keeps too.
        for line in [
            format!("audio_samplerate:{ASK_RATE};"),
            "audio_stream_sample_type:float32;".to_string(),
            "audio_stream_channels:1;".to_string(),
            "audio_start:0;".to_string(),
        ] {
            if self.send_text(&line).is_err() {
                return;
            }
        }
        drop(st);
    }

    fn update(&self, f: impl FnOnce(&mut Status)) {
        f(&mut lock(&self.status));
        self.changed.notify_all();
    }
}

/// The link's own thread: connect, serve, and connect again.
fn run(shared: Arc<Shared>) {
    while !shared.stop.load(Ordering::SeqCst) {
        let why = match connect(&shared) {
            Ok(mut reader) => serve(&shared, &mut reader),
            Err(e) => e,
        };
        if let Some(out) = lock(&shared.out).take() {
            let _ = out.stream.shutdown(Shutdown::Both);
        }
        shared.update(|st| {
            st.up = false;
            st.forget();
            st.failures += 1;
            st.why = Some(why);
        });
        let until = Instant::now() + shared.timing.retry;
        while Instant::now() < until && !shared.stop.load(Ordering::SeqCst) {
            std::thread::sleep(POLL.min(shared.timing.retry));
        }
    }
    if let Some(mut out) = lock(&shared.out).take() {
        let _ = out.send(OP_CLOSE, &[]);
    }
}

fn connect(shared: &Shared) -> Result<Reader, String> {
    let t = shared.timing.reply;
    let addr = shared
        .addr
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or_else(|| "resolves to nothing".to_string())?;
    let stream = TcpStream::connect_timeout(&addr, t).map_err(|e| e.to_string())?;
    let _ = stream.set_nodelay(true);
    stream.set_read_timeout(Some(t)).map_err(|e| e.to_string())?;
    stream.set_write_timeout(Some(t)).map_err(|e| e.to_string())?;
    let mut seed = seed_for(&shared.addr);
    let host = shared.addr.as_str();
    let early = ws::handshake(&stream, host, &mut seed).map_err(|e| e.to_string())?;
    stream.set_read_timeout(Some(POLL)).map_err(|e| e.to_string())?;
    let writer = stream.try_clone().map_err(|e| e.to_string())?;
    *lock(&shared.out) = Some(Out { stream: writer, seed });
    shared.update(|st| {
        st.forget();
        st.up = true;
        st.why = None;
    });
    Ok(Reader::new(stream, early))
}

/// Read until the link fails or the link is told to stop. Returns why it
/// ended.
fn serve(shared: &Shared, reader: &mut Reader) -> String {
    loop {
        if shared.stop.load(Ordering::SeqCst) {
            return "closed".to_string();
        }
        match reader.poll() {
            Ok(None) => {}
            Ok(Some(Msg::Text(t))) => on_text(shared, &t),
            Ok(Some(Msg::Binary(b))) => on_binary(shared, &b),
            Ok(Some(Msg::Ping(p))) => {
                // A server that pings and is not answered drops the link.
                if let Some(out) = lock(&shared.out).as_mut() {
                    let _ = out.send(OP_PONG, &p);
                }
            }
            Ok(Some(Msg::Close)) => return "the server closed the link".to_string(),
            Err(e) => return e.to_string(),
        }
    }
}

/// Whether a TCI logical argument is true: `true` or `1`, in any case.
fn flag(s: &str) -> bool {
    s.eq_ignore_ascii_case("true") || s == "1"
}

/// Split a text message into its commands: lower-case name, and arguments.
fn commands(text: &str) -> impl Iterator<Item = (String, Vec<&str>)> {
    text.split(';').map(str::trim).filter(|c| !c.is_empty()).map(|c| {
        let (name, args) = c.split_once(':').unwrap_or((c, ""));
        let args = match args.is_empty() {
            true => Vec::new(),
            false => args.split(',').map(str::trim).collect(),
        };
        (name.trim().to_ascii_lowercase(), args)
    })
}

fn on_text(shared: &Shared, text: &str) {
    let mut ready = false;
    {
        let mut st = lock(&shared.status);
        for (name, a) in commands(text) {
            match (name.as_str(), a.as_slice()) {
                ("ready", _) => {
                    st.ready = true;
                    ready = true;
                }
                ("device", [d, ..]) => st.device = Some(d.to_string()),
                ("trx", ["0", on, ..]) => st.trx.set(flag(on)),
                ("vfo", ["0", "0", hz, ..]) => {
                    if let Ok(hz) = hz.parse::<f64>() {
                        st.vfo.set(hz);
                    }
                }
                ("modulation", ["0", m, ..]) => st.mode.set(m.to_ascii_uppercase()),
                ("rx_filter_band", ["0", lo, hi, ..]) => {
                    if let (Ok(lo), Ok(hi)) = (lo.parse::<f64>(), hi.parse::<f64>()) {
                        st.filter.set((lo, hi));
                    }
                }
                _ => {}
            }
        }
    }
    shared.changed.notify_all();
    if ready {
        shared.start_streaming();
    }
}

/// A binary block's header, the fields of it that are read.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Block {
    receiver: u32,
    rate: u32,
    format: u32,
    /// Samples in the block, all channels together. On a chrono, how many
    /// the server wants back.
    length: u32,
    kind: u32,
    channels: u32,
    count: u32,
}

fn word(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]])
}

fn header(msg: &[u8]) -> Option<Block> {
    (msg.len() >= HEADER).then(|| Block {
        receiver: word(msg, 0),
        rate: word(msg, 1),
        format: word(msg, 2),
        length: word(msg, 5),
        kind: word(msg, 6),
        channels: word(msg, 7),
        count: word(msg, 8),
    })
}

/// A block's samples as floats in ±1.
///
/// Bounded by the bytes actually present as well as by `length`. A header
/// claiming more than was sent is not allowed to read past the end.
fn samples(b: &Block, payload: &[u8]) -> Vec<f32> {
    let width = match b.format {
        INT16 => 2,
        INT24 => 3,
        INT32 | FLOAT32 => 4,
        _ => return Vec::new(),
    };
    let held = payload.len() / width;
    let n = match b.length as usize {
        0 => held,
        l => l.min(held),
    };
    payload[..n * width]
        .chunks_exact(width)
        .map(|c| match b.format {
            INT16 => i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0,
            INT24 => (i32::from_le_bytes([0, c[0], c[1], c[2]]) >> 8) as f32 / 8_388_608.0,
            INT32 => i32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f32 / 2_147_483_648.0,
            _ => f32::from_le_bytes([c[0], c[1], c[2], c[3]]),
        })
        .collect()
}

/// A float32 block of `kind`, with `samples` interleaved over `channels`.
fn block(
    kind: u32,
    receiver: u32,
    rate: u32,
    channels: u32,
    count: u32,
    samples: &[f32],
) -> Vec<u8> {
    let mut words = [0u32; HEADER / 4];
    words[0] = receiver;
    words[1] = rate;
    words[2] = FLOAT32;
    words[5] = samples.len() as u32;
    words[6] = kind;
    words[7] = channels;
    words[8] = count;
    let mut out = Vec::with_capacity(HEADER + samples.len() * 4);
    for w in words {
        out.extend_from_slice(&w.to_le_bytes());
    }
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// A channel count to believe. One or two, as the spec allows. Anything else
/// (sdroxide notes that WSJT-X leaves it uninitialised on its own transmit
/// audio) is read as the spec's default of two.
fn channels_of(b: &Block) -> usize {
    match b.channels {
        1 => 1,
        _ => 2,
    }
}

fn on_binary(shared: &Shared, msg: &[u8]) {
    let Some(b) = header(msg) else { return };
    if b.receiver != 0 {
        return;
    }
    let rate = if b.rate == 0 { ASK_RATE } else { b.rate };
    match b.kind {
        RX_AUDIO_STREAM => {
            if let Some(sink) = lock(&shared.rx).as_mut() {
                let s = samples(&b, &msg[HEADER..]);
                sink(&s, rate, channels_of(&b));
            }
        }
        TX_CHRONO => {
            let ch = channels_of(&b);
            // The request is in samples across all channels. Rounded down to
            // whole frames so the answer interleaves cleanly. Bounded so a
            // corrupt header cannot ask for a gigabyte.
            let n = (b.length as usize).min(1 << 16) / ch * ch;
            let mut buf = vec![0.0f32; n];
            // No source attached: answer with silence, which the spec calls
            // preferable to not answering.
            if let Some(source) = lock(&shared.tx).as_mut() {
                source(&mut buf, rate, ch);
            }
            let reply = block(TX_AUDIO_STREAM, b.receiver, rate, ch as u32, b.count, &buf);
            if let Some(out) = lock(&shared.out).as_mut() {
                let _ = out.send(OP_BINARY, &reply);
            }
        }
        _ => {}
    }
}

// ---- the WebSocket ----

const OP_CONT: u8 = 0x0;
const OP_TEXT: u8 = 0x1;
const OP_BINARY: u8 = 0x2;
const OP_CLOSE: u8 = 0x8;
const OP_PING: u8 = 0x9;
const OP_PONG: u8 = 0xA;

/// A seed for the masking keys and the upgrade nonce. RFC 6455 wants these
/// unpredictable to intermediaries, as a defence against cache poisoning in
/// proxies, and a TCI link is a LAN socket with no proxy. Varied per link is
/// enough.
fn seed_for(addr: &str) -> u64 {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let mixed = addr
        .bytes()
        .fold(t ^ 0x9E37_79B9_7F4A_7C15, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01B3));
    // xorshift has one state it cannot leave, and it is zero.
    mixed | 1
}

fn next_random(s: &mut u64) -> u64 {
    // xorshift64*
    *s ^= *s >> 12;
    *s ^= *s << 25;
    *s ^= *s >> 27;
    s.wrapping_mul(0x2545_F491_4F6C_DD1D)
}

/// The writing half: frames out, masked as a client's must be.
struct Out {
    stream: TcpStream,
    seed: u64,
}

impl Out {
    fn send(&mut self, op: u8, payload: &[u8]) -> io::Result<()> {
        let key = (next_random(&mut self.seed) as u32).to_be_bytes();
        let frame = ws::frame(op, payload, key);
        let sent = self.stream.write_all(&frame).and_then(|_| self.stream.flush());
        if sent.is_err() {
            // A half-written frame leaves the stream unusable. Shutting it
            // down makes the reader notice and the link reconnect.
            let _ = self.stream.shutdown(Shutdown::Both);
        }
        sent
    }
}

enum Msg {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Close,
}

/// The reading half: bytes in, whole messages out.
///
/// Buffered rather than reading frame by frame. A read that times out partway
/// through a frame would otherwise lose the bytes read so far and with them
/// the framing.
struct Reader {
    stream: TcpStream,
    buf: Vec<u8>,
    chunk: Vec<u8>,
    /// A fragmented message being put together: its opcode, and so far.
    partial: Option<(u8, Vec<u8>)>,
}

impl Reader {
    fn new(stream: TcpStream, early: Vec<u8>) -> Reader {
        Reader { stream, buf: early, chunk: vec![0; 1 << 16], partial: None }
    }

    /// The next message, or `None` if nothing arrived for one poll interval.
    fn poll(&mut self) -> io::Result<Option<Msg>> {
        loop {
            while let Some((fin, op, payload)) = ws::take_frame(&mut self.buf, LARGEST_MESSAGE)? {
                match op {
                    OP_CLOSE => return Ok(Some(Msg::Close)),
                    OP_PING => return Ok(Some(Msg::Ping(payload))),
                    OP_PONG => {}
                    OP_CONT => {
                        let Some((_, acc)) = self.partial.as_mut() else {
                            return Err(ws::broken("a continuation with nothing to continue"));
                        };
                        acc.extend_from_slice(&payload);
                        if acc.len() > LARGEST_MESSAGE {
                            return Err(ws::broken("a message too large"));
                        }
                        if fin {
                            let (op, whole) = self.partial.take().expect("just matched");
                            return Ok(Some(message(op, whole)));
                        }
                    }
                    OP_TEXT | OP_BINARY if fin => return Ok(Some(message(op, payload))),
                    OP_TEXT | OP_BINARY => self.partial = Some((op, payload)),
                    _ => return Err(ws::broken("an unknown opcode")),
                }
            }
            match self.stream.read(&mut self.chunk) {
                Ok(0) => {
                    let why = "the server closed the link";
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, why));
                }
                Ok(n) => self.buf.extend_from_slice(&self.chunk[..n]),
                Err(e) if super::timed_out(&e) => return Ok(None),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
}

fn message(op: u8, bytes: Vec<u8>) -> Msg {
    match op {
        OP_TEXT => Msg::Text(String::from_utf8_lossy(&bytes).into_owned()),
        _ => Msg::Binary(bytes),
    }
}

/// RFC 6455, the client's side of it, and only what a client offering no
/// extensions needs.
mod ws {
    use std::io::{self, Read, Write};
    use std::net::TcpStream;

    use super::next_random;

    pub fn broken(what: &str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, format!("WebSocket: {what}"))
    }

    /// The upgrade. Returns any bytes that arrived after the server's
    /// answer. A TCI server starts its connect burst at once, often in the
    /// same segment as the 101, and those are the first frames.
    pub fn handshake(stream: &TcpStream, host: &str, seed: &mut u64) -> io::Result<Vec<u8>> {
        let mut nonce = [0u8; 16];
        for pair in nonce.chunks_mut(8) {
            pair.copy_from_slice(&next_random(seed).to_le_bytes());
        }
        let key = base64(&nonce);
        let request = format!(
            "GET / HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        let mut s = stream;
        s.write_all(request.as_bytes())?;
        s.flush()?;

        let mut got = Vec::new();
        let mut chunk = [0u8; 1024];
        let end = loop {
            if let Some(i) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            if got.len() > 16 * 1024 {
                return Err(broken("an upgrade answer that never ends"));
            }
            match s.read(&mut chunk)? {
                0 => return Err(broken("the server hung up during the upgrade")),
                n => got.extend_from_slice(&chunk[..n]),
            }
        };
        let head = String::from_utf8_lossy(&got[..end]).into_owned();
        let mut lines = head.split("\r\n");
        let status = lines.next().unwrap_or_default();
        if status.split_whitespace().nth(1) != Some("101") {
            return Err(broken(&format!("the server would not upgrade: {status:?}")));
        }
        let accept = lines
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("sec-websocket-accept"))
            .map(|(_, v)| v.trim().to_string());
        if accept.as_deref() != Some(accept_for(&key).as_str()) {
            return Err(broken("the server's upgrade answer does not match the key"));
        }
        Ok(got[end..].to_vec())
    }

    /// What the server must answer a key with.
    pub fn accept_for(key: &str) -> String {
        let mut k = key.as_bytes().to_vec();
        k.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
        base64(&sha1(&k))
    }

    /// One whole frame, masked with `key`.
    pub fn frame(op: u8, payload: &[u8], key: [u8; 4]) -> Vec<u8> {
        let mut f = Vec::with_capacity(payload.len() + 14);
        f.push(0x80 | op);
        match payload.len() {
            n if n < 126 => f.push(0x80 | n as u8),
            n if n <= 0xFFFF => {
                f.push(0x80 | 126);
                f.extend_from_slice(&(n as u16).to_be_bytes());
            }
            n => {
                f.push(0x80 | 127);
                f.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }
        f.extend_from_slice(&key);
        f.extend(payload.iter().enumerate().map(|(i, b)| b ^ key[i % 4]));
        f
    }

    /// Take one frame off the front of `buf`, if a whole one is there:
    /// whether it is final, its opcode, and its payload unmasked.
    pub fn take_frame(
        buf: &mut Vec<u8>,
        largest: usize,
    ) -> io::Result<Option<(bool, u8, Vec<u8>)>> {
        if buf.len() < 2 {
            return Ok(None);
        }
        let fin = buf[0] & 0x80 != 0;
        let op = buf[0] & 0x0F;
        let masked = buf[1] & 0x80 != 0;
        let (len, mut at) = match buf[1] & 0x7F {
            126 => {
                if buf.len() < 4 {
                    return Ok(None);
                }
                (u16::from_be_bytes([buf[2], buf[3]]) as u64, 4)
            }
            127 => {
                if buf.len() < 10 {
                    return Ok(None);
                }
                (u64::from_be_bytes(buf[2..10].try_into().expect("eight bytes")), 10)
            }
            n => (n as u64, 2),
        };
        if len > largest as u64 {
            return Err(broken("a frame too large"));
        }
        let len = len as usize;
        let key = match masked {
            true => {
                if buf.len() < at + 4 {
                    return Ok(None);
                }
                let k = [buf[at], buf[at + 1], buf[at + 2], buf[at + 3]];
                at += 4;
                Some(k)
            }
            false => None,
        };
        if buf.len() < at + len {
            return Ok(None);
        }
        let mut payload: Vec<u8> = buf[at..at + len].to_vec();
        if let Some(k) = key {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= k[i % 4];
            }
        }
        buf.drain(..at + len);
        Ok(Some((fin, op, payload)))
    }

    pub fn base64(data: &[u8]) -> String {
        const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
        for c in data.chunks(3) {
            let at = |i: usize| *c.get(i).unwrap_or(&0) as u32;
            let n = at(0) << 16 | at(1) << 8 | at(2);
            out.push(A[(n >> 18) as usize & 63] as char);
            out.push(A[(n >> 12) as usize & 63] as char);
            out.push(if c.len() > 1 { A[(n >> 6) as usize & 63] as char } else { '=' });
            out.push(if c.len() > 2 { A[n as usize & 63] as char } else { '=' });
        }
        out
    }

    /// FIPS 180-1. Used for the upgrade answer and nothing else. SHA-1 is
    /// what RFC 6455 specifies, and nothing here depends on it being
    /// collision-resistant.
    pub fn sha1(data: &[u8]) -> [u8; 20] {
        let mut h: [u32; 5] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];
        let mut m = data.to_vec();
        m.push(0x80);
        while m.len() % 64 != 56 {
            m.push(0);
        }
        m.extend_from_slice(&((data.len() as u64).wrapping_mul(8)).to_be_bytes());
        for block in m.as_chunks::<64>().0 {
            let mut w = [0u32; 80];
            for (i, c) in block.as_chunks::<4>().0.iter().enumerate() {
                w[i] = u32::from_be_bytes(*c);
            }
            for i in 16..80 {
                w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
            }
            let [mut a, mut b, mut c, mut d, mut e] = h;
            for (i, wi) in w.iter().enumerate() {
                let (f, k) = match i {
                    0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                    20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                    40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                    _ => (b ^ c ^ d, 0xCA62_C1D6),
                };
                let t = a
                    .rotate_left(5)
                    .wrapping_add(f)
                    .wrapping_add(e)
                    .wrapping_add(k)
                    .wrapping_add(*wi);
                e = d;
                d = c;
                c = b.rotate_left(30);
                b = a;
                a = t;
            }
            for (x, y) in h.iter_mut().zip([a, b, c, d, e]) {
                *x = x.wrapping_add(y);
            }
        }
        let mut out = [0u8; 20];
        for (o, x) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
            *o = x.to_be_bytes();
        }
        out
    }
}

// ---- the transmitter ----

/// A rig served over TCI, as a [`Transmitter`].
///
/// The link is not made until something is asked of it, as with `rigctld`.
/// Choosing a rig in the settings must not touch one.
pub struct Tci {
    addr: String,
    link: Option<Arc<Link>>,
    reply: Duration,
}

impl Tci {
    pub fn new(host: &str, port: u16) -> Tci {
        Tci { addr: format!("{host}:{port}"), link: None, reply: REPLY_TIMEOUT }
    }

    /// On a link already made. For tests, which make their own.
    pub fn on(link: Arc<Link>) -> Tci {
        let reply = link.shared.timing.reply;
        Tci { addr: link.addr().to_string(), link: Some(link), reply }
    }

    fn ready(&mut self) -> Result<Arc<Link>, Fault> {
        let addr = self.addr.clone();
        let link = self.link.get_or_insert_with(|| link(&addr)).clone();
        link.wait_ready(self.reply)?;
        Ok(link)
    }
}

impl Transmitter for Tci {
    fn key(&mut self, on: bool) -> Result<(), Fault> {
        let link = self.ready()?;
        // From TCI only when this app is the one supplying the audio. With the
        // audio going out through a sound card instead, the rig is keyed
        // plainly and transmits from whichever input its own settings name,
        // which is how a station on a cable is already set up.
        let from = if on && link.has_tx() { ",tci" } else { "" };
        // And the stream on first, which keying from TCI needs. Normally it is
        // already on and this does nothing. Just after a reconnect it may not
        // be, and this makes sure it is before the key-down goes.
        if !from.is_empty() {
            link.shared.start_streaming();
        }
        let cmd = format!("trx:0,{on}{from};");
        match link.settle(&cmd, |s| s.trx.heard, |s| s.trx.value == Some(on)) {
            Settled::Done => Ok(()),
            Settled::Answered => Err(Fault::Rejected { doing: KEYING, code: -9 }),
            Settled::Silent => Err(Fault::Timeout),
            Settled::Down(e) => Err(Fault::Link(e)),
        }
    }

    fn keyed(&mut self) -> Result<Option<bool>, Fault> {
        // Never `Ok(None)`. That means "cannot be asked", and the supervisor
        // stops asking. A TCI rig always reports its transmit state, so one
        // that has not is late, not unable.
        self.ready()?.value("trx:0;", |s| &s.trx).map(Some)
    }

    fn dial_hz(&mut self) -> Result<Option<f64>, Fault> {
        self.ready()?.value("vfo:0,0;", |s| &s.vfo).map(Some)
    }

    fn tune(&mut self, hz: f64) -> Result<(), Fault> {
        let hz = hz.max(0.0).round();
        let link = self.ready()?;
        // Anything heard back counts. A rig that put the dial somewhere else
        // (a band edge, a step) has answered, and the next reading shows
        // where. That is the same contract every other transport keeps.
        let cmd = format!("vfo:0,0,{hz:.0};");
        match link.settle(&cmd, |s| s.vfo.heard, |s| s.vfo.value == Some(hz)) {
            Settled::Done | Settled::Answered => Ok(()),
            Settled::Silent => Err(Fault::Timeout),
            Settled::Down(e) => Err(Fault::Link(e)),
        }
    }

    fn dial_mode(&mut self) -> Result<Option<String>, Fault> {
        self.ready()?.value("modulation:0;", |s| &s.mode).map(Some)
    }

    fn set_mode(&mut self, mode: &str) -> Result<(), Fault> {
        let link = self.ready()?;
        let want = mode.to_ascii_uppercase();
        let cmd = format!("modulation:0,{};", mode.to_ascii_lowercase());
        let done = |s: &Status| s.mode.value.as_deref() == Some(want.as_str());
        match link.settle(&cmd, |s| s.mode.heard, done) {
            Settled::Done => Ok(()),
            Settled::Answered => Err(Fault::Rejected { doing: SETTING_MODE, code: -9 }),
            Settled::Silent => Err(Fault::Timeout),
            Settled::Down(e) => Err(Fault::Link(e)),
        }
    }

    /// The filter, if the rig reports one. Not every TCI server does
    /// (sdroxide does not), and one that does not has no filter to show, which
    /// is not a fault.
    fn width_hz(&mut self) -> Result<Option<f64>, Fault> {
        match self.ready()?.value("rx_filter_band:0;", |s| &s.filter) {
            Ok((lo, hi)) => Ok(Some(hi - lo)),
            Err(Fault::Timeout) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn set_width_hz(&mut self, hz: f64) -> Result<(), Fault> {
        let link = self.ready()?;
        // Both edges are needed to move one, so a rig that will not say where
        // its filter is cannot have it set.
        let (lo, hi) = match link.value("rx_filter_band:0;", |s| &s.filter) {
            Ok(edges) => edges,
            Err(Fault::Timeout) => return Err(Fault::Rejected { doing: SETTING_WIDTH, code: -11 }),
            Err(e) => return Err(e),
        };
        let (lo, hi) = widened(lo, hi, hz.max(0.0).round());
        let cmd = format!("rx_filter_band:0,{lo:.0},{hi:.0};");
        match link.settle(&cmd, |s| s.filter.heard, |s| s.filter.value == Some((lo, hi))) {
            // A rig that clamped the width has answered. The reading shows
            // what it chose.
            Settled::Done | Settled::Answered => Ok(()),
            Settled::Silent => Err(Fault::Timeout),
            Settled::Down(e) => Err(Fault::Link(e)),
        }
    }

    fn describe(&self) -> String {
        match self.link.as_ref().and_then(|l| l.device()) {
            Some(d) => format!("TCI at {} ({d})", self.addr),
            None => format!("TCI at {}", self.addr),
        }
    }
}

/// A filter `hz` wide, from one that runs `lo` to `hi`.
///
/// TCI gives a filter as two edges in audio hertz, signed by sideband, and the
/// width control here is one number. The edge nearer the carrier stays where
/// it is, because that is what an operator sets the low cut with. Upper
/// sideband grows upwards, lower grows downwards, and a filter straddling the
/// carrier (AM, FM) grows both ways about its centre.
fn widened(lo: f64, hi: f64, hz: f64) -> (f64, f64) {
    if lo >= 0.0 {
        (lo, lo + hz)
    } else if hi <= 0.0 {
        (hi - hz, hi)
    } else {
        let mid = ((lo + hi) / 2.0).round();
        (mid - (hz / 2.0).round(), mid + (hz / 2.0).round())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn sha1_and_base64_agree_with_their_standards() {
        let hex: String = ws::sha1(b"abc").iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "a9993e364706816aba3e25717850c26c9cd0d89d", "FIPS 180-1 appendix A");
        let hex: String = ws::sha1(b"").iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        // Two blocks' worth, which is where a padding mistake shows.
        let long = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        let hex: String = ws::sha1(long).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "84983e441c3bd26ebaae4aa1f95129e5e54670f1");
        assert_eq!(ws::base64(b""), "");
        assert_eq!(ws::base64(b"f"), "Zg==");
        assert_eq!(ws::base64(b"fo"), "Zm8=");
        assert_eq!(ws::base64(b"foo"), "Zm9v");
        assert_eq!(ws::base64(b"foobar"), "Zm9vYmFy");
    }

    /// The worked example in RFC 6455 section 1.3.
    #[test]
    fn the_upgrade_answer_is_the_rfcs() {
        assert_eq!(ws::accept_for("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn frames_round_trip_at_every_length_encoding() {
        for n in [0usize, 5, 125, 126, 300, 65535, 65536, 70000] {
            let payload: Vec<u8> = (0..n).map(|i| (i * 7) as u8).collect();
            // Arriving a byte at a time must give nothing until it is whole.
            let whole = ws::frame(OP_BINARY, &payload, [1, 2, 3, 4]);
            let mut partial = Vec::new();
            for (i, b) in whole.iter().enumerate() {
                partial.push(*b);
                let got = ws::take_frame(&mut partial, LARGEST_MESSAGE).unwrap();
                if i + 1 < whole.len() {
                    assert!(got.is_none(), "a frame of {n} came out after {} bytes", i + 1);
                } else {
                    assert_eq!(got, Some((true, OP_BINARY, payload.clone())), "length {n}");
                }
            }
            assert!(partial.is_empty());
        }
    }

    #[test]
    fn commands_split_as_the_spec_writes_them() {
        let got: Vec<(String, Vec<&str>)> =
            commands("VFO:0,0,7100000;ready;  trx:0,true,tci;").collect();
        assert_eq!(
            got,
            vec![
                ("vfo".to_string(), vec!["0", "0", "7100000"]),
                ("ready".to_string(), vec![]),
                ("trx".to_string(), vec!["0", "true", "tci"]),
            ]
        );
        assert!(flag("TRUE") && flag("1") && !flag("false") && !flag("yes"));
    }

    #[test]
    fn samples_decode_in_every_format_and_never_past_the_end() {
        let b = |format, length| Block {
            receiver: 0,
            rate: 48_000,
            format,
            length,
            kind: 1,
            channels: 1,
            count: 0,
        };
        let i16s: Vec<u8> = [16384i16, -32768].iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(samples(&b(INT16, 2), &i16s), vec![0.5, -1.0]);
        // 24-bit, little-endian, sign in the top byte.
        let i24s = [0x00, 0x00, 0x40, 0x00, 0x00, 0x80];
        assert_eq!(samples(&b(INT24, 2), &i24s), vec![0.5, -1.0]);
        let i32s: Vec<u8> = [1i32 << 30].iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(samples(&b(INT32, 1), &i32s), vec![0.5]);
        let f32s: Vec<u8> = [0.25f32, -0.75].iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(samples(&b(FLOAT32, 2), &f32s), vec![0.25, -0.75]);
        // A header claiming more than came, and one claiming less.
        assert_eq!(samples(&b(FLOAT32, 99), &f32s).len(), 2);
        assert_eq!(samples(&b(FLOAT32, 1), &f32s), vec![0.25]);
        assert!(samples(&b(7, 2), &f32s).is_empty(), "an unknown format is not guessed at");
    }

    #[test]
    fn a_filter_widens_from_the_edge_nearest_the_carrier() {
        assert_eq!(widened(100.0, 2800.0, 3000.0), (100.0, 3100.0));
        assert_eq!(widened(-2800.0, -100.0, 500.0), (-600.0, -100.0));
        assert_eq!(widened(-3000.0, 3000.0, 4000.0), (-2000.0, 2000.0));
    }

    // ---- a TCI server to talk to ----

    /// What the fake server knows, shared with the test.
    #[derive(Default)]
    struct Radio {
        trx: bool,
        /// Which source the last key-down named, if any.
        source: Option<String>,
        vfo: i64,
        mode: String,
        filter: (i64, i64),
        /// Every text command heard, in order.
        heard: Vec<String>,
        /// Transmit audio received, as floats, and the chrono replies' headers.
        tx_audio: Vec<f32>,
        tx_blocks: Vec<Block>,
        /// Refuse to change mode: echo the old one, as the spec's 200 ms rule
        /// does while another client holds the setting.
        hold_mode: bool,
        /// Swallow key commands without a word.
        deaf_to_trx: bool,
        /// Leave the filter out of the greeting and ignore questions about
        /// it, as sdroxide does.
        no_filter: bool,
        /// Connections accepted.
        connections: usize,
    }

    struct FakeTci {
        port: u16,
        radio: Arc<Mutex<Radio>>,
        /// Push something to the client on the current connection.
        push: Arc<Mutex<Option<TcpStream>>>,
    }

    /// An unmasked server frame.
    fn server_frame(op: u8, payload: &[u8]) -> Vec<u8> {
        let mut f = ws::frame(op, payload, [0; 4]);
        // Same layout, without the mask bit and the key.
        f[1] &= 0x7F;
        let at = match f[1] {
            126 => 4,
            127 => 10,
            _ => 2,
        };
        f.drain(at..at + 4);
        f
    }

    impl FakeTci {
        fn start() -> FakeTci {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let radio = Arc::new(Mutex::new(Radio {
                vfo: 14_074_000,
                mode: "usb".into(),
                filter: (100, 2800),
                ..Radio::default()
            }));
            let push = Arc::new(Mutex::new(None));
            let (r, p) = (radio.clone(), push.clone());
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { return };
                    let (r, p) = (r.clone(), p.clone());
                    thread::spawn(move || FakeTci::serve(stream, r, p));
                }
            });
            FakeTci { port, radio, push }
        }

        fn serve(mut s: TcpStream, radio: Arc<Mutex<Radio>>, push: Arc<Mutex<Option<TcpStream>>>) {
            radio.lock().unwrap().connections += 1;
            // The upgrade.
            let mut got = Vec::new();
            let mut b = [0u8; 1];
            while !got.ends_with(b"\r\n\r\n") {
                if s.read(&mut b).unwrap_or(0) == 0 {
                    return;
                }
                got.push(b[0]);
            }
            let req = String::from_utf8_lossy(&got).into_owned();
            let key = req
                .lines()
                .find_map(|l| l.strip_prefix("Sec-WebSocket-Key: "))
                .unwrap_or_default()
                .trim()
                .to_string();
            // The greeting goes in the same write as the 101, which is the case
            // that loses frames if the client reads its answer carelessly.
            let mut out = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                 Sec-WebSocket-Accept: {}\r\n\r\n",
                ws::accept_for(&key)
            )
            .into_bytes();
            let state = {
                let r = radio.lock().unwrap();
                let filter = match r.no_filter {
                    true => String::new(),
                    false => format!("rx_filter_band:0,{},{};", r.filter.0, r.filter.1),
                };
                format!("trx:0,{};vfo:0,0,{};modulation:0,{};{filter}", r.trx, r.vfo, r.mode)
            };
            let burst = [
                "protocol:fake,2.1;",
                "device:FakeSDR;",
                "vfo_limits:10000,30000000;",
                &state,
                "ready;",
            ];
            for line in burst {
                out.extend(server_frame(OP_TEXT, line.as_bytes()));
            }
            // Kept before greeting, not after. A client that has seen `ready;`
            // may be pushed to at once, and the connection to push down has to
            // exist by then.
            *push.lock().unwrap() = s.try_clone().ok();
            s.write_all(&out).unwrap();

            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                while let Ok(Some((_, op, payload))) = ws::take_frame(&mut buf, LARGEST_MESSAGE) {
                    match op {
                        OP_TEXT => {
                            let text = String::from_utf8_lossy(&payload).into_owned();
                            let reply = FakeTci::obey(&radio, &text);
                            let frame = server_frame(OP_TEXT, reply.as_bytes());
                            if !reply.is_empty() && s.write_all(&frame).is_err() {
                                return;
                            }
                        }
                        OP_BINARY => {
                            if let Some(h) = header(&payload) {
                                let mut r = radio.lock().unwrap();
                                r.tx_audio.extend(samples(&h, &payload[HEADER..]));
                                r.tx_blocks.push(h);
                            }
                        }
                        OP_CLOSE => return,
                        _ => {}
                    }
                }
                match s.read(&mut chunk) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
        }

        /// What a TCI server says back to a command: the new state, echoed.
        fn obey(radio: &Mutex<Radio>, text: &str) -> String {
            let mut r = radio.lock().unwrap();
            let mut reply = String::new();
            for (name, a) in commands(text) {
                r.heard.push(format!("{name}:{}", a.join(",")));
                match (name.as_str(), a.as_slice()) {
                    ("trx", _) if r.deaf_to_trx => {}
                    ("trx", ["0", on, rest @ ..]) => {
                        r.trx = flag(on);
                        r.source = rest.first().map(|s| s.to_string());
                        reply += &format!("trx:0,{};", r.trx);
                    }
                    ("trx", ["0"]) => reply += &format!("trx:0,{};", r.trx),
                    ("vfo", ["0", "0", hz]) => {
                        r.vfo = hz.parse().unwrap_or(r.vfo);
                        reply += &format!("vfo:0,0,{};", r.vfo);
                    }
                    ("modulation", ["0", m]) => {
                        if !r.hold_mode {
                            r.mode = m.to_string();
                        }
                        reply += &format!("modulation:0,{};", r.mode);
                    }
                    ("rx_filter_band", _) if r.no_filter => {}
                    ("rx_filter_band", ["0", lo, hi]) => {
                        r.filter = (lo.parse().unwrap_or(0), hi.parse().unwrap_or(0));
                        reply += &format!("rx_filter_band:0,{},{};", r.filter.0, r.filter.1);
                    }
                    // Echoed as the spec says, at the rate this one actually
                    // runs at, which is not the one asked for: the case of
                    // sdroxide, which ignores the request.
                    ("audio_samplerate", _) => reply += "audio_samplerate:48000;",
                    ("audio_start", _) => reply += "audio_start:0;",
                    _ => {}
                }
            }
            reply
        }

        fn timing() -> Timing {
            Timing { reply: Duration::from_millis(400), retry: Duration::from_millis(100) }
        }

        fn link(&self) -> Arc<Link> {
            Arc::new(Link::open(&format!("127.0.0.1:{}", self.port), FakeTci::timing()))
        }

        fn send(&self, op: u8, payload: &[u8]) {
            let mut p = self.push.lock().unwrap();
            p.as_mut().expect("nobody connected").write_all(&server_frame(op, payload)).unwrap();
        }

        /// Drop the current connection from the server's end.
        fn hang_up(&self) {
            if let Some(s) = self.push.lock().unwrap().take() {
                let _ = s.shutdown(Shutdown::Both);
            }
        }

        fn heard(&self) -> Vec<String> {
            self.radio.lock().unwrap().heard.clone()
        }
    }

    /// A chrono: a header with no samples, whose `length` is the request.
    fn chrono(rate: u32, channels: u32, count: u32, wants: u32) -> Vec<u8> {
        let mut b = block(TX_CHRONO, 0, rate, channels, count, &[]);
        b[20..24].copy_from_slice(&wants.to_le_bytes());
        b
    }

    fn eventually(what: &str, mut f: impl FnMut() -> bool) {
        let until = Instant::now() + Duration::from_secs(3);
        while !f() {
            assert!(Instant::now() < until, "never happened: {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn keying_puts_the_rig_on_the_air_and_taking_it_off_takes_it_off() {
        let rig = FakeTci::start();
        let mut tx = Tci::on(rig.link());
        tx.key(true).expect("could not key");
        assert!(rig.radio.lock().unwrap().trx, "the rig was told to transmit and did not");
        assert_eq!(tx.keyed(), Ok(Some(true)));
        tx.key(false).expect("could not unkey");
        assert!(!rig.radio.lock().unwrap().trx, "the rig stayed keyed");
        assert_eq!(tx.keyed(), Ok(Some(false)));
        let source = rig.radio.lock().unwrap().source.clone();
        assert_eq!(source, None, "with no TCI audio attached it must not ask for any");
    }

    /// The point of TCI: the rig transmits what this app sends it, and only
    /// when this app is sending it.
    #[test]
    fn with_audio_attached_the_rig_transmits_from_tci_and_chronos_are_answered() {
        let rig = FakeTci::start();
        let link = rig.link();
        let mut n = 0.0f32;
        let _tx_audio = link.attach_tx(Box::new(move |buf: &mut [f32], rate, ch| {
            assert_eq!((rate, ch), (12_000, 1), "the chrono's own rate and channels");
            for v in buf.iter_mut() {
                n += 1.0;
                *v = n / 1000.0;
            }
        }));
        let mut tx = Tci::on(link.clone());
        tx.key(true).unwrap();
        assert_eq!(rig.radio.lock().unwrap().source.as_deref(), Some("tci"));
        let heard = rig.heard();
        let on = heard.contains(&"audio_start:0".to_string());
        assert!(on, "transmit audio needs the stream on: {heard:?}");

        // Two chronos, mono at 12 kHz, as a server honouring the request sends.
        for count in [7, 8] {
            rig.send(OP_BINARY, &chrono(12_000, 1, count, 256));
        }
        eventually("both chronos answered", || rig.radio.lock().unwrap().tx_blocks.len() == 2);
        let r = rig.radio.lock().unwrap();
        assert_eq!(r.tx_audio.len(), 512, "each chrono asked for 256");
        assert_eq!(r.tx_audio[0], 0.001);
        assert_eq!(r.tx_audio[511], 0.512, "audio carried on from one chrono to the next");
        let b = r.tx_blocks[1];
        assert_eq!(
            (b.kind, b.rate, b.channels, b.length, b.format, b.count),
            (TX_AUDIO_STREAM, 12_000, 1, 256, FLOAT32, 8),
            "the answer's header: its type, the chrono's rate and channels, the length asked \
             for, float32, and the chrono's own count"
        );
    }

    /// A stereo chrono, as sdroxide sends: `length` counts every sample of
    /// every channel, and the answer is interleaved to match.
    #[test]
    fn a_stereo_chrono_is_answered_in_stereo() {
        let rig = FakeTci::start();
        let link = rig.link();
        let _tx_audio = link.attach_tx(Box::new(|buf: &mut [f32], rate, ch| {
            assert_eq!((rate, ch), (48_000, 2));
            for f in buf.chunks_mut(ch) {
                f.fill(0.5);
            }
        }));
        link.wait_ready(Duration::from_secs(1)).unwrap();
        rig.send(OP_BINARY, &chrono(48_000, 2, 0, 960));
        eventually("the chrono answered", || !rig.radio.lock().unwrap().tx_blocks.is_empty());
        let r = rig.radio.lock().unwrap();
        assert_eq!(r.tx_blocks[0].channels, 2);
        assert_eq!(r.tx_audio.len(), 960);
        assert!(r.tx_audio.iter().all(|&v| v == 0.5));
    }

    /// Receive audio is decoded by its own header, not by what was asked
    /// for, and only receiver 0's reaches the sink.
    #[test]
    fn receive_audio_arrives_at_whatever_rate_the_server_chose() {
        let rig = FakeTci::start();
        let link = rig.link();
        // Each block as it arrived: samples, rate, channels.
        type Heard = Vec<(Vec<f32>, u32, usize)>;
        let got: Arc<Mutex<Heard>> = Arc::default();
        let g = got.clone();
        let _rx = link.attach_rx(Box::new(move |s: &[f32], rate, ch| {
            g.lock().unwrap().push((s.to_vec(), rate, ch))
        }));
        eventually("audio asked for", || rig.heard().contains(&"audio_start:0".to_string()));
        let heard = rig.heard();
        let at = |c: &str| heard.iter().position(|h| h == c).unwrap();
        let first = at("audio_samplerate:12000") < at("audio_start:0");
        assert!(first, "the format is set before the stream starts");
        assert!(heard.contains(&"audio_stream_channels:1".to_string()));

        rig.send(OP_BINARY, &block(RX_AUDIO_STREAM, 1, 48_000, 2, 0, &[9.0, 9.0]));
        rig.send(OP_BINARY, &block(RX_AUDIO_STREAM, 0, 48_000, 2, 0, &[0.1, 0.2, 0.3, 0.4]));
        eventually("receiver 0's audio delivered", || !got.lock().unwrap().is_empty());
        thread::sleep(Duration::from_millis(50));
        let got = got.lock().unwrap();
        assert_eq!(got.len(), 1, "receiver 1's audio is not this app's");
        assert_eq!(got[0], (vec![0.1, 0.2, 0.3, 0.4], 48_000, 2));
    }

    #[test]
    fn a_dial_turned_on_the_radio_shows_up_without_being_asked() {
        let rig = FakeTci::start();
        let mut tx = Tci::on(rig.link());
        assert_eq!(tx.dial_hz(), Ok(Some(14_074_000.0)));
        assert_eq!(tx.dial_mode(), Ok(Some("USB".to_string())));
        assert_eq!(tx.width_hz(), Ok(Some(2700.0)));
        let before = rig.heard().len();
        rig.send(OP_TEXT, b"vfo:0,0,7074000;modulation:0,digu;");
        eventually("the new dial", || tx.dial_hz() == Ok(Some(7_074_000.0)));
        assert_eq!(tx.dial_mode(), Ok(Some("DIGU".to_string())));
        let asked = rig.heard().len() - before;
        assert_eq!(asked, 0, "readings came from what the rig pushed, not from asking");
    }

    #[test]
    fn tuning_and_mode_and_width_are_sent_in_tcis_words() {
        let rig = FakeTci::start();
        let mut tx = Tci::on(rig.link());
        tx.tune(7_074_000.4).unwrap();
        tx.set_mode("DIGU").unwrap();
        tx.set_width_hz(3000.0).unwrap();
        let heard = rig.heard();
        for want in ["vfo:0,0,7074000", "modulation:0,digu", "rx_filter_band:0,100,3100"] {
            assert!(heard.contains(&want.to_string()), "{want} not in {heard:?}");
        }
        assert_eq!(tx.dial_hz(), Ok(Some(7_074_000.0)));
        assert_eq!(tx.width_hz(), Ok(Some(3000.0)));
    }

    /// A rig that never mentions its filter has none to show. It is asked
    /// once, not on every poll, because each unanswered question holds the
    /// supervisor for a reply timeout, and a key-down can be waiting behind it.
    #[test]
    fn a_filter_the_rig_never_mentions_is_asked_about_once() {
        let rig = FakeTci::start();
        rig.radio.lock().unwrap().no_filter = true;
        let mut tx = Tci::on(rig.link());
        assert_eq!(tx.width_hz(), Ok(None));
        let t = Instant::now();
        assert_eq!(tx.width_hz(), Ok(None));
        assert!(t.elapsed() < Duration::from_millis(50), "asked again: {:?}", t.elapsed());
        let asked = rig.heard().iter().filter(|h| h.starts_with("rx_filter_band")).count();
        assert_eq!(asked, 1);
        let refused = Err(Fault::Rejected { doing: SETTING_WIDTH, code: -11 });
        assert_eq!(tx.set_width_hz(3000.0), refused, "a filter it will not describe");
        // The rest of the rig is unaffected.
        assert_eq!(tx.dial_hz(), Ok(Some(14_074_000.0)));
    }

    /// The rig answering with the old value is the rig declining, and is
    /// reported as that, not as silence.
    #[test]
    fn a_mode_the_rig_holds_on_to_is_a_refusal() {
        let rig = FakeTci::start();
        rig.radio.lock().unwrap().hold_mode = true;
        let mut tx = Tci::on(rig.link());
        assert_eq!(tx.set_mode("DIGU"), Err(Fault::Rejected { doing: SETTING_MODE, code: -9 }));
    }

    /// A key-down nobody acknowledged has to read as "possibly keyed". The
    /// supervisor does that for a timeout, and not for a refusal.
    #[test]
    fn a_key_that_is_never_acknowledged_is_a_timeout_not_a_refusal() {
        let rig = FakeTci::start();
        rig.radio.lock().unwrap().deaf_to_trx = true;
        let mut tx = Tci::on(rig.link());
        assert_eq!(tx.key(true), Err(Fault::Timeout));
    }

    #[test]
    fn nobody_there_is_a_link_fault_said_promptly() {
        // A port nothing listens on: bind one and let it go.
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let link = Arc::new(Link::open(&format!("127.0.0.1:{port}"), FakeTci::timing()));
        let mut tx = Tci::on(link);
        let t = Instant::now();
        match tx.key(true) {
            Err(Fault::Link(e)) => assert!(e.contains(&port.to_string()), "says where: {e}"),
            other => panic!("expected a link fault, got {other:?}"),
        }
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    /// The link comes back by itself, and audio that was flowing is asked for
    /// again on the new connection.
    #[test]
    fn a_dropped_link_comes_back_and_resumes_the_audio() {
        let rig = FakeTci::start();
        let link = rig.link();
        let _rx = link.attach_rx(Box::new(|_: &[f32], _, _| {}));
        let mut tx = Tci::on(link.clone());
        let starts = |rig: &FakeTci| rig.heard().iter().filter(|h| *h == "audio_start:0").count();
        eventually("audio asked for", || starts(&rig) == 1);
        rig.hang_up();
        eventually("a second connection", || rig.radio.lock().unwrap().connections == 2);
        eventually("audio asked for again", || starts(&rig) == 2);
        eventually("keyable again", || tx.key(true).is_ok());
        assert!(rig.radio.lock().unwrap().trx);
    }

    /// Detaching the last audio user stops the stream, and the link goes when
    /// its last holder does.
    #[test]
    fn audio_stops_when_nothing_wants_it() {
        let rig = FakeTci::start();
        let link = rig.link();
        let rx = link.attach_rx(Box::new(|_: &[f32], _, _| {}));
        let tx = link.attach_tx(Box::new(|_: &mut [f32], _, _| {}));
        eventually("audio asked for", || rig.heard().contains(&"audio_start:0".to_string()));
        drop(rx);
        thread::sleep(Duration::from_millis(50));
        assert!(!rig.heard().contains(&"audio_stop:0".to_string()), "transmit still wanted it");
        drop(tx);
        eventually("audio stopped", || rig.heard().contains(&"audio_stop:0".to_string()));
    }

    #[test]
    fn the_shared_link_is_shared() {
        let rig = FakeTci::start();
        let addr = format!("127.0.0.1:{}", rig.port);
        let a = link(&addr);
        let b = link(&addr);
        assert!(Arc::ptr_eq(&a, &b), "two users of one server made two connections");
        a.wait_ready(Duration::from_secs(1)).unwrap();
        assert_eq!(rig.radio.lock().unwrap().connections, 1);
    }
}
