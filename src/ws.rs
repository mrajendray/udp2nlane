//! A small RFC 6455 WebSocket layer for the ws/wss lane transports: HTTP/1.1 Upgrade (client and server side), then a byte stream carried in binary messages.
//! Written by hand for CPU and size; correct enough for real proxies: Sec-WebSocket-Key/Accept, client masking (one random key per message, XOR in 8-byte words),
//! fragmentation and continuation on receive, ping answered with pong, close ends the stream.
//! The lane reader/writer see plain AsyncRead/AsyncWrite: every write becomes ONE binary message (the writer already batches up to ~14 KB), the reader gets the
//! concatenated payload of the incoming data messages.
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use sha1::{Digest, Sha1};
use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

pub const PATH: &str = "/u2n";
const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

fn accept_key(key: &str) -> String {
    let mut h = Sha1::new();
    h.update(key.as_bytes());
    h.update(GUID.as_bytes());
    B64.encode(h.finalize())
}

/// read up to the blank line that ends an HTTP header block (bounded)
async fn read_head<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<String> {
    let mut v = Vec::with_capacity(512);
    let mut b = [0u8; 1];
    while v.len() < 8192 {
        r.read_exact(&mut b).await?;
        v.push(b[0]);
        if v.ends_with(b"\r\n\r\n") {
            return Ok(String::from_utf8_lossy(&v).into_owned());
        }
    }
    Err(io::Error::other("http header too long"))
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        if k.trim().eq_ignore_ascii_case(name) {
            Some(v.trim())
        } else {
            None
        }
    })
}

/// client side: send the Upgrade request and check the 101 answer
/// returns the bytes this end wrote
pub async fn client_upgrade<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
    host: &str,
    path: &str,
) -> io::Result<u64> {
    let mut k = [0u8; 16];
    getrandom::getrandom(&mut k).unwrap();
    let key = B64.encode(k);
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: Mozilla/5.0\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: udp2nlane.u2n4\r\n\r\n");
    s.write_all(req.as_bytes()).await?;
    let head = read_head(s).await?;
    let status = head.lines().next().unwrap_or("");
    if !status.contains(" 101") {
        return Err(io::Error::other(format!("upgrade refused: {status}")));
    }
    if header(&head, "Sec-WebSocket-Accept") != Some(accept_key(&key).as_str()) {
        return Err(io::Error::other("bad Sec-WebSocket-Accept"));
    }
    Ok(req.len() as u64)
}

/// server side: read the request; answer 101 for a proper upgrade of `path`, a plain 404 for anything else. Some(bytes written) = upgraded.
pub async fn server_upgrade<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
    path: &str,
) -> io::Result<Option<u64>> {
    let head = read_head(s).await?;
    let first = head.lines().next().unwrap_or("");
    let mut it = first.split_whitespace();
    let (method, target) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
    let up = header(&head, "Upgrade")
        .map(|v| v.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);
    let conn = header(&head, "Connection")
        .map(|v| v.to_ascii_lowercase().contains("upgrade"))
        .unwrap_or(false);
    let ver = header(&head, "Sec-WebSocket-Version") == Some("13");
    match (
        method == "GET" && target.split('?').next() == Some(path) && up && conn && ver,
        header(&head, "Sec-WebSocket-Key"),
    ) {
        (true, Some(key)) => {
            let proto = header(&head, "Sec-WebSocket-Protocol")
                .filter(|p| p.split(',').any(|x| x.trim() == "udp2nlane.u2n4"))
                .map(|_| "Sec-WebSocket-Protocol: udp2nlane.u2n4\r\n")
                .unwrap_or("");
            let resp = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n{proto}\r\n", accept_key(key));
            s.write_all(resp.as_bytes()).await?;
            Ok(Some(resp.len() as u64))
        }
        _ => {
            s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: 10\r\nConnection: close\r\n\r\nNot Found\n").await?;
            Ok(None)
        }
    }
}

/// control frames the reader wants sent (pongs); the writer drains it with its next message
pub type Ctl = Arc<Mutex<VecDeque<(u8, Vec<u8>)>>>;

pub fn new_ctl() -> Ctl {
    Arc::new(Mutex::new(VecDeque::new()))
}

// ------------------------------------------------------------------ receive side
#[derive(PartialEq)]
enum St {
    Header,
    Data,
    Control,
}

pub struct WsRead<R> {
    r: R,
    rb: Vec<u8>,
    pos: usize,
    end: usize,
    st: St,
    left: u64,
    mask: [u8; 4],
    masked: bool,
    moff: usize,
    op: u8,
    ctl_buf: Vec<u8>,
    ctl: Ctl,
    closed: bool,
}

impl<R: AsyncRead + Unpin> WsRead<R> {
    pub fn new(r: R, ctl: Ctl) -> Self {
        WsRead {
            r,
            rb: vec![0u8; 64 << 10],
            pos: 0,
            end: 0,
            st: St::Header,
            left: 0,
            mask: [0; 4],
            masked: false,
            moff: 0,
            op: 0,
            ctl_buf: Vec::new(),
            ctl,
            closed: false,
        }
    }

    /// parse a frame header from rb[pos..end] if it is all there
    fn parse_header(&mut self) -> bool {
        let a = &self.rb[self.pos..self.end];
        if a.len() < 2 {
            return false;
        }
        let (b0, b1) = (a[0], a[1]);
        let l7 = (b1 & 0x7f) as usize;
        let ext = if l7 == 126 {
            2
        } else if l7 == 127 {
            8
        } else {
            0
        };
        let masked = b1 & 0x80 != 0;
        let total = 2 + ext + if masked { 4 } else { 0 };
        if a.len() < total {
            return false;
        }
        let len = match l7 {
            126 => u16::from_be_bytes([a[2], a[3]]) as u64,
            127 => u64::from_be_bytes(a[2..10].try_into().unwrap()),
            n => n as u64,
        };
        if masked {
            self.mask.copy_from_slice(&a[2 + ext..2 + ext + 4]);
        }
        self.masked = masked;
        self.moff = 0;
        self.op = b0 & 0x0f;
        self.left = len;
        self.pos += total;
        self.st = if self.op >= 8 { St::Control } else { St::Data };
        self.ctl_buf.clear();
        true
    }
}

fn unmask(buf: &mut [u8], mask: &[u8; 4], off: usize) {
    // 8-byte words once the key is aligned to the start of the word
    let mut i = 0;
    while i < buf.len() && !(off + i).is_multiple_of(4) {
        buf[i] ^= mask[(off + i) % 4];
        i += 1;
    }
    let k = u32::from_ne_bytes(*mask) as u64;
    let key8 = k | (k << 32);
    let total = buf.len();
    #[allow(clippy::chunks_exact_to_as_chunks)]
    let mut chunks = buf[i..].chunks_exact_mut(8);
    for c in &mut chunks {
        let v = u64::from_ne_bytes(c.try_into().unwrap()) ^ key8;
        c.copy_from_slice(&v.to_ne_bytes());
    }
    let rem = chunks.into_remainder();
    let base = off + total - rem.len();
    for (j, b) in rem.iter_mut().enumerate() {
        *b ^= mask[(base + j) % 4];
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for WsRead<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let me = &mut *self;
        loop {
            if me.closed {
                return Poll::Ready(Ok(())); // EOF
            }
            // refill the receive buffer when it is empty (a data payload larger than the caller's room is read straight into it below)
            if me.pos == me.end
                && !(me.st == St::Data
                    && me.left as usize >= out.remaining()
                    && out.remaining() > 0)
            {
                me.pos = 0;
                me.end = 0;
                let mut rbuf = ReadBuf::new(&mut me.rb);
                match Pin::new(&mut me.r).poll_read(cx, &mut rbuf) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Ready(Ok(())) => {
                        let n = rbuf.filled().len();
                        if n == 0 {
                            return Poll::Ready(Ok(())); // the peer closed
                        }
                        me.end = n;
                    }
                }
            }
            match me.st {
                St::Header => {
                    if !me.parse_header() {
                        if me.pos > 0 {
                            me.rb.copy_within(me.pos..me.end, 0);
                            me.end -= me.pos;
                            me.pos = 0;
                        }
                        // header split across reads: read more behind what is there
                        let mut rbuf = ReadBuf::new(&mut me.rb[me.end..]);
                        match Pin::new(&mut me.r).poll_read(cx, &mut rbuf) {
                            Poll::Pending => return Poll::Pending,
                            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                            Poll::Ready(Ok(())) => {
                                let n = rbuf.filled().len();
                                if n == 0 {
                                    return Poll::Ready(Ok(()));
                                }
                                me.end += n;
                            }
                        }
                        continue;
                    }
                    if me.left == 0 {
                        me.st = St::Header;
                        if me.op == 8 {
                            me.closed = true;
                        } else if me.op == 9 {
                            me.ctl.lock().unwrap().push_back((0xA, Vec::new()));
                            // ping with no payload: empty pong
                        }
                    }
                }
                St::Data => {
                    if me.left == 0 {
                        me.st = St::Header;
                        continue;
                    }
                    let want = (me.left as usize).min(out.remaining());
                    if want == 0 {
                        return Poll::Ready(Ok(()));
                    }
                    if me.pos < me.end {
                        let n = want.min(me.end - me.pos);
                        let start = out.filled().len();
                        out.put_slice(&me.rb[me.pos..me.pos + n]);
                        if me.masked {
                            unmask(&mut out.filled_mut()[start..], &me.mask, me.moff);
                        }
                        me.pos += n;
                        me.left -= n as u64;
                        me.moff += n;
                        return Poll::Ready(Ok(()));
                    }
                    // straight into the caller's buffer
                    let got = {
                        let dst = out.initialize_unfilled_to(want);
                        let mut tmp = ReadBuf::new(dst);
                        match Pin::new(&mut me.r).poll_read(cx, &mut tmp) {
                            Poll::Pending => return Poll::Pending,
                            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                            Poll::Ready(Ok(())) => tmp.filled().len(),
                        }
                    };
                    if got == 0 {
                        return Poll::Ready(Ok(()));
                    }
                    let start = out.filled().len();
                    out.advance(got);
                    if me.masked {
                        unmask(&mut out.filled_mut()[start..], &me.mask, me.moff);
                    }
                    me.left -= got as u64;
                    me.moff += got;
                    return Poll::Ready(Ok(()));
                }
                St::Control => {
                    let n = (me.left as usize).min(me.end - me.pos);
                    let from = me.ctl_buf.len();
                    me.ctl_buf.extend_from_slice(&me.rb[me.pos..me.pos + n]);
                    if me.masked {
                        let (m, off) = (me.mask, me.moff);
                        unmask(&mut me.ctl_buf[from..], &m, off);
                    }
                    me.pos += n;
                    me.left -= n as u64;
                    me.moff += n;
                    if me.left == 0 {
                        me.st = St::Header;
                        match me.op {
                            8 => me.closed = true,
                            9 => me
                                .ctl
                                .lock()
                                .unwrap()
                                .push_back((0xA, std::mem::take(&mut me.ctl_buf))),
                            _ => {}
                        }
                    }
                }
            }
        }
    }
}

// ------------------------------------------------------------------ send side
pub struct WsWrite<W> {
    w: W,
    client: bool,
    out: Vec<u8>,
    sent: usize,
    ctl: Ctl,
    queued: bool,
    pub wire: Arc<AtomicU64>, // bytes queued for the socket so far (message headers and control frames included)
}

impl<W: AsyncWrite + Unpin> WsWrite<W> {
    pub fn new(w: W, client: bool, ctl: Ctl) -> Self {
        WsWrite {
            w,
            client,
            out: Vec::with_capacity(16 << 10),
            sent: 0,
            ctl,
            queued: false,
            wire: Arc::new(AtomicU64::new(0)),
        }
    }

    fn frame(&mut self, op: u8, payload: &[u8]) {
        let n = payload.len();
        self.out.push(0x80 | op);
        let m = if self.client { 0x80 } else { 0 };
        if n < 126 {
            self.out.push(m | n as u8);
        } else if n < 65536 {
            self.out.push(m | 126);
            self.out.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            self.out.push(m | 127);
            self.out.extend_from_slice(&(n as u64).to_be_bytes());
        }
        if self.client {
            let mut k = [0u8; 4];
            getrandom::getrandom(&mut k).unwrap(); // a fresh key per message
            self.out.extend_from_slice(&k);
            let at = self.out.len();
            self.out.extend_from_slice(payload);
            unmask(&mut self.out[at..], &k, 0);
        } else {
            self.out.extend_from_slice(payload);
        }
    }

    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.sent < self.out.len() {
            match Pin::new(&mut self.w).poll_write(cx, &self.out[self.sent..]) {
                Poll::Ready(Ok(0)) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                Poll::Ready(Ok(n)) => self.sent += n,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }
        self.out.clear();
        self.sent = 0;
        Poll::Ready(Ok(()))
    }

    fn queue_pongs(&mut self) {
        let q: Vec<(u8, Vec<u8>)> = self.ctl.lock().unwrap().drain(..).collect();
        for (op, p) in q {
            let before = self.out.len();
            self.frame(op, &p[..p.len().min(125)]);
            self.wire
                .fetch_add((self.out.len() - before) as u64, Relaxed);
        }
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for WsWrite<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let me = &mut *self;
        if !me.queued {
            me.queue_pongs(); // counts its own bytes
            let before = me.out.len();
            if !buf.is_empty() {
                me.frame(0x2, buf);
            }
            me.wire.fetch_add((me.out.len() - before) as u64, Relaxed);
            me.queued = true;
        }
        // Ready only when the whole message is in the socket: the lane counts it as sent then (this is also the back-pressure)
        match me.poll_drain(cx) {
            Poll::Ready(Ok(())) => {
                me.queued = false;
                Poll::Ready(Ok(buf.len()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => Poll::Pending,
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = &mut *self;
        if !me.queued {
            me.queue_pongs();
        }
        match me.poll_drain(cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut me.w).poll_flush(cx),
            other => other,
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = &mut *self;
        if me.out.is_empty() {
            me.frame(0x8, &[0x03, 0xe8]); // close, 1000
        }
        match me.poll_drain(cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut me.w).poll_shutdown(cx),
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[test]
    fn accept_key_matches_the_rfc_example() {
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn unmask_roundtrips_at_any_offset_and_length() {
        let mask = [0x12, 0x34, 0x56, 0x78];
        for off in 0..7 {
            for len in 0..40 {
                let orig: Vec<u8> = (0..len).map(|i| (i * 7 + 3) as u8).collect();
                let mut b = orig.clone();
                unmask(&mut b, &mask, off);
                let naive: Vec<u8> = orig
                    .iter()
                    .enumerate()
                    .map(|(i, x)| x ^ mask[(off + i) % 4])
                    .collect();
                assert_eq!(b, naive, "off {off} len {len}");
                unmask(&mut b, &mask, off);
                assert_eq!(b, orig);
            }
        }
    }

    #[tokio::test]
    async fn upgrade_and_stream_both_ways_with_masking_and_big_messages() {
        let (c, s) = duplex(1 << 20);
        let (mut c, mut s) = (c, s);
        let srv = tokio::spawn(async move {
            assert!(server_upgrade(&mut s, PATH).await.unwrap().is_some());
            let (r, w) = tokio::io::split(s);
            let ctl = new_ctl();
            let (mut r, mut w) = (WsRead::new(r, ctl.clone()), WsWrite::new(w, false, ctl));
            let mut got = vec![0u8; 200_000];
            r.read_exact(&mut got).await.unwrap();
            w.write_all(&got[..70_000]).await.unwrap(); // echo a part, in one 70 KB message (64-bit length path)
            w.write_all(b"tail").await.unwrap();
            w.flush().await.unwrap();
            got
        });
        client_upgrade(&mut c, "example.test", PATH).await.unwrap();
        let (r, w) = tokio::io::split(c);
        let ctl = new_ctl();
        let (mut r, mut w) = (WsRead::new(r, ctl.clone()), WsWrite::new(w, true, ctl));
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        for chunk in data.chunks(14_000) {
            w.write_all(chunk).await.unwrap(); // 14 KB messages like the lane writer
        }
        w.flush().await.unwrap();
        let mut back = vec![0u8; 70_004];
        r.read_exact(&mut back).await.unwrap();
        assert_eq!(&back[..70_000], &data[..70_000]);
        assert_eq!(&back[70_000..], b"tail");
        assert_eq!(srv.await.unwrap(), data);
    }

    #[tokio::test]
    async fn fragments_pings_and_close_are_handled() {
        // hand-built server frames: a fragmented binary message, a ping in the middle, a pong, then close
        let (mut a, b) = duplex(4096);
        let (r, _w) = tokio::io::split(b);
        let ctl = new_ctl();
        let mut r = WsRead::new(r, ctl.clone());
        // frame 1: binary, FIN=0, "hel"; ping "p1"; continuation FIN=1 "lo"; pong; close
        let mut wire = vec![0x02, 3];
        wire.extend_from_slice(b"hel");
        wire.extend_from_slice(&[0x89, 2, b'p', b'1']);
        wire.extend_from_slice(&[0x80, 2]);
        wire.extend_from_slice(b"lo");
        wire.extend_from_slice(&[0x8A, 0]);
        wire.extend_from_slice(&[0x88, 2, 0x03, 0xe8]);
        a.write_all(&wire).await.unwrap();
        let mut got = Vec::new();
        r.read_to_end(&mut got).await.unwrap();
        assert_eq!(
            got, b"hello",
            "fragments are concatenated, control frames never reach the stream"
        );
        assert_eq!(
            ctl.lock().unwrap().pop_front().unwrap(),
            (0xA, b"p1".to_vec()),
            "the ping is queued for a pong"
        );
    }

    #[tokio::test]
    async fn a_plain_http_request_gets_404_and_a_bad_accept_is_refused() {
        let (mut c, mut s) = duplex(4096);
        let srv = tokio::spawn(async move { server_upgrade(&mut s, PATH).await.unwrap() });
        c.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let mut resp = vec![0u8; 12];
        c.read_exact(&mut resp).await.unwrap();
        assert_eq!(&resp, b"HTTP/1.1 404");
        assert!(srv.await.unwrap().is_none());
        let (mut c, mut s) = duplex(4096);
        tokio::spawn(async move {
            let _ = read_head(&mut s).await;
            let _ = s.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: wrong\r\n\r\n").await;
        });
        assert!(client_upgrade(&mut c, "x", PATH).await.is_err());
    }
}
