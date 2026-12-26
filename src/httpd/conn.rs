use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::listener::{throttle_sends, wait_writable};
use super::workers::Lane;
use crate::sync::Mutex;

pub(crate) const SEND_BLOCK: usize = 64 << 10;
pub(crate) const CHECK_AT: usize = 16 << 10;

pub(crate) struct ConnInner {
    pub(crate) stream: TcpStream,
    read_deadline: Mutex<Option<Instant>>,
    write_deadline: Mutex<Option<Instant>>,
    closed: AtomicBool,
    nonblocking: AtomicBool,
    given: AtomicUsize,
    whole: AtomicBool,
    lane: AtomicU8,
    remote: SocketAddr,
    local: SocketAddr,
}

impl ConnInner {
    pub(crate) fn new(stream: TcpStream, remote: SocketAddr, local: SocketAddr) -> ConnInner {
        ConnInner {
            stream,
            read_deadline: Mutex::new(None),
            write_deadline: Mutex::new(None),
            closed: AtomicBool::new(false),
            nonblocking: AtomicBool::new(false),
            given: AtomicUsize::new(0),
            whole: AtomicBool::new(false),
            lane: AtomicU8::new(Lane::Plain as u8),
            remote,
            local,
        }
    }

    pub(crate) fn lane(&self) -> Lane {
        match self.lane.load(Ordering::Relaxed) {
            n if n == Lane::Write as u8 => Lane::Write,
            n if n == Lane::LongWrite as u8 => Lane::LongWrite,
            _ => Lane::Plain,
        }
    }

    pub(crate) fn set_lane(&self, lane: Lane) {
        self.lane.store(lane as u8, Ordering::Relaxed);
    }

    pub(crate) fn fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    pub(crate) fn set_read_deadline(&self, d: Option<Instant>) {
        *self.read_deadline.lock() = d;
    }

    pub(crate) fn read_deadline(&self) -> Option<Instant> {
        *self.read_deadline.lock()
    }

    pub(crate) fn set_write_deadline(&self, d: Option<Instant>) {
        *self.write_deadline.lock() = d;
    }

    pub(crate) fn write_deadline_passed(&self) -> bool {
        self.write_deadline
            .lock()
            .is_some_and(|d| d <= Instant::now())
    }

    pub(crate) fn receive_available(&self, dst: &mut Vec<u8>, max: usize) -> io::Result<usize> {
        dst.reserve(max);
        loop {
            let n = unsafe {
                libc::recv(
                    self.fd(),
                    dst.spare_capacity_mut().as_mut_ptr().cast::<libc::c_void>(),
                    max,
                    libc::MSG_DONTWAIT,
                )
            };
            if n >= 0 {
                let n = n as usize;
                unsafe {
                    dst.set_len(dst.len() + n);
                }
                return Ok(n);
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }

    pub(crate) fn close(&self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            let _ = self.stream.shutdown(Shutdown::Both);
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub(crate) fn remote(&self) -> SocketAddr {
        self.remote
    }

    pub(crate) fn local(&self) -> SocketAddr {
        self.local
    }

    fn remaining(deadline: Option<Instant>) -> Result<Option<Duration>, io::Error> {
        match deadline {
            None => Ok(None),
            Some(d) => {
                let now = Instant::now();
                if d <= now {
                    return Err(timeout_error());
                }
                let left = d - now;
                if left < Duration::from_micros(1) {
                    return Err(timeout_error());
                }
                Ok(Some(left))
            }
        }
    }

    pub(crate) fn blocking(&self) -> io::Result<()> {
        if self.nonblocking.load(Ordering::SeqCst) {
            self.stream.set_nonblocking(false)?;
            self.nonblocking.store(false, Ordering::SeqCst);
        }
        Ok(())
    }

    fn room(&self, wait: Option<Duration>) -> io::Result<Option<usize>> {
        if self.whole.load(Ordering::SeqCst) {
            return Ok(Some(usize::MAX));
        }
        let given = self.given.load(Ordering::SeqCst);
        if given < SEND_BLOCK {
            return Ok(Some(SEND_BLOCK - given));
        }
        if !wait_writable(self.fd(), wait)? {
            return Ok(None);
        }
        self.given.store(0, Ordering::SeqCst);
        Ok(Some(SEND_BLOCK))
    }

    pub(crate) fn send_whole(&self, whole: bool) {
        if self.whole.load(Ordering::SeqCst) != whole && throttle_sends(self.fd(), !whole).is_ok() {
            self.whole.store(whole, Ordering::SeqCst);
        }
    }

    pub(crate) fn caught_up(&self) -> bool {
        self.send_whole(false);
        if self.given.load(Ordering::SeqCst) < CHECK_AT {
            return true;
        }
        let ready = wait_writable(self.fd(), Some(Duration::ZERO)).unwrap_or(true);
        if ready {
            self.given.store(0, Ordering::SeqCst);
        }
        ready
    }

    pub(crate) fn send_available(&self, p: &[u8]) -> io::Result<usize> {
        if !self.nonblocking.load(Ordering::SeqCst) {
            self.stream.set_nonblocking(true)?;
            self.nonblocking.store(true, Ordering::SeqCst);
        }
        let Some(room) = self.room(Some(Duration::ZERO))? else {
            return Err(io::Error::from(io::ErrorKind::WouldBlock));
        };
        let p = &p[..p.len().min(room)];
        loop {
            match (&self.stream).write(p) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                r => {
                    if let Ok(n) = r {
                        self.given.fetch_add(n, Ordering::SeqCst);
                    }
                    return r;
                }
            }
        }
    }

    pub(crate) fn send_now(&self, mut p: &[u8]) -> io::Result<usize> {
        let len = p.len();
        while !p.is_empty() {
            match self.send_available(p) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                Ok(n) => p = &p[n..],
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        Ok(len - p.len())
    }

    pub(crate) fn read_with_deadline(&self, p: &mut [u8]) -> io::Result<usize> {
        self.blocking()?;
        let deadline = *self.read_deadline.lock();
        let left = ConnInner::remaining(deadline)?;
        self.stream.set_read_timeout(left)?;
        loop {
            match (&self.stream).read(p) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Err(timeout_error());
                }
                r => return r,
            }
        }
    }

    pub(crate) fn write_with_deadline(&self, p: &[u8]) -> io::Result<usize> {
        self.blocking()?;
        let deadline = *self.write_deadline.lock();
        let Some(room) = self.room(ConnInner::remaining(deadline)?)? else {
            return Err(timeout_error());
        };
        let p = &p[..p.len().min(room)];
        let left = ConnInner::remaining(deadline)?;
        self.stream.set_write_timeout(left)?;
        loop {
            match (&self.stream).write(p) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Err(timeout_error());
                }
                r => {
                    if let Ok(n) = r {
                        self.given.fetch_add(n, Ordering::SeqCst);
                    }
                    return r;
                }
            }
        }
    }

    pub(crate) fn write_all_with_deadline(&self, mut p: &[u8]) -> io::Result<()> {
        while !p.is_empty() {
            match self.write_with_deadline(p) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                Ok(n) => p = &p[n..],
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

pub(crate) fn timeout_error() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "i/o timeout")
}

#[derive(Clone)]
pub struct ConnHandle {
    pub(crate) inner: Arc<ConnInner>,
}

impl std::fmt::Debug for ConnHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnHandle")
            .field("remote", &self.inner.remote)
            .field("local", &self.inner.local)
            .finish()
    }
}

impl ConnHandle {
    pub fn set_write_deadline(&self, deadline: Instant) {
        self.inner.set_write_deadline(Some(deadline));
    }

    pub fn set_read_deadline(&self, deadline: Instant) {
        self.inner.set_read_deadline(Some(deadline));
    }

    pub fn clear_deadlines(&self) {
        self.inner.set_read_deadline(None);
        self.inner.set_write_deadline(None);
    }

    pub fn close(&self) {
        self.inner.close();
    }

    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    pub fn raw_fd(&self) -> RawFd {
        self.inner.fd()
    }

    pub fn remote_addr(&self) -> SocketAddr {
        self.inner.remote()
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.inner.local()
    }
}

pub(crate) enum ReadEnd {
    Eof,
    Failed(io::Error),
}

pub(crate) struct PrefixReader {
    prefix: Vec<u8>,
    pos: usize,
    end: Option<ReadEnd>,
    inner: Arc<ConnInner>,
    most: usize,
}

impl PrefixReader {
    pub(crate) fn new(
        prefix: Vec<u8>,
        end: Option<ReadEnd>,
        inner: Arc<ConnInner>,
    ) -> PrefixReader {
        PrefixReader {
            prefix,
            pos: 0,
            end,
            inner,
            most: usize::MAX,
        }
    }

    pub(crate) fn limit_reads(&mut self, most: usize) {
        self.most = most;
    }

    pub(crate) fn take_rest(&mut self) -> (Vec<u8>, Option<ReadEnd>) {
        let rest = self.prefix.split_off(self.pos.min(self.prefix.len()));
        self.prefix.clear();
        self.pos = 0;
        (rest, self.end.take())
    }
}

impl Read for PrefixReader {
    fn read(&mut self, p: &mut [u8]) -> io::Result<usize> {
        if self.pos < self.prefix.len() {
            let n = p.len().min(self.prefix.len() - self.pos);
            p[..n].copy_from_slice(&self.prefix[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        match self.end.take() {
            Some(ReadEnd::Eof) => {
                self.end = Some(ReadEnd::Eof);
                Ok(0)
            }
            Some(ReadEnd::Failed(e)) => Err(e),
            None => {
                let n = p.len().min(self.most);
                self.inner.read_with_deadline(&mut p[..n])
            }
        }
    }
}

pub(crate) struct ConnWriter {
    inner: Arc<ConnInner>,
    buf: Vec<u8>,
    cap: usize,
    rolling: Option<Duration>,
}

impl ConnWriter {
    pub(crate) fn new(inner: Arc<ConnInner>, cap: usize) -> ConnWriter {
        ConnWriter {
            inner,
            buf: Vec::new(),
            cap: cap.max(512),
            rolling: None,
        }
    }

    pub(crate) fn rolling(mut self, timeout: Duration) -> ConnWriter {
        if !timeout.is_zero() {
            self.rolling = Some(timeout);
        }
        self
    }

    fn send(&self, p: &[u8]) -> io::Result<()> {
        if let Some(timeout) = self.rolling {
            self.inner
                .set_write_deadline(Some(Instant::now() + timeout));
        }
        self.inner.write_all_with_deadline(p)
    }
}

impl Write for ConnWriter {
    fn write(&mut self, p: &[u8]) -> io::Result<usize> {
        if self.buf.len() + p.len() > self.cap {
            self.flush()?;
        }
        if p.len() >= self.cap {
            self.send(p)?;
        } else {
            self.buf.extend_from_slice(p);
        }
        Ok(p.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let res = self.send(&self.buf);
        self.buf.clear();
        res
    }
}

#[derive(Default)]
pub(crate) struct Unsent {
    pub(crate) bytes: Vec<u8>,
    pub(crate) fixed: &'static [u8],
}

impl Unsent {
    pub(crate) fn send_now(&mut self, conn: &ConnInner) -> io::Result<()> {
        let n = conn.send_now(&self.bytes)?;
        self.bytes.drain(..n);
        if self.bytes.is_empty() {
            let n = conn.send_now(self.fixed)?;
            self.fixed = self.fixed.get(n..).unwrap_or_default();
        }
        Ok(())
    }

    fn after(sent: usize, bytes: &[u8], fixed: &'static [u8]) -> Unsent {
        Unsent {
            bytes: bytes.get(sent..).unwrap_or_default().to_vec(),
            fixed: fixed
                .get(sent.saturating_sub(bytes.len())..)
                .unwrap_or_default(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.bytes.is_empty() && self.fixed.is_empty()
    }
}

pub(crate) struct TryWriter<'a> {
    inner: &'a ConnInner,
    buf: Vec<u8>,
    cap: usize,
    pending: Vec<u8>,
}

impl<'a> TryWriter<'a> {
    pub(crate) fn new(inner: &'a ConnInner, cap: usize) -> TryWriter<'a> {
        TryWriter {
            inner,
            buf: Vec::new(),
            cap: cap.max(512),
            pending: Vec::new(),
        }
    }

    fn send(&self, p: &[u8]) -> io::Result<usize> {
        let mut sent = 0;
        while let Some(rest) = p.get(sent..).filter(|rest| !rest.is_empty()) {
            match self.inner.send_available(rest) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                Ok(n) => sent += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        Ok(sent)
    }

    fn push(&mut self, p: &[u8]) -> io::Result<()> {
        let sent = if self.pending.is_empty() {
            self.send(p)?
        } else {
            0
        };
        self.pending
            .extend_from_slice(p.get(sent..).unwrap_or_default());
        Ok(())
    }

    pub(crate) fn finish(&mut self, fixed: &'static [u8]) -> io::Result<Unsent> {
        if self.buf.len() + fixed.len() > self.cap || !self.pending.is_empty() {
            self.flush()?;
        }
        if !self.pending.is_empty() {
            return Ok(Unsent {
                bytes: std::mem::take(&mut self.pending),
                fixed,
            });
        }
        let head = self.buf.len();
        let sent = if head == 0 {
            self.send(fixed)?
        } else {
            self.buf.extend_from_slice(fixed);
            self.send(&self.buf)?
        };
        self.buf.truncate(head);
        Ok(Unsent::after(sent, &self.buf, fixed))
    }
}

impl Write for TryWriter<'_> {
    fn write(&mut self, p: &[u8]) -> io::Result<usize> {
        if self.buf.len() + p.len() > self.cap {
            self.flush()?;
        }
        if p.len() >= self.cap {
            self.push(p)?;
        } else {
            self.buf.extend_from_slice(p);
        }
        Ok(p.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let buf = std::mem::take(&mut self.buf);
        let res = self.push(&buf);
        self.buf = buf;
        self.buf.clear();
        res
    }
}

pub struct HijackConn {
    inner: Arc<ConnInner>,
    buffered: Vec<u8>,
    pos: usize,
}

impl HijackConn {
    pub(crate) fn new(inner: Arc<ConnInner>, buffered: Vec<u8>) -> HijackConn {
        HijackConn {
            inner,
            buffered,
            pos: 0,
        }
    }

    pub fn handle(&self) -> ConnHandle {
        ConnHandle {
            inner: self.inner.clone(),
        }
    }

    pub fn set_read_deadline(&self, deadline: Option<Instant>) {
        self.inner.set_read_deadline(deadline);
    }

    pub fn set_write_deadline(&self, deadline: Option<Instant>) {
        self.inner.set_write_deadline(deadline);
    }

    pub fn set_deadline(&self, deadline: Option<Instant>) {
        self.inner.set_read_deadline(deadline);
        self.inner.set_write_deadline(deadline);
    }

    pub fn remote_addr(&self) -> SocketAddr {
        self.inner.remote()
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.inner.local()
    }

    pub fn raw_fd(&self) -> RawFd {
        self.inner.fd()
    }
}

impl Read for HijackConn {
    fn read(&mut self, p: &mut [u8]) -> io::Result<usize> {
        if self.pos < self.buffered.len() {
            let n = p.len().min(self.buffered.len() - self.pos);
            p[..n].copy_from_slice(&self.buffered[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        self.inner.read_with_deadline(p)
    }
}

impl Write for HijackConn {
    fn write(&mut self, p: &[u8]) -> io::Result<usize> {
        self.inner.write_with_deadline(p)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn test_a_connection_takes_one_block_each_time_it_is_ready() {
        let ln = TcpListener::bind("127.0.0.1:0").expect("bind");
        let _peer = TcpStream::connect(ln.local_addr().expect("local addr")).expect("connect");
        let (stream, remote) = ln.accept().expect("accept");
        let local = stream.local_addr().expect("local addr");
        let conn = ConnInner::new(stream, remote, local);
        let sent = conn.send_available(&vec![b'x'; 1 << 20]).expect("send");
        assert!(sent <= SEND_BLOCK, "{sent}");
    }

    fn full() -> (ConnInner, TcpStream, usize) {
        full_with(false)
    }

    fn full_with(throttled: bool) -> (ConnInner, TcpStream, usize) {
        let ln = TcpListener::bind("127.0.0.1:0").expect("bind");
        let peer = TcpStream::connect(ln.local_addr().expect("local addr")).expect("connect");
        let (stream, remote) = ln.accept().expect("accept");
        let local = stream.local_addr().expect("local addr");
        let conn = ConnInner::new(stream, remote, local);
        if throttled {
            let _ = throttle_sends(conn.fd(), true);
        }
        let mut filler = 0;
        loop {
            let before = filler;
            while let Ok(n) = conn.send_available(&[b'x'; 1 << 10]) {
                filler += n;
            }
            if filler == before {
                return (conn, peer, filler);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn test_an_answer_sent_whole_lifts_the_limits_until_it_is_over() {
        let (conn, _peer, _) = full_with(true);
        let conn = Arc::new(conn);
        let writable = || wait_writable(conn.fd(), Some(Duration::ZERO)).expect("poll");
        assert!(!writable());

        conn.send_whole(true);
        assert!(writable());
        let sent = conn.send_now(&vec![b'x'; 4 << 20]).expect("send");
        assert!(sent > 0);

        assert!(!conn.caught_up());
        assert!(!writable());
        let sent = conn.send_available(&vec![b'x'; 1 << 20]);
        assert!(sent.map_or(true, |n| n <= SEND_BLOCK));
    }

    #[test]
    fn test_what_is_written_after_a_wait_keeps_its_place() {
        let (conn, mut peer, filler) = full();
        let mut w = TryWriter::new(&conn, 512);
        w.write_all(&[b'a'; 4 << 20]).expect("write");
        let mut read = vec![0; filler];
        peer.read_exact(&mut read).expect("what was sent");
        std::thread::sleep(Duration::from_millis(50));
        w.write_all(&[b'b'; 600]).expect("write");
        w.write_all(b"c").expect("write");

        let left = w.finish(b"body").expect("finish");
        assert!(left.bytes.len() > 601);
        let (first, rest) = left.bytes.split_at(left.bytes.len() - 601);
        assert!(first.iter().all(|&b| b == b'a'));
        assert_eq!(rest, [&[b'b'; 600][..], b"c"].concat());
        assert_eq!(left.fixed, b"body");
    }

    #[test]
    fn test_a_static_body_larger_than_the_buffer_never_enters_it() {
        static BODY: [u8; 1 << 20] = [b's'; 1 << 20];
        let (conn, mut peer, _) = full();
        let reader = std::thread::spawn(move || {
            let mut all = Vec::new();
            peer.read_to_end(&mut all).expect("read");
        });
        let mut w = TryWriter::new(&conn, 512);
        w.write_all(b"head").expect("write");
        w.finish(&BODY).expect("finish");
        assert!(w.buf.capacity() <= 512, "{}", w.buf.capacity());
        conn.close();
        reader.join().expect("the reader");
    }

    #[test]
    fn test_what_is_left_to_send_starts_where_the_socket_stopped() {
        for (sent, bytes, fixed) in [
            (0, "head", "body"),
            (3, "d", "body"),
            (4, "", "body"),
            (5, "", "ody"),
            (8, "", ""),
        ] {
            let left = Unsent::after(sent, b"head", b"body");
            assert_eq!(left.bytes, bytes.as_bytes(), "{sent}");
            assert_eq!(left.fixed, fixed.as_bytes(), "{sent}");
            assert_eq!(left.is_empty(), sent == 8, "{sent}");
        }
    }
}
