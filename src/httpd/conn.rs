use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::sync::Mutex;

pub(crate) struct ConnInner {
    pub(crate) stream: TcpStream,
    read_deadline: Mutex<Option<Instant>>,
    write_deadline: Mutex<Option<Instant>>,
    closed: AtomicBool,
    nonblocking: AtomicBool,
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
            remote,
            local,
        }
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

    pub(crate) fn send_available(&self, p: &[u8]) -> io::Result<usize> {
        if !self.nonblocking.load(Ordering::SeqCst) {
            self.stream.set_nonblocking(true)?;
            self.nonblocking.store(true, Ordering::SeqCst);
        }
        loop {
            match (&self.stream).write(p) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                r => return r,
            }
        }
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
                r => return r,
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

    fn push(&mut self, p: &[u8]) -> io::Result<()> {
        if !self.pending.is_empty() {
            self.pending.extend_from_slice(p);
            return Ok(());
        }
        let mut rest = p;
        while !rest.is_empty() {
            match self.inner.send_available(rest) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                Ok(n) => rest = rest.get(n..).unwrap_or_default(),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.pending.extend_from_slice(rest);
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    pub(crate) fn into_pending(mut self) -> io::Result<Vec<u8>> {
        self.flush()?;
        Ok(std::mem::take(&mut self.pending))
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
