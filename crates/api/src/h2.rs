//! HTTP/2, as much of it as gRPC over one connection needs.
//!
//! BuildKit's clients speak gRPC to the daemon, and gRPC is HTTP/2. The
//! usual way to get HTTP/2 in Rust brings an async runtime with it, and
//! this project has none on purpose (`clone3` wants one thread). What
//! is needed is small enough to write down: frames, HPACK, flow-control
//! windows, and the five-byte envelope gRPC puts around a message.
//!
//! One thread reads the connection and hands each stream its frames
//! over a channel; a stream's own thread does the talking. Both roles
//! are here, because a build uses both: the daemon is the server on the
//! connection a client opens for `/grpc`, and the *client* on the one
//! it opens for `/session`, where the daemon asks for the build context.
//!
//! Not here, because nothing that talks to this needs it: TLS, server
//! push, priorities (read and ignored), and compressed gRPC messages
//! (never offered, so never sent).

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};

use crate::h2_tables::{HUFFMAN, STATIC};

const DATA: u8 = 0;
const HEADERS: u8 = 1;
const RST_STREAM: u8 = 3;
const SETTINGS: u8 = 4;
const PING: u8 = 6;
const GOAWAY: u8 = 7;
const WINDOW_UPDATE: u8 = 8;
const CONTINUATION: u8 = 9;

const END_STREAM: u8 = 0x1;
const ACK: u8 = 0x1;
const END_HEADERS: u8 = 0x4;
const PADDED: u8 = 0x8;
const PRIORITY: u8 = 0x20;

/// What a client says first, so that an HTTP/1 server fails loudly.
pub const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
/// The largest frame anyone may send without being told otherwise, and
/// we never tell anyone otherwise.
const MAX_FRAME: usize = 16_384;
/// The window every stream and connection starts with.
const DEFAULT_WINDOW: i64 = 65_535;
/// The most a peer's header block, or one gRPC message, may come to.
const MAX_HEADER_BLOCK: usize = 64 * 1024;
const MAX_MESSAGE: usize = 64 * 1024 * 1024;

pub type Headers = Vec<(String, String)>;

fn bad(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.to_owned())
}

// --- HPACK -----------------------------------------------------------------

/// An integer with an `n`-bit prefix (RFC 7541 5.1).
fn read_int(buf: &[u8], at: &mut usize, n: u8) -> io::Result<usize> {
    let mask = (1usize << n) - 1;
    let first = *buf
        .get(*at)
        .ok_or_else(|| bad("header block ends in an integer"))? as usize
        & mask;
    *at += 1;
    if first < mask {
        return Ok(first);
    }
    let (mut value, mut shift) = (mask, 0u32);
    loop {
        let b = *buf
            .get(*at)
            .ok_or_else(|| bad("header block ends in an integer"))? as usize;
        *at += 1;
        if shift > 28 {
            return Err(bad("an integer in a header block is too large"));
        }
        value += (b & 0x7f) << shift;
        shift += 7;
        if b & 0x80 == 0 {
            return Ok(value);
        }
    }
}

fn write_int(out: &mut Vec<u8>, first: u8, n: u8, mut value: usize) {
    let mask = (1usize << n) - 1;
    if value < mask {
        out.push(first | value as u8);
        return;
    }
    out.push(first | mask as u8);
    value -= mask;
    while value >= 0x80 {
        out.push((value & 0x7f) as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// The Huffman code of RFC 7541, read a bit at a time against a map of
/// every code. Header blocks are short; a faster decoder buys nothing.
fn huffman(bytes: &[u8]) -> io::Result<Vec<u8>> {
    static CODES: std::sync::OnceLock<HashMap<(u32, u8), u16>> = std::sync::OnceLock::new();
    let codes = CODES.get_or_init(|| {
        HUFFMAN
            .iter()
            .enumerate()
            .map(|(sym, (code, len))| ((*code, *len), sym as u16))
            .collect()
    });
    let mut out = Vec::with_capacity(bytes.len() * 2);
    let (mut code, mut len) = (0u32, 0u8);
    for byte in bytes {
        for bit in (0..8).rev() {
            code = code << 1 | u32::from(byte >> bit & 1);
            len += 1;
            if let Some(sym) = codes.get(&(code, len)) {
                if *sym == 256 {
                    return Err(bad("end-of-string inside a Huffman string"));
                }
                out.push(*sym as u8);
                (code, len) = (0, 0);
            } else if len > 30 {
                return Err(bad("not a Huffman code"));
            }
        }
    }
    // What is left over is padding: fewer than eight bits, all ones.
    if len > 7 || code != (1u32 << len) - 1 {
        return Err(bad("a Huffman string ends mid-symbol"));
    }
    Ok(out)
}

fn read_string(buf: &[u8], at: &mut usize) -> io::Result<String> {
    let coded = buf
        .get(*at)
        .ok_or_else(|| bad("header block ends in a string"))?
        & 0x80
        != 0;
    let len = read_int(buf, at, 7)?;
    let end = at.checked_add(len).filter(|e| *e <= buf.len());
    let raw = &buf[*at..end.ok_or_else(|| bad("a string runs past its header block"))?];
    *at += len;
    let bytes = if coded { huffman(raw)? } else { raw.to_vec() };
    String::from_utf8(bytes).map_err(|_| bad("a header is not UTF-8"))
}

/// One direction's header decoder: the peer's dynamic table lives here,
/// so every header block of a connection must pass through, in order.
pub struct Decoder {
    dynamic: VecDeque<(String, String)>,
    size: usize,
    max: usize,
}

impl Default for Decoder {
    fn default() -> Self {
        Self {
            dynamic: VecDeque::new(),
            size: 0,
            max: 4096,
        }
    }
}

impl Decoder {
    fn lookup(&self, index: usize) -> io::Result<(String, String)> {
        match index {
            0 => Err(bad("header index zero")),
            i if i <= STATIC.len() => {
                let (n, v) = STATIC[i - 1];
                Ok((n.to_owned(), v.to_owned()))
            }
            i => self
                .dynamic
                .get(i - STATIC.len() - 1)
                .cloned()
                .ok_or_else(|| bad("header index past the table")),
        }
    }

    fn evict(&mut self) {
        while self.size > self.max {
            match self.dynamic.pop_back() {
                Some((n, v)) => self.size -= n.len() + v.len() + 32,
                None => break,
            }
        }
    }

    fn remember(&mut self, name: &str, value: &str) {
        self.size += name.len() + value.len() + 32;
        self.dynamic.push_front((name.to_owned(), value.to_owned()));
        self.evict();
    }

    pub fn decode(&mut self, block: &[u8]) -> io::Result<Headers> {
        let mut out = Vec::new();
        let mut at = 0;
        while at < block.len() {
            let b = block[at];
            if b & 0x80 != 0 {
                let index = read_int(block, &mut at, 7)?;
                out.push(self.lookup(index)?);
                continue;
            }
            if b & 0xe0 == 0x20 {
                // The table's size, never more than the 4096 we allow.
                self.max = read_int(block, &mut at, 5)?.min(4096);
                self.evict();
                continue;
            }
            // A literal, three ways: remembered (01), not (0000), never (0001).
            let (remembered, prefix) = if b & 0x40 != 0 { (true, 6) } else { (false, 4) };
            let index = read_int(block, &mut at, prefix)?;
            let name = match index {
                0 => read_string(block, &mut at)?,
                i => self.lookup(i)?.0,
            };
            let value = read_string(block, &mut at)?;
            if remembered {
                self.remember(&name, &value);
            }
            out.push((name, value));
        }
        Ok(out)
    }
}

/// A header block the plainest way there is: every header a literal,
/// spelled out, remembered by nobody. A few bytes longer than it could
/// be, and no state to keep in step with the peer.
pub fn encode(headers: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, value) in headers {
        out.push(0x00);
        write_int(&mut out, 0, 7, name.len());
        out.extend_from_slice(name.as_bytes());
        write_int(&mut out, 0, 7, value.len());
        out.extend_from_slice(value.as_bytes());
    }
    out
}

// --- frames ----------------------------------------------------------------

struct Frame {
    kind: u8,
    flags: u8,
    stream: u32,
    payload: Vec<u8>,
}

fn read_frame(r: &mut impl Read) -> io::Result<Frame> {
    let mut head = [0u8; 9];
    r.read_exact(&mut head)?;
    let len = u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize;
    if len > MAX_FRAME {
        return Err(bad("a frame larger than was agreed"));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok(Frame {
        kind: head[3],
        flags: head[4],
        stream: u32::from_be_bytes([head[5], head[6], head[7], head[8]]) & 0x7fff_ffff,
        payload,
    })
}

fn write_frame(
    w: &mut impl Write,
    kind: u8,
    flags: u8,
    stream: u32,
    payload: &[u8],
) -> io::Result<()> {
    let mut frame = Vec::with_capacity(9 + payload.len());
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
    frame.push(kind);
    frame.push(flags);
    frame.extend_from_slice(&stream.to_be_bytes());
    frame.extend_from_slice(payload);
    w.write_all(&frame)
}

// --- a connection ----------------------------------------------------------

enum Event {
    Headers(Headers, bool),
    Data(Vec<u8>, bool),
    Reset,
}

struct Flow {
    /// How much more this side may send: on the connection, and on each
    /// stream. Signed, because a peer may shrink a window below zero.
    conn: i64,
    streams: HashMap<u32, i64>,
    initial: i64,
    inbox: HashMap<u32, Sender<Event>>,
    next_id: u32,
    dead: bool,
}

struct Shared {
    out: Mutex<TcpStream>,
    flow: Mutex<Flow>,
    moved: Condvar,
}

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn new(out: TcpStream) -> Arc<Self> {
        Arc::new(Self {
            out: Mutex::new(out),
            flow: Mutex::new(Flow {
                conn: DEFAULT_WINDOW,
                streams: HashMap::new(),
                initial: DEFAULT_WINDOW,
                inbox: HashMap::new(),
                next_id: 1,
                dead: false,
            }),
            moved: Condvar::new(),
        })
    }

    fn frame(&self, kind: u8, flags: u8, stream: u32, payload: &[u8]) -> io::Result<()> {
        write_frame(&mut *locked(&self.out), kind, flags, stream, payload)
    }

    /// Send `data` on a stream, as fast as the two windows allow and no
    /// faster: this is where a sender waits for a slow reader.
    fn data(&self, stream: u32, mut data: &[u8], end: bool) -> io::Result<()> {
        loop {
            let take = {
                let mut flow = locked(&self.flow);
                loop {
                    if flow.dead {
                        return Err(io::ErrorKind::BrokenPipe.into());
                    }
                    let Some(window) = flow.streams.get(&stream).copied() else {
                        return Err(io::ErrorKind::ConnectionReset.into());
                    };
                    let room = window.min(flow.conn);
                    if data.is_empty() || room > 0 {
                        let take = data.len().min(MAX_FRAME).min(room.max(0) as usize);
                        flow.conn -= take as i64;
                        if let Some(w) = flow.streams.get_mut(&stream) {
                            *w -= take as i64;
                        }
                        break take;
                    }
                    flow = self.moved.wait(flow).unwrap_or_else(|e| e.into_inner());
                }
            };
            let last = take == data.len();
            let flags = if last && end { END_STREAM } else { 0 };
            self.frame(DATA, flags, stream, &data[..take])?;
            data = &data[take..];
            if last {
                return Ok(());
            }
        }
    }

    fn open(self: &Arc<Self>, id: u32) -> Stream {
        let (tx, rx) = channel();
        let mut flow = locked(&self.flow);
        let initial = flow.initial;
        flow.streams.insert(id, initial);
        flow.inbox.insert(id, tx);
        Stream {
            id,
            shared: Arc::clone(self),
            rx,
            pending: Vec::new(),
            ended: false,
            sent_end: false,
            received: Vec::new(),
        }
    }

    fn forget(&self, id: u32) {
        let mut flow = locked(&self.flow);
        flow.streams.remove(&id);
        flow.inbox.remove(&id);
        self.moved.notify_all();
    }
}

/// One request and its answer: a gRPC call, from either end.
pub struct Stream {
    pub id: u32,
    shared: Arc<Shared>,
    rx: Receiver<Event>,
    pending: Vec<u8>,
    ended: bool,
    sent_end: bool,
    /// Headers the peer has sent on this stream since it was opened:
    /// for a client, the response's headers and then its trailers.
    pub received: Headers,
}

/// The sending half of a stream, for a second thread: one that
/// writes while the stream's own thread reads.
pub struct Sending {
    id: u32,
    shared: Arc<Shared>,
}

impl Sending {
    pub fn message(&self, message: &[u8]) -> io::Result<()> {
        let mut framed = Vec::with_capacity(5 + message.len());
        framed.push(0);
        framed.extend_from_slice(&(message.len() as u32).to_be_bytes());
        framed.extend_from_slice(message);
        self.shared.data(self.id, &framed, false)
    }

    pub fn close(&self) -> io::Result<()> {
        self.shared.data(self.id, &[], true)
    }
}

impl Stream {
    /// A handle another thread can send this stream's messages with.
    pub fn sending(&self) -> Sending {
        Sending {
            id: self.id,
            shared: Arc::clone(&self.shared),
        }
    }

    pub fn send_headers(&mut self, headers: &[(&str, &str)], end: bool) -> io::Result<()> {
        let flags = END_HEADERS | if end { END_STREAM } else { 0 };
        self.sent_end |= end;
        self.shared.frame(HEADERS, flags, self.id, &encode(headers))
    }

    /// One gRPC message: a zero for "not compressed", its length, itself.
    pub fn send_message(&mut self, message: &[u8]) -> io::Result<()> {
        let mut framed = Vec::with_capacity(5 + message.len());
        framed.push(0);
        framed.extend_from_slice(&(message.len() as u32).to_be_bytes());
        framed.extend_from_slice(message);
        self.shared.data(self.id, &framed, false)
    }

    /// A client's "that is all I have to say".
    pub fn close_send(&mut self) -> io::Result<()> {
        self.sent_end = true;
        self.shared.data(self.id, &[], true)
    }

    /// A server's last word: the trailers that carry the gRPC status.
    pub fn finish(&mut self, status: u32, message: &str) -> io::Result<()> {
        let status = status.to_string();
        let mut trailers = vec![("grpc-status", status.as_str())];
        if !message.is_empty() {
            trailers.push(("grpc-message", message));
        }
        self.send_headers(&trailers, true)
    }

    /// The first headers of a server's answer.
    pub fn respond(&mut self) -> io::Result<()> {
        self.send_headers(
            &[(":status", "200"), ("content-type", "application/grpc")],
            false,
        )
    }

    /// The next gRPC message, or `None` when the peer has said its last.
    pub fn recv_message(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            if self.pending.len() >= 5 {
                if self.pending[0] != 0 {
                    return Err(bad("a compressed gRPC message, which was never offered"));
                }
                let len = u32::from_be_bytes([
                    self.pending[1],
                    self.pending[2],
                    self.pending[3],
                    self.pending[4],
                ]) as usize;
                if len > MAX_MESSAGE {
                    return Err(bad("a gRPC message larger than this will hold"));
                }
                if self.pending.len() >= 5 + len {
                    let message = self.pending[5..5 + len].to_vec();
                    self.pending.drain(..5 + len);
                    return Ok(Some(message));
                }
            }
            if self.ended {
                return match self.pending.is_empty() {
                    true => Ok(None),
                    false => Err(bad("the stream ended inside a gRPC message")),
                };
            }
            match self.rx.recv() {
                Ok(Event::Data(data, end)) => {
                    self.pending.extend_from_slice(&data);
                    self.ended = end;
                }
                Ok(Event::Headers(headers, end)) => {
                    self.received.extend(headers);
                    self.ended = end;
                }
                Ok(Event::Reset) | Err(_) => self.ended = true,
            }
        }
    }

    /// The gRPC status in what the peer has sent, once it has ended.
    pub fn status(&self) -> Option<(u32, String)> {
        let find = |name: &str| {
            self.received
                .iter()
                .rev()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.clone())
        };
        Some((
            find("grpc-status")?.parse().ok()?,
            find("grpc-message").unwrap_or_default(),
        ))
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // Left before both sides were done: say so, or the peer waits.
        if !(self.ended && self.sent_end) {
            let _ = self
                .shared
                .frame(RST_STREAM, 0, self.id, &8u32.to_be_bytes());
        }
        self.shared.forget(self.id);
    }
}

type Handler = dyn Fn(Headers, Stream) + Send + Sync;

/// Read frames until the connection ends, handing each stream its own.
fn pump(shared: &Arc<Shared>, mut input: TcpStream, serve: Option<Arc<Handler>>) -> io::Result<()> {
    let mut hpack = Decoder::default();
    loop {
        let f = read_frame(&mut input)?;
        match f.kind {
            SETTINGS if f.flags & ACK == 0 => {
                for pair in f.payload.as_chunks::<6>().0 {
                    let value = u32::from_be_bytes([pair[2], pair[3], pair[4], pair[5]]);
                    // INITIAL_WINDOW_SIZE: moves every stream's window
                    // by the difference, including the ones in flight.
                    if u16::from_be_bytes([pair[0], pair[1]]) == 4 {
                        let mut flow = locked(&shared.flow);
                        let delta = i64::from(value) - flow.initial;
                        flow.initial = i64::from(value);
                        for w in flow.streams.values_mut() {
                            *w += delta;
                        }
                    }
                }
                shared.moved.notify_all();
                shared.frame(SETTINGS, ACK, 0, &[])?;
            }
            PING if f.flags & ACK == 0 => shared.frame(PING, ACK, 0, &f.payload)?,
            WINDOW_UPDATE if f.payload.len() == 4 => {
                let n = i64::from(
                    u32::from_be_bytes([f.payload[0], f.payload[1], f.payload[2], f.payload[3]])
                        & 0x7fff_ffff,
                );
                let mut flow = locked(&shared.flow);
                if f.stream == 0 {
                    flow.conn += n;
                } else if let Some(w) = flow.streams.get_mut(&f.stream) {
                    *w += n;
                }
                shared.moved.notify_all();
            }
            HEADERS => {
                let mut block = f.payload;
                let mut skip = 0;
                let mut pad = 0;
                if f.flags & PADDED != 0 {
                    pad = usize::from(*block.first().ok_or_else(|| bad("an empty padded frame"))?);
                    skip += 1;
                }
                if f.flags & PRIORITY != 0 {
                    skip += 5;
                }
                if skip + pad > block.len() {
                    return Err(bad("padding longer than its frame"));
                }
                block.truncate(block.len() - pad);
                block.drain(..skip);
                let mut done = f.flags & END_HEADERS != 0;
                while !done {
                    let more = read_frame(&mut input)?;
                    if more.kind != CONTINUATION || more.stream != f.stream {
                        return Err(bad("a header block was interrupted"));
                    }
                    block.extend_from_slice(&more.payload);
                    if block.len() > MAX_HEADER_BLOCK {
                        return Err(bad("a header block larger than this will hold"));
                    }
                    done = more.flags & END_HEADERS != 0;
                }
                let headers = hpack.decode(&block)?;
                let end = f.flags & END_STREAM != 0;
                let known = locked(&shared.flow).inbox.get(&f.stream).cloned();
                match (known, &serve) {
                    (Some(tx), _) => drop(tx.send(Event::Headers(headers, end))),
                    // A request: a stream the client opened, odd-numbered.
                    (None, Some(handler)) if f.stream % 2 == 1 => {
                        let mut stream = shared.open(f.stream);
                        stream.ended = end;
                        let handler = Arc::clone(handler);
                        std::thread::spawn(move || handler(headers, stream));
                    }
                    _ => {}
                }
            }
            DATA => {
                let mut data = f.payload;
                let len = data.len();
                if f.flags & PADDED != 0 {
                    let pad =
                        usize::from(*data.first().ok_or_else(|| bad("an empty padded frame"))?);
                    if pad + 1 > data.len() {
                        return Err(bad("padding longer than its frame"));
                    }
                    data.truncate(data.len() - pad);
                    data.remove(0);
                }
                let end = f.flags & END_STREAM != 0;
                if let Some(tx) = locked(&shared.flow).inbox.get(&f.stream) {
                    let _ = tx.send(Event::Data(data, end));
                }
                // Read is read: give the window back at once. Nothing
                // here holds a stream's data for long enough to matter.
                if len > 0 {
                    let n = (len as u32).to_be_bytes();
                    shared.frame(WINDOW_UPDATE, 0, 0, &n)?;
                    if !end {
                        shared.frame(WINDOW_UPDATE, 0, f.stream, &n)?;
                    }
                }
            }
            RST_STREAM => {
                let mut flow = locked(&shared.flow);
                if let Some(tx) = flow.inbox.remove(&f.stream) {
                    let _ = tx.send(Event::Reset);
                }
                flow.streams.remove(&f.stream);
                shared.moved.notify_all();
            }
            GOAWAY => return Ok(()),
            // Acks, priorities, and whatever a later HTTP/2 adds.
            _ => {}
        }
    }
}

fn hang_up(shared: &Shared) {
    let mut flow = locked(&shared.flow);
    flow.dead = true;
    // Dropping the senders is what wakes every stream still listening.
    flow.inbox.clear();
    shared.moved.notify_all();
}

/// Be the server on `stream`: read the client's preface, then answer
/// every request with `handler` on a thread of its own, until the
/// connection ends. The 101 that switched protocols is already sent.
pub fn serve(
    stream: &TcpStream,
    handler: impl Fn(Headers, Stream) + Send + Sync + 'static,
) -> io::Result<()> {
    let mut input = stream.try_clone()?;
    let shared = Shared::new(stream.try_clone()?);
    shared.frame(SETTINGS, 0, 0, &[])?;
    let mut preface = [0u8; 24];
    input.read_exact(&mut preface)?;
    if preface != PREFACE {
        return Err(bad("not an HTTP/2 client"));
    }
    let done = pump(&shared, input, Some(Arc::new(handler)));
    hang_up(&shared);
    done
}

/// The client's end of a connection, for making calls on.
pub struct Client {
    shared: Arc<Shared>,
}

impl Client {
    /// Be the client on `stream`. A thread reads it from here on.
    pub fn start(stream: &TcpStream) -> io::Result<Self> {
        let input = stream.try_clone()?;
        let shared = Shared::new(stream.try_clone()?);
        locked(&shared.out).write_all(PREFACE)?;
        shared.frame(SETTINGS, 0, 0, &[])?;
        let reader = Arc::clone(&shared);
        std::thread::spawn(move || {
            let _ = pump(&reader, input, None);
            hang_up(&reader);
        });
        Ok(Self { shared })
    }

    /// Begin a gRPC call. `extra` are its metadata.
    pub fn call(&self, path: &str, extra: &[(&str, &str)]) -> io::Result<Stream> {
        let id = {
            let mut flow = locked(&self.shared.flow);
            if flow.dead {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let id = flow.next_id;
            flow.next_id += 2;
            id
        };
        let mut stream = self.shared.open(id);
        let mut headers = vec![
            (":method", "POST"),
            (":scheme", "http"),
            (":path", path),
            (":authority", "localhost"),
            ("content-type", "application/grpc"),
            ("te", "trailers"),
        ];
        headers.extend_from_slice(extra);
        stream.send_headers(&headers, false)?;
        Ok(stream)
    }

    /// Wait until the connection ends.
    pub fn wait(&self) {
        let mut flow = locked(&self.shared.flow);
        while !flow.dead {
            flow = self
                .shared
                .moved
                .wait(flow)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    // Header blocks grpc-go really sent, in order, and what they say.
    const REQUESTS: &[(&str, &[(&str, &str)])] = &[
        (
            "8386459b6293c7e978ed3512753257ee15ef1ea4d87a18ce642791ecea5b114186a0e41d139d095f8b1d75d0620d263d4c4d65647a8a9acac8b4c7602bba25c540027465864d833505b11f408e9acac8b0c842d6958b510f21aa9b839bd9ab40884d83216b1d85a93fa70016648cb8e48dc71be27e374612846013619257db79e69b8d675e18424699744cc8d4aeb4b003",
            &[
                (":method", "POST"),
                (":scheme", "http"),
                (":path", "/moby.buildkit.v1.Control/ListWorkers"),
                (":authority", "localhost"),
                ("content-type", "application/grpc"),
                ("user-agent", "grpc-go/1.72.2"),
                ("te", "trailers"),
                ("grpc-accept-encoding", "gzip"),
                (
                    "traceparent",
                    "00-3c366d5bb929b7a1e1a0251df958845b-78a11c43723d4f74-01",
                ),
            ],
        ),
        (
            "838645986293c7e978ed3512753257ee15ef1ea4d87a18dc91a6d47fc4c3c2c1c07f00a80016648cb8e48dc71be27e374612846013619257db79e69b8d66c6ebcf32fcacb6e3ee8cadac00ff",
            &[
                (":method", "POST"),
                (":scheme", "http"),
                (":path", "/moby.buildkit.v1.Control/Status"),
                (":authority", "localhost"),
                ("content-type", "application/grpc"),
                ("user-agent", "grpc-go/1.72.2"),
                ("te", "trailers"),
                ("grpc-accept-encoding", "gzip"),
                (
                    "traceparent",
                    "00-3c366d5bb929b7a1e1a0251df958845b-5a78839f35697ae5-01",
                ),
            ],
        ),
        (
            "838645976293c7e978ed3512753257ee15ef1ea4d87a18dc7a3b97c6c5c4c3c27f00a70016648cb8e48dc71be27e374612846013619257db79e69b8d67dd6860189e8dd209d70afac00f",
            &[
                (":method", "POST"),
                (":scheme", "http"),
                (":path", "/moby.buildkit.v1.Control/Solve"),
                (":authority", "localhost"),
                ("content-type", "application/grpc"),
                ("user-agent", "grpc-go/1.72.2"),
                ("te", "trailers"),
                ("grpc-accept-encoding", "gzip"),
                (
                    "traceparent",
                    "00-3c366d5bb929b7a1e1a0251df958845b-974a0a28b7c276e9-01",
                ),
            ],
        ),
        (
            "8386459f6293c7e978ed3512753257ee15e5b0f524b548be7cf76ed869262b1acd54dfc8c7c6c5c440899acac8b24d494f6a7f870b4fbefbee336f40938ed351275325621ea4d87a0759968ed35121a492a42f84bd85e0b2f93a5e40a87641b91f5a537f02a70016648cb8e48dc71be27e374612846013619257db79e69b8d61363940191c13eebc3919796007",
            &[
                (":method", "POST"),
                (":scheme", "http"),
                (":path", "/moby.buildkit.v1.frontend.LLBBridge/Ping"),
                (":authority", "localhost"),
                ("content-type", "application/grpc"),
                ("user-agent", "grpc-go/1.72.2"),
                ("te", "trailers"),
                ("grpc-accept-encoding", "gzip"),
                ("grpc-timeout", "14999963u"),
                ("buildkit-controlapi-buildid", "m191eq2wefxot8s2l7da6bkmt"),
                (
                    "traceparent",
                    "00-3c366d5bb929b7a1e1a0251df958845b-25af01d62978ad38-01",
                ),
            ],
        ),
        (
            "838645a06293c7e978ed3512753257ee15e5b0f524b548be7cf76ed869262b1b4a9b6cabcccbcac9c8c07f00a80016648cb8e48dc71be27e374612846013619257db79e69b8d695c7e323249192b8d4923efac00ff",
            &[
                (":method", "POST"),
                (":scheme", "http"),
                (":path", "/moby.buildkit.v1.frontend.LLBBridge/Return"),
                (":authority", "localhost"),
                ("content-type", "application/grpc"),
                ("user-agent", "grpc-go/1.72.2"),
                ("te", "trailers"),
                ("grpc-accept-encoding", "gzip"),
                ("buildkit-controlapi-buildid", "m191eq2wefxot8s2l7da6bkmt"),
                (
                    "traceparent",
                    "00-3c366d5bb929b7a1e1a0251df958845b-f69bc3cd3e64dd99-01",
                ),
            ],
        ),
    ];
    const RESPONSES: &[(&str, &[(&str, &str)])] = &[
        (
            "885f8b1d75d0620d263d4c4d656440854d833505b388c565645b72469b517e89c565645b415081cc5f7e91c565645b72469b50b5f2a466a10b5d355f",
            &[
                (":status", "200"),
                ("content-type", "application/grpc"),
                ("trailer", "Grpc-Status"),
                ("trailer", "Grpc-Message"),
                ("trailer", "Grpc-Status-Details-Bin"),
            ],
        ),
        ("40889acac8b21234da8f0130", &[("grpc-status", "0")]),
        (
            "8840938ed351275325625b6585a92b24d495091d35ff961004e2c112c067785fb8cb971a797700d36d3c165cfdc3c2c1c0",
            &[
                (":status", "200"),
                (
                    "buildkit-current-timestamp",
                    "2026-12-03T19:36:48.604548136Z",
                ),
                ("content-type", "application/grpc"),
                ("trailer", "Grpc-Status"),
                ("trailer", "Grpc-Message"),
                ("trailer", "Grpc-Status-Details-Bin"),
            ],
        ),
        (
            "88c3c2c1c0",
            &[
                (":status", "200"),
                ("content-type", "application/grpc"),
                ("trailer", "Grpc-Status"),
                ("trailer", "Grpc-Message"),
                ("trailer", "Grpc-Status-Details-Bin"),
            ],
        ),
        ("bf", &[("grpc-status", "0")]),
    ];

    #[test]
    fn real_header_blocks_decode_to_what_was_sent() {
        // One decoder a direction, as on a connection: later blocks
        // refer to what earlier ones put in the table.
        for blocks in [REQUESTS, RESPONSES] {
            let mut d = Decoder::default();
            for (hex, want) in blocks {
                let got = d.decode(&unhex(hex)).unwrap();
                let got: Vec<(&str, &str)> =
                    got.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
                assert_eq!(&got, want);
            }
        }
    }

    #[test]
    fn what_is_encoded_decodes() {
        let long = "x".repeat(300);
        let headers = [
            (":status", "200"),
            ("grpc-message", "a b/c"),
            ("long", long.as_str()),
        ];
        let got = Decoder::default().decode(&encode(&headers)).unwrap();
        let got: Vec<(&str, &str)> = got.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
        assert_eq!(got, headers);
    }

    #[test]
    fn a_broken_block_is_an_error_and_not_a_panic() {
        for hex in [
            "ff",
            "40",
            "0005",
            "00016100ff",
            "be",
            "8",
            "3fffffffffffff",
        ] {
            let bytes = unhex(&format!(
                "{hex}{}",
                if hex.len() % 2 == 1 { "0" } else { "" }
            ));
            let _ = Decoder::default().decode(&bytes);
        }
        assert!(Decoder::default().decode(&unhex("ff")).is_err());
        assert!(Decoder::default().decode(&unhex("be")).is_err());
        // "0" is five zero bits; what fills the byte must be ones.
        assert_eq!(huffman(&[0x07]).unwrap(), b"0");
        assert!(huffman(&[0x00]).is_err());
    }

    #[test]
    fn a_call_goes_there_and_back_through_real_sockets() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let _ = serve(&s, |headers, mut stream| {
                let path = headers
                    .iter()
                    .find(|(n, _)| n == ":path")
                    .unwrap()
                    .1
                    .clone();
                stream.respond().unwrap();
                // Echo every message back with the path in front, twice
                // over for the large one, so both windows are crossed.
                while let Some(m) = stream.recv_message().unwrap() {
                    let mut out = path.clone().into_bytes();
                    out.extend_from_slice(&m);
                    stream.send_message(&out).unwrap();
                }
                stream.finish(0, "").unwrap();
            });
        });
        let s = TcpStream::connect(addr).unwrap();
        let client = Client::start(&s).unwrap();
        let mut call = client.call("/echo", &[("x-extra", "yes")]).unwrap();
        // Larger than a frame and larger than a window.
        let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        call.send_message(b"hello").unwrap();
        call.send_message(&big).unwrap();
        call.close_send().unwrap();
        assert_eq!(call.recv_message().unwrap().unwrap(), b"/echohello");
        let back = call.recv_message().unwrap().unwrap();
        assert_eq!(&back[..5], b"/echo");
        assert_eq!(&back[5..], &big[..]);
        assert_eq!(call.recv_message().unwrap(), None);
        assert_eq!(call.status(), Some((0, String::new())));
        // A second call on the same connection.
        let mut again = client.call("/two", &[]).unwrap();
        again.send_message(b"").unwrap();
        again.close_send().unwrap();
        assert_eq!(again.recv_message().unwrap().unwrap(), b"/two");
    }
}
