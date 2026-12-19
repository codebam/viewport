// SPDX-License-Identifier: MIT
//
// The loopback HTTP/1.1 bridge server.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context as _, Result};

use crate::queue::Queue;

/// The largest request body this server will allocate for.
///
/// One megabyte, matching the compositor's own framing cap
/// (`crates/viewport/src/framing.rs`, `MAX_PENDING`): everything crossing
/// this bridge is a JSON line the compositor refuses past that size anyway,
/// so a larger body would not be a bigger message, only memory. The bound is
/// checked before anything is allocated, because a Content-Length header is a
/// number the client chose, and `vec![0u8; n]` used to believe it.
const MAX_BODY: usize = 1 << 20;

/// How many header lines one request may carry.
///
/// The loop that reads headers runs until it sees a blank line, so a client
/// that never sends one owns the thread and the heap for as long as it keeps
/// talking. A hundred lines is orders of magnitude past anything the page
/// sends; its largest request carries two headers.
const MAX_HEADER_LINES: usize = 100;

/// How many header bytes one request may carry, across all its lines.
///
/// Enforced with `Read::take`, so the bytes are never read past the bound
/// rather than read and then counted: a single header line claiming no
/// newline is otherwise a line that grows until it has one.
const MAX_HEADER_BYTES: usize = 64 * 1024;

/// How many bytes one request line may carry.
///
/// The same bound `MAX_HEADER_BYTES` puts on the headers, and for the same
/// reason: the line is read before the token is checked, so any local process
/// that can reach the loopback port could otherwise send a line with no newline
/// in it and grow this `String` without limit.
const MAX_REQUEST_LINE: usize = 8 * 1024;

/// How many bridge connections may be handled at once.
///
/// The page needs two — the long poll for events and a `send` in flight — and
/// four leaves room for a reconnect overlapping either. Past it, the accepted
/// socket is closed without a thread: a local process that opens connections
/// in a loop must not turn into unbounded threads.
const MAX_CONNECTIONS: usize = 4;

/// Read and write timeout for one bridge connection.
///
/// A few seconds, because everything this server says is a response to a
/// request the page just made. A peer that goes quiet mid-request — a slow
/// connection attack by any other name — is closed rather than held.
const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether a tokenless bridge request has already been logged.
///
/// One line per process: a local process guessing tokens must not become the
/// log, and the first refusal says everything the rest would.
static TOKEN_WARNED: AtomicBool = AtomicBool::new(false);

/// How long the accept loop waits before trying again after a transient
/// `accept` failure.
///
/// Long enough that a persistent resource shortage (EMFILE/ENFILE, ENOBUFS)
/// is a trickle rather than a pegged core and a flood of log lines; short
/// enough that a one-off abort is not a noticeable gap in the bridge.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);

/// Whether a transient accept failure has already been logged in this run of
/// failures. Cleared when a connection is accepted again.
static ACCEPT_WARNED: AtomicBool = AtomicBool::new(false);

/// What an `accept` failure means for the loop.
#[derive(Debug, PartialEq, Eq)]
enum AcceptFailure {
    /// The error can clear on its own (a resource shortage, an interrupted or
    /// aborted connection). Wait this long before accepting again.
    RetryAfter(Duration),
    /// The listener itself is broken; no later accept can succeed.
    Stop,
}

/// Classify an `accept` error: back off briefly on a transient one, and end
/// the loop on a permanent one instead of spinning and flooding the log.
fn accept_failure(error: &std::io::Error) -> AcceptFailure {
    if error.kind() == std::io::ErrorKind::Interrupted {
        // A signal interrupted the call, not a resource problem: try again.
        return AcceptFailure::RetryAfter(Duration::ZERO);
    }
    match error.raw_os_error() {
        // The listener is closed, is not a socket, or cannot accept at all.
        Some(
            libc::EBADF
            | libc::EINVAL
            | libc::ENOTSOCK
            | libc::EOPNOTSUPP
            | libc::ENOSYS
            | libc::EFAULT,
        ) => AcceptFailure::Stop,
        // Everything else — ECONNABORTED, EMFILE, ENFILE, ENOBUFS, ENOMEM,
        // EAGAIN — is treated as transient: the peer can retry and a spent
        // resource can come back.
        _ => AcceptFailure::RetryAfter(ACCEPT_BACKOFF),
    }
}

pub(crate) struct Bridge {
    pub(crate) queue: Arc<Queue>,
    /// The shared secret in every request. See the crate header.
    pub(crate) token: String,
    /// The page-to-compositor direction.
    pub(crate) out: viewport_shell_bridge::Sender,
}

/// A non-blocking permit counter for the bridge's connection threads.
///
/// `try_acquire` rather than a wait: the accept loop must never block on a
/// slow or hostile peer, and an over-limit connection is closed where it is.
#[derive(Default)]
struct ConnectionLimit {
    active: Mutex<usize>,
}

impl ConnectionLimit {
    fn try_acquire(self: &Arc<Self>) -> Option<ConnectionPermit> {
        let mut active = self.active.lock().ok()?;
        if *active >= MAX_CONNECTIONS {
            return None;
        }
        *active += 1;
        Some(ConnectionPermit(self.clone()))
    }
}

struct ConnectionPermit(Arc<ConnectionLimit>);

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        if let Ok(mut active) = self.0.active.lock() {
            *active = active.saturating_sub(1);
        }
    }
}

/// The uid that owns a connected loopback socket, from `/proc/net/tcp`.
///
/// Linux's `SO_PEERCRED` is an `AF_UNIX` facility: on an `AF_INET` socket it
/// answers uid/gid `-1` rather than the peer's credentials, so a check against
/// `geteuid` would reject the shell as well as an attacker. The same network
/// namespace's `/proc/net/tcp` does carry the owning uid for a connected
/// socket, which is what this reads. It is best-effort: if the table cannot be
/// read (no procfs, a race in which the row is already gone) the token remains
/// the access control, and `None` is returned rather than a wrong rejection.
fn peer_uid(stream: &TcpStream) -> Option<u32> {
    let local = ipv4_proc_key(stream.local_addr().ok()?)?;
    let remote = ipv4_proc_key(stream.peer_addr().ok()?)?;
    let table = std::fs::read_to_string("/proc/net/tcp").ok()?;
    peer_uid_from_table(&table, &local, &remote)
}

/// The uid of the socket on the other end of `local`/`remote`.
///
/// The accepted socket's own row has `local` first and `remote` second and is
/// owned by this process; the peer's row is the transpose. Matching the row as
/// written rather than the transpose therefore always selected our own uid,
/// which made the `uid != euid` check in `serve` unreachable — every peer
/// looked like this process. The columns are `sl local_address rem_address st
/// tx_queue:rx_queue tr:tm->when retrnsmt uid ...`, and only the uid is read.
fn peer_uid_from_table(table: &str, local: &str, remote: &str) -> Option<u32> {
    table.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.get(1).copied() != Some(remote) || fields.get(2).copied() != Some(local) {
            return None;
        }
        fields.get(7).and_then(|uid| uid.parse().ok())
    })
}

/// `127.0.0.1:80` as `/proc/net/tcp` spells it: little-endian IPv4 hex and a
/// four-digit hex port.
fn ipv4_proc_key(addr: SocketAddr) -> Option<String> {
    match addr {
        SocketAddr::V4(addr) => {
            let octets = addr.ip().octets();
            Some(format!(
                "{:02X}{:02X}{:02X}{:02X}:{:04X}",
                octets[3],
                octets[2],
                octets[1],
                octets[0],
                addr.port()
            ))
        }
        SocketAddr::V6(_) => None,
    }
}

pub(crate) fn serve(listener: TcpListener, bridge: Arc<Bridge>) -> Result<()> {
    let limit = Arc::new(ConnectionLimit::default());
    std::thread::Builder::new()
        .name("bridge".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let stream = match stream {
                    Ok(stream) => {
                        if ACCEPT_WARNED.load(Ordering::Relaxed) {
                            ACCEPT_WARNED.store(false, Ordering::Relaxed);
                        }
                        stream
                    }
                    Err(e) => match accept_failure(&e) {
                        AcceptFailure::RetryAfter(delay) => {
                            // One line per run of failures, not one per retry:
                            // a persistent resource shortage is exactly the
                            // case this loop backs off for, and it must not
                            // turn into a log flood while it waits.
                            if !ACCEPT_WARNED.swap(true, Ordering::Relaxed) {
                                tracing::warn!("accepting a bridge connection: {e}");
                            }
                            if !delay.is_zero() {
                                std::thread::sleep(delay);
                            }
                            continue;
                        }
                        AcceptFailure::Stop => {
                            tracing::error!(
                                "accepting a bridge connection failed permanently: {e}"
                            );
                            // The listener is unusable, so the bridge is over:
                            // close the queue so the main loop stops the
                            // browser cleanly instead of leaving it attached to
                            // a dead bridge, and stop accepting.
                            bridge.queue.close();
                            break;
                        }
                    },
                };

                // Bound every way a connection can spend this process's
                // resources before a thread is made for it. The timeouts are
                // per socket; the permit caps concurrency; the uid check is
                // the only peer identity a loopback TCP socket can offer on
                // Linux. Any failure drops the socket here, with no thread.
                if let Err(e) = stream.set_read_timeout(Some(SOCKET_TIMEOUT)) {
                    tracing::warn!("could not set a read timeout on a bridge connection: {e}");
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    continue;
                }
                if let Err(e) = stream.set_write_timeout(Some(SOCKET_TIMEOUT)) {
                    tracing::warn!("could not set a write timeout on a bridge connection: {e}");
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    continue;
                }
                let euid = unsafe { libc::geteuid() };
                match peer_uid(&stream) {
                    Some(uid) if uid != euid => {
                        tracing::warn!(
                            "refusing a bridge connection owned by uid {uid}; this session runs as {euid}"
                        );
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                        continue;
                    }
                    None => {
                        tracing::debug!("could not establish the bridge peer's uid; using the token");
                    }
                    Some(_) => {}
                }
                let Some(permit) = limit.try_acquire() else {
                    tracing::warn!(
                        "the bridge already has {MAX_CONNECTIONS} connections; refusing another"
                    );
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    continue;
                };
                // Nagle off, and this is the whole desktop's frame rate.
                //
                // Every answer here is one small message that the page is
                // waiting on before it can do anything else, which is the case
                // Nagle is wrong for: the head goes out at once, the body is
                // held back for an ack, and Linux delays that ack by 40ms. So
                // `response.json()` in the page took 40.5ms while the fetch
                // around it took 0.4ms — measured — and the shell could
                // therefore be told things at 24Hz no matter what it or the
                // compositor did. A drag moved 24 times a second on this
                // machine and about ten on the user's, because it moves once
                // per message and that was the ceiling on messages.
                //
                // `respond` writes head and body as one buffer for the same
                // reason; either fix alone would do, and the pair of them
                // leaves nothing to rediscover.
                if let Err(e) = stream.set_nodelay(true) {
                    tracing::warn!("could not turn Nagle off for a bridge connection: {e}");
                }
                let bridge = bridge.clone();
                // One thread per connection, and there are two connections:
                // the poll that is always outstanding and whatever `send` is
                // in flight. A pool would be a pool of two.
                if let Err(e) = std::thread::Builder::new()
                    .name("bridge-conn".into())
                    .spawn(move || {
                        // Held for as long as this connection is handled; the
                        // permit is released when the closure ends.
                        let _permit = permit;
                        if let Err(e) = handle(stream, &bridge) {
                            tracing::debug!("a bridge connection ended: {e}");
                        }
                    })
                {
                    tracing::error!("starting a bridge connection thread: {e}");
                }
            }
        })
        .context("starting the bridge")?;
    Ok(())
}

/// What to do with the connection after a request has been answered.
#[derive(PartialEq, Eq, Debug)]
enum Flow {
    /// Read another request from the same socket.
    Keep,
    /// Answered, and the socket is finished with.
    Close,
}

struct RequestLine {
    method: String,
    target: String,
    keep_alive: bool,
}

struct ParsedHeaders {
    content_length: Option<usize>,
    keep_alive: bool,
    /// The session token from `X-Viewport-Token`, if the request carried one.
    ///
    /// The token is a header rather than a query parameter: the page's fetch
    /// URLs are visible to Resource Timing entries and to anything that logs a
    /// URL, and the token is the access control for a server that can drive
    /// the desktop.
    token: Option<String>,
}

/// One connection, for as many requests as the page sends down it.
///
/// Keep-alive rather than a connection per request, for the same reason the
/// page batches its sends: a request that costs a TCP handshake, an accept and
/// a thread is a request the script thread waits on. HTTP/1.1 defaults to a
/// persistent connection, so this is what a client already expects — the old
/// `Connection: close` on every answer was the server going out of its way to
/// make each message cost a new one.
fn handle(stream: TcpStream, bridge: &Bridge) -> Result<()> {
    let mut reader = BufReader::new(stream.try_clone().context("duplicating the socket")?);
    while serve_one(&mut reader, &stream, bridge)? == Flow::Keep {}
    Ok(())
}

fn read_request_line(
    reader: &mut BufReader<TcpStream>,
    stream: &TcpStream,
) -> Result<Option<RequestLine>> {
    let mut request_line = String::new();
    // Bounded like the head below, and for the same reason: this line is
    // read before the token is checked, so an endless one is a heap this
    // process owns until the client stops.
    let mut limited = reader.take(MAX_REQUEST_LINE as u64);
    if limited
        .read_line(&mut request_line)
        .context("reading a request")?
        == 0
    {
        // The page went away between requests, which is the ordinary end of
        // a kept connection rather than a failure.
        return Ok(None);
    }
    if !request_line.ends_with('\n') {
        respond(stream, 414, "text/plain", "request line too long", false)?;
        return Ok(None);
    }
    let (method, target) = parse_request_line(&request_line)
        .ok_or_else(|| anyhow!("unparseable request line: {request_line:?}"))?;
    // HTTP/1.0 has the opposite default, and a client of either version may ask
    // for the connection back. Both are honoured: a socket held open against a
    // client that has stopped listening on it is a thread that never returns.
    let keep_alive = !request_line.contains("HTTP/1.0");
    Ok(Some(RequestLine {
        method,
        target,
        keep_alive,
    }))
}

fn read_headers(
    reader: &mut BufReader<TcpStream>,
    stream: &TcpStream,
    mut keep_alive: bool,
) -> Result<Option<ParsedHeaders>> {
    // The head, under both bounds. `take` is what makes the byte bound real:
    // it turns the reader off at the limit, so a line with no newline in it
    // ends as a short read rather than a String that grows until the client
    // runs out of patience or this process runs out of memory.
    let mut content_length = None;
    let mut token = None;
    let mut limited = reader.take(MAX_HEADER_BYTES as u64);
    let mut lines = 0usize;
    loop {
        if lines == MAX_HEADER_LINES {
            respond(stream, 400, "text/plain", "too many headers", false)?;
            return Ok(None);
        }
        let mut header = String::new();
        if limited.read_line(&mut header).context("reading a header")? == 0 {
            break;
        }
        if !header.ends_with('\n') {
            // The byte bound ran out mid-line, which is the same fault as
            // a header that never ends: there is no reading this request.
            respond(stream, 400, "text/plain", "header too long", false)?;
            return Ok(None);
        }
        if header.trim().is_empty() {
            break;
        }
        lines += 1;
        if let Some(value) = header_value(&header, "content-length") {
            match value.trim().parse() {
                Ok(n) => {
                    content_length = Some(n);
                }
                Err(_) => {
                    // A body whose size cannot be read cannot be skipped
                    // past either; answering and closing is all that keeps
                    // a kept-alive connection honest.
                    respond(stream, 400, "text/plain", "bad content-length", false)?;
                    return Ok(None);
                }
            }
        }
        if let Some(value) = header_value(&header, "connection") {
            let value = value.trim().to_ascii_lowercase();
            if value.contains("close") {
                keep_alive = false;
            } else if value.contains("keep-alive") {
                keep_alive = true;
            }
        }
        if let Some(value) = header_value(&header, "x-viewport-token") {
            token = Some(value);
        }
    }
    Ok(Some(ParsedHeaders {
        content_length,
        keep_alive,
        token,
    }))
}

fn handle_send(
    stream: &TcpStream,
    bridge: &Bridge,
    target: &str,
    body: Vec<u8>,
    keep: bool,
) -> Result<Flow> {
    let message = String::from_utf8(body).context("a message that is not UTF-8")?;
    // `batch=1`: a line per message, which is how the page sends
    // everything one frame's handlers produced in one request. Absent,
    // the body is one message and is not split — see the newline note
    // in `bridge_script`.
    if query_value(target, "batch").as_deref() == Some("1") {
        for line in message.split('\n').filter(|line| !line.is_empty()) {
            bridge.out.send(line.to_owned());
        }
    } else {
        bridge.out.send(message);
    }
    respond(stream, 204, "", "", keep)?;
    Ok(if keep { Flow::Keep } else { Flow::Close })
}

fn handle_events(stream: &TcpStream, bridge: &Bridge, target: &str, keep: bool) -> Result<Flow> {
    let after = query_value(target, "after")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    // A page that has not yet been handed anything. Absent means an
    // established page, which is the safe reading: the cost of
    // treating a new page as established is the reload loop this
    // parameter exists to stop, and the cost of the reverse is one
    // reload not acted on by a page that had only just loaded anyway.
    let fresh = query_value(target, "fresh").as_deref() == Some("1");
    let (next, items) = bridge.queue.since(after, fresh);
    if items.is_empty() {
        // The compositor socket is closed and there is nothing left to hand
        // over. A 204 here would be a tight keep-alive loop: the injected
        // pump reads a 204 as "nothing yet" and asks again immediately, until
        // the browser dies with this process. Refuse the poll instead — the
        // non-JSON error body rejects `response.json()` in the page and sends
        // it down its 250ms backoff — and close the connection rather than
        // keep it for the next spin.
        if bridge.queue.is_closed() {
            respond(
                stream,
                503,
                "text/plain",
                "the compositor bridge is closed",
                false,
            )?;
            return Ok(Flow::Close);
        }
        // A mark past the end of the log is answered with that end as a
        // body rather than as a 204: a 204 carries no mark, so the poller
        // would retry its impossible `after` for ever, one timeout at a
        // time. (`since` answers such a mark at once; the ordinary timeout
        // is the case that stays a 204.)
        if next != after {
            let batch = format!(r#"{{"next":{next},"items":[]}}"#);
            respond(stream, 200, "application/json", &batch, keep)?;
            return Ok(if keep { Flow::Keep } else { Flow::Close });
        }
        respond(stream, 204, "", "", keep)?;
        return Ok(if keep { Flow::Keep } else { Flow::Close });
    }
    let batch = format!(r#"{{"next":{next},"items":[{items}]}}"#);
    respond(stream, 200, "application/json", &batch, keep)?;
    Ok(if keep { Flow::Keep } else { Flow::Close })
}

fn serve_one(
    reader: &mut BufReader<TcpStream>,
    stream: &TcpStream,
    bridge: &Bridge,
) -> Result<Flow> {
    let Some(req) = read_request_line(reader, stream)? else {
        return Ok(Flow::Close);
    };
    let Some(headers) = read_headers(reader, stream, req.keep_alive)? else {
        return Ok(Flow::Close);
    };

    // A POST declares its body. One that arrives without a Content-Length
    // would be read as zero and its body parsed as the next request's head,
    // which is the fault this refuses.
    if req.method == "POST" && headers.content_length.is_none() {
        respond(
            stream,
            400,
            "text/plain",
            "a post declares its length",
            false,
        )?;
        return Ok(Flow::Close);
    }

    let length = headers.content_length.unwrap_or(0);
    // The body is bounded before anything is allocated for it. A declared
    // length past the cap is refused on the spot, body unread: closing the
    // connection is all the draining a refused body needs.
    if length > MAX_BODY {
        respond(stream, 413, "text/plain", "body too large", false)?;
        return Ok(Flow::Close);
    }

    let path = req.target.split('?').next().unwrap_or("");
    let keep = headers.keep_alive;

    // A cross-origin `fetch` from the shell page, whatever origin the page was
    // loaded from — `file://` sends `Origin: null`. Answered for every route
    // so that a mistyped one fails as a 404 rather than as a CORS error, which
    // is the difference between a debuggable shell and a silent one.
    //
    // A preflight carries no body in practice; one that declares one is not
    // kept alive, since the unread body would be read as the next request's
    // head.
    if req.method == "OPTIONS" {
        let keep = keep && length == 0;
        respond(stream, 204, "", "", keep)?;
        return Ok(if keep { Flow::Keep } else { Flow::Close });
    }

    if headers.token.as_deref() != Some(bridge.token.as_str()) {
        if !TOKEN_WARNED.swap(true, Ordering::Relaxed) {
            tracing::warn!("a request to {path} arrived without this session's token");
        }
        // Not kept: whatever is on the other end is not the page, and it does
        // not get a socket to try the next guess down.
        //
        // Nor does it get its body read. The body used to be drained before
        // this check, which handed anything that could open a loopback socket
        // — or any cross-origin POST the page's own scripts were tricked into
        // — a way to make this process allocate and read whatever
        // Content-Length claimed, before anyone had established who was
        // talking. Closing is the drain here: nothing unread matters on a
        // connection that is about to be dropped, and the answer is written
        // first.
        respond(stream, 403, "text/plain", "no", false)?;
        return Ok(Flow::Close);
    }

    // Past the handshake and past the cap, so the allocation is safe: at most
    // [`MAX_BODY`], whatever the headers said.
    let mut body = vec![0u8; length];
    if length > 0 {
        // A body that ends before its declared length is a bad request, not
        // a partial message: answered as one — with the socket closed,
        // since whatever remains on it is not a request — rather than left
        // as silence on a socket the peer is still reading.
        if let Err(e) = reader.read_exact(&mut body) {
            tracing::debug!("a body ended before its declared length: {e}");
            respond(stream, 400, "text/plain", "truncated body", false)?;
            return Ok(Flow::Close);
        }
    }

    match (req.method.as_str(), path) {
        ("POST", "/send") => handle_send(stream, bridge, &req.target, body, keep),
        ("GET", "/events") => handle_events(stream, bridge, &req.target, keep),
        _ => {
            respond(stream, 404, "text/plain", "no such thing", false)?;
            Ok(Flow::Close)
        }
    }
}

fn respond(
    mut stream: &TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
    keep: bool,
) -> Result<()> {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        413 => "Content Too Large",
        503 => "Service Unavailable",
        _ => "Not Found",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Headers: content-type, x-viewport-token\r\n\
         Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
         Access-Control-Max-Age: 600\r\n\
         Cache-Control: no-store\r\n\
         Content-Length: {}\r\n",
        body.len()
    );
    if !content_type.is_empty() {
        head.push_str(&format!("Content-Type: {content_type}\r\n"));
    }
    /* Every answer carries a Content-Length, including the empty ones, so a
    client reading a kept connection knows where this response ends without
    waiting for a close. */
    head.push_str(if keep {
        "Connection: keep-alive\r\n\r\n"
    } else {
        "Connection: close\r\n\r\n"
    });
    /* One write, not two. Two puts the head in one segment and the body in the
    next, which is the shape that waits on a delayed ack when Nagle is on —
    see the note where the connection is accepted. Nagle is off there now;
    this is the other half, and it is also one syscall instead of two. */
    head.push_str(body);
    stream
        .write_all(head.as_bytes())
        .context("answering a bridge request")
}

/// `GET /events?t=... HTTP/1.1` into its method and its target.
fn parse_request_line(line: &str) -> Option<(String, String)> {
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    Some((method, target))
}

/// One header's value, if the line is that header.
fn header_value(line: &str, name: &str) -> Option<String> {
    let (header, value) = line.split_once(':')?;
    header
        .trim()
        .eq_ignore_ascii_case(name)
        .then(|| value.trim().to_owned())
}

/// One query parameter, undecoded.
///
/// Undecoded is correct rather than lazy: the parameters this server takes are
/// a decimal number and a flag, and a request carrying anything that would
/// need decoding is a request that fails the check it is for. The session
/// token is not one of them — it travels in the `X-Viewport-Token` header.
fn query_value(target: &str, name: &str) -> Option<String> {
    let (_, query) = target.split_once('?')?;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then(|| value.to_owned())
    })
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Shutdown};
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    use viewport_shell_bridge::Line;

    use crate::queue::Item;

    use super::*;

    /// A compositor that accepts one connection and hands back what it was
    /// told, so the outbound half can be tested without a compositor.
    ///
    /// The socket lives under `/tmp` rather than `std::env::temp_dir()`:
    /// `TMPDIR` is easily a scratch path longer than the ~108-byte sun_path
    /// limit, and a bind that fails that way is a test that fails for the
    /// directory it ran in rather than for anything it meant to check.
    fn fake_compositor() -> (PathBuf, mpsc::Receiver<String>) {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from("/tmp").join(format!(
            "viewport-servoshell-test-{}-{id}.sock",
            std::process::id(),
        ));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("a socket to listen on");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("the shell connects");
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        (path, rx)
    }

    /// A live bridge server paired with a fake compositor socket.
    ///
    /// Cleans up the temporary socket on drop, including when a test panics.
    struct TestBridge {
        port: u16,
        queue: Arc<Queue>,
        from_page: mpsc::Receiver<String>,
        socket: PathBuf,
    }

    impl TestBridge {
        fn start() -> Self {
            let (socket, from_page) = fake_compositor();
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a port");
            let port = listener.local_addr().expect("the port").port();

            let queue = Arc::new(Queue::new());
            let out = {
                let queue = queue.clone();
                viewport_shell_bridge::connect(&socket, move |line| match line {
                    Line::Event(json) => queue.push(Item::Event(json)),
                    Line::Closed => queue.close(),
                })
                .expect("connecting to the fake compositor")
            };
            serve(
                listener,
                Arc::new(Bridge {
                    queue: queue.clone(),
                    token: "secret".to_owned(),
                    out,
                }),
            )
            .expect("the bridge starts");

            Self {
                port,
                queue,
                from_page,
                socket,
            }
        }
    }

    impl Drop for TestBridge {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.socket);
        }
    }

    /// One request, and everything that came back.
    /// One request on a connection of its own, read to the close that ends it.
    ///
    /// `Connection: close` is what makes reading to EOF the right way to read
    /// the answer: the server keeps a connection otherwise, and a read to EOF
    /// on a kept one waits for a close that is not coming. The page does the
    /// keeping — see `several_requests_share_one_connection`.
    ///
    /// The session token goes in its `X-Viewport-Token` header, the way the
    /// injected script sends it.
    fn request(port: u16, head: &str, body: &str) -> String {
        request_as(port, Some("secret"), head, body)
    }

    /// One request with an explicit token header (`None` sends none), for the
    /// tests about what a missing or wrong token is answered with.
    fn request_as(port: u16, token: Option<&str>, head: &str, body: &str) -> String {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).expect("the bridge");
        let token = match token {
            Some(token) => format!("X-Viewport-Token: {token}\r\n"),
            None => String::new(),
        };
        let request = format!(
            "{head} HTTP/1.1\r\n{token}Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream
            .write_all(request.as_bytes())
            .expect("writing a request");
        let mut answer = String::new();
        stream.read_to_string(&mut answer).expect("an answer");
        answer
    }

    /// One hand-written request head, sent exactly as given and with no body
    /// after it, answered on a connection the server closes.
    ///
    /// These tests are about what the server does while a body it was promised
    /// never arrives, which is why the head is written raw rather than through
    /// [`request`]. The write side is shut down after the head — the server
    /// has to see the end of what was sent rather than wait for more of it —
    /// and the read timeout is what turns "the server is still in there
    /// waiting for the body" into a failed assertion instead of a hung test.
    fn raw_request(port: u16, head: &str) -> String {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).expect("the bridge");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("a read timeout");
        stream
            .write_all(head.as_bytes())
            .expect("writing a request");
        stream.shutdown(Shutdown::Write).expect("half-closing");
        let mut answer = String::new();
        stream.read_to_string(&mut answer).expect("an answer");
        answer
    }

    /// The whole bridge, both directions, over a real socket.
    ///
    /// This is the test that would have caught every mistake worth making
    /// here — a route spelled differently in the script than in the server, a
    /// body that never reaches the compositor, a poll that answers before the
    /// event it was waiting for.
    #[test]
    fn a_message_reaches_the_compositor_and_an_event_reaches_the_page() {
        let bridge = TestBridge::start();

        // Outbound: what the page posts is what the compositor reads.
        let answer = request(bridge.port, "POST /send", r#"{"type":"view.focus"}"#);
        assert!(answer.starts_with("HTTP/1.1 204"), "{answer}");
        assert_eq!(
            bridge
                .from_page
                .recv_timeout(Duration::from_secs(5))
                .expect("the compositor hears the page"),
            r#"{"type":"view.focus"}"#
        );

        // Inbound: what the compositor said is what the poll hands over.
        bridge
            .queue
            .push(Item::Event(r#"{"type":"view.added"}"#.to_owned()));
        let answer = request(bridge.port, "GET /events?after=0", "");
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.contains(r#""kind":"event""#), "{answer}");
        assert!(answer.contains("view.added"), "{answer}");
        // Whatever the page's origin is, it has to be allowed to read this.
        assert!(
            answer.contains("Access-Control-Allow-Origin: *"),
            "{answer}"
        );
        // And the token header is what the page's cross-origin request is
        // allowed to carry through the preflight.
        assert!(
            answer.contains("Access-Control-Allow-Headers: content-type, x-viewport-token"),
            "{answer}"
        );
    }

    /// Anything else on the machine can open a loopback socket. What stops it
    /// driving the desktop is this.
    #[test]
    fn a_request_without_the_token_is_refused() {
        let bridge = TestBridge::start();

        let answer = request_as(
            bridge.port,
            Some("guess"),
            "POST /send",
            r#"{"type":"view.focus"}"#,
        );
        assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
        assert!(
            bridge
                .from_page
                .recv_timeout(Duration::from_millis(250))
                .is_err(),
            "a message with no token reached the compositor"
        );

        // No header at all is the same refusal.
        let answer = request_as(bridge.port, None, "POST /send", r#"{"type":"view.focus"}"#);
        assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
        assert!(
            bridge
                .from_page
                .recv_timeout(Duration::from_millis(250))
                .is_err(),
            "a message with no token reached the compositor"
        );
    }

    /// The token is no longer a query parameter: putting it back in the URL
    /// does not authenticate, which is the point of moving it to a header
    /// where a Resource Timing entry or a URL log cannot see it.
    #[test]
    fn a_token_in_the_query_string_is_not_a_credential() {
        let bridge = TestBridge::start();

        let answer = request_as(
            bridge.port,
            None,
            "POST /send?t=secret",
            r#"{"type":"view.focus"}"#,
        );
        assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
        assert!(
            bridge
                .from_page
                .recv_timeout(Duration::from_millis(250))
                .is_err(),
            "a query-string token was accepted after it moved to a header"
        );
    }

    /// A Content-Length is a claim about memory this process should make on a
    /// stranger's behalf. It used to be believed before anyone checked who was
    /// making it; now anything over the cap is refused unread, and this is
    /// only provable because no body ever follows the head — a server that
    /// tried to drain first would still be sitting in `read_exact`.
    #[test]
    fn a_body_over_the_cap_is_refused_without_being_read() {
        let bridge = TestBridge::start();
        let answer = raw_request(
            bridge.port,
            &format!(
                "POST /send HTTP/1.1\r\n\
                 Connection: close\r\n\
                 X-Viewport-Token: secret\r\n\
                 Content-Length: {}\r\n\
                 \r\n",
                MAX_BODY + 1
            ),
        );
        assert!(answer.starts_with("HTTP/1.1 413"), "{answer}");
    }

    /// The handshake comes before the body. A tokenless peer declaring a body
    /// the cap allows — this one never sends a byte of it — gets its 403
    /// without the server first sitting in `read_exact` for whatever the
    /// headers promised.
    #[test]
    fn the_body_is_not_read_before_the_token_says_who_you_are() {
        let bridge = TestBridge::start();
        let answer = raw_request(
            bridge.port,
            "POST /send HTTP/1.1\r\n\
             Connection: close\r\n\
             X-Viewport-Token: wrong\r\n\
             Content-Length: 65536\r\n\
             \r\n",
        );
        assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
    }

    /// More header lines than any client of this server has a use for.
    ///
    /// Exactly [`MAX_HEADER_LINES`] of them, and nothing after: the server
    /// refuses at the count and closes, and a refusal answered onto a socket
    /// still holding unread bytes dies as a TCP reset before the answer is
    /// read. These tests send only what the server will have consumed by the
    /// time it answers, which is also why they can assert on the status at
    /// all.
    #[test]
    fn too_many_headers_are_a_bad_request() {
        let bridge = TestBridge::start();
        let mut head = String::from("GET /events?after=0 HTTP/1.1\r\nConnection: close\r\n");
        for i in 0..MAX_HEADER_LINES {
            head.push_str(&format!("X-Filler-{i}: a\r\n"));
        }
        let answer = raw_request(bridge.port, &head);
        assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
    }

    /// One line past the byte bound. This is the case `take` exists for: the
    /// line has no newline in it, and a reader without a bound would keep the
    /// connection's thread appending to a String until the sender tired of
    /// the joke. Truncated to exactly the bound, so the server consumes every
    /// byte sent before answering — see the note on the test above.
    #[test]
    fn a_header_over_the_byte_bound_is_a_bad_request() {
        let bridge = TestBridge::start();
        let mut head = format!(
            "GET /events?after=0 HTTP/1.1\r\nX-Big: {}",
            "a".repeat(MAX_HEADER_BYTES * 2)
        );
        head.truncate(MAX_HEADER_BYTES);
        let answer = raw_request(bridge.port, &head);
        assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
    }

    /// One request, three messages, in the order the page produced them.
    ///
    /// The page batches everything one frame's handlers sent into a single
    /// POST, which is worth 1.9x the shell's paint rate under Servo — see the
    /// note at `bridge_script`. A batch that arrived as one message would be a
    /// desktop that lays nothing out, so the split is tested rather than
    /// assumed.
    #[test]
    fn a_batch_arrives_as_the_messages_it_is_made_of() {
        let bridge = TestBridge::start();

        let answer = request(
            bridge.port,
            "POST /send?batch=1",
            "{\"type\":\"a\"}\n{\"type\":\"b\"}\n{\"type\":\"c\"}",
        );
        assert!(answer.starts_with("HTTP/1.1 204"), "{answer}");
        for expected in ["{\"type\":\"a\"}", "{\"type\":\"b\"}", "{\"type\":\"c\"}"] {
            let got = bridge
                .from_page
                .recv_timeout(Duration::from_secs(2))
                .expect("a message");
            assert_eq!(got.trim(), expected);
        }

        // Without the parameter the body is one message whatever is in it.
        let answer = request(bridge.port, "POST /send", "{\"type\":\"d\"}");
        assert!(answer.starts_with("HTTP/1.1 204"), "{answer}");
        let got = bridge
            .from_page
            .recv_timeout(Duration::from_secs(2))
            .expect("a message");
        assert_eq!(got.trim(), "{\"type\":\"d\"}");
    }

    /// Three sends down one socket, and the socket is still open after them.
    ///
    /// The point of keep-alive here: a message that costs a connection costs a
    /// handshake, an accept and a thread, on the script thread that should be
    /// painting. Read by Content-Length rather than to EOF, which is the whole
    /// difference — a kept connection has no EOF to read to.
    #[test]
    fn several_requests_share_one_connection() {
        let bridge = TestBridge::start();

        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, bridge.port)).expect("the bridge");
        let mut writer = stream.try_clone().expect("duplicating the socket");
        let mut reader = BufReader::new(stream);

        for n in 0..3 {
            let body = format!("{{\"type\":\"m{n}\"}}");
            write!(
                writer,
                "POST /send HTTP/1.1\r\nX-Viewport-Token: secret\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .expect("writing a request");

            // The head, then exactly the body it declares. Nothing here waits
            // for a close, because the server is not going to close.
            let mut length = 0usize;
            let mut kept = false;
            loop {
                let mut line = String::new();
                assert_ne!(
                    reader.read_line(&mut line).expect("a header"),
                    0,
                    "the connection was closed after request {n}"
                );
                if line.trim().is_empty() {
                    break;
                }
                if let Some(value) = header_value(&line, "content-length") {
                    length = value.trim().parse().expect("a length");
                }
                if let Some(value) = header_value(&line, "connection") {
                    kept = value.trim().eq_ignore_ascii_case("keep-alive");
                }
            }
            assert!(kept, "request {n} was not answered on a kept connection");
            let mut answered = vec![0u8; length];
            reader.read_exact(&mut answered).expect("a body");

            let got = bridge
                .from_page
                .recv_timeout(Duration::from_secs(2))
                .expect("a message");
            assert_eq!(got.trim(), body);
        }
    }

    #[test]
    fn a_request_line_is_its_method_and_target() {
        assert_eq!(
            parse_request_line("GET /events?after=3 HTTP/1.1\r\n"),
            Some(("GET".to_owned(), "/events?after=3".to_owned()))
        );
        assert_eq!(parse_request_line("\r\n"), None);
    }

    #[test]
    fn a_header_is_matched_whatever_its_case() {
        assert_eq!(
            header_value("Content-Length: 12\r\n", "content-length"),
            Some("12".to_owned())
        );
        assert_eq!(
            header_value("X-Viewport-Token: abc\r\n", "x-viewport-token"),
            Some("abc".to_owned())
        );
        assert_eq!(header_value("Origin: null\r\n", "content-length"), None);
    }

    #[test]
    fn a_query_parameter_is_found_wherever_it_is() {
        assert_eq!(
            query_value("/events?after=3&fresh=1", "after"),
            Some("3".to_owned())
        );
        assert_eq!(
            query_value("/events?after=3&fresh=1", "fresh"),
            Some("1".to_owned())
        );
        assert_eq!(query_value("/send?batch=1", "batch"), Some("1".to_owned()));
        assert_eq!(query_value("/send", "batch"), None);
    }

    /// A satisfied range: an `after` below the end hands back everything
    /// from that mark, with the new mark one past the last item.
    #[test]
    fn a_satisfied_range_hands_back_everything_after_the_mark() {
        let bridge = TestBridge::start();
        bridge
            .queue
            .push(Item::Event(r#"{"type":"one"}"#.to_owned()));
        bridge
            .queue
            .push(Item::Event(r#"{"type":"two"}"#.to_owned()));

        let answer = request(bridge.port, "GET /events?after=1", "");
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.contains("\"next\":2"), "{answer}");
        assert!(answer.contains("two"), "{answer}");
        // The first item's data is exactly `{"type":"one"}`; an escaped
        // substring check alone would also match the next-mark text.
        assert!(!answer.contains(r#"{"type":"one"}"#), "{answer}");
        assert!(!answer.contains(r#"{\"type\":\"one\"}"#), "{answer}");
    }

    /// An unsatisfiable range: a mark past the end of the log is answered at
    /// once with a body carrying the current end, so the poller resyncs
    /// instead of holding a connection against a mark that can never be met,
    /// and the items it already passed stay in the log for a poll from the
    /// beginning.
    #[test]
    fn an_unsatisfiable_range_is_answered_with_the_current_end() {
        let bridge = TestBridge::start();
        bridge
            .queue
            .push(Item::Event(r#"{"type":"one"}"#.to_owned()));

        let answer = request(bridge.port, "GET /events?after=999", "");
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(
            answer.contains("\"next\":1"),
            "the resync mark is the end of the log: {answer}"
        );
        assert!(!answer.contains("\"one\""), "{answer}");

        // Nothing was acknowledged by the impossible mark.
        let answer = request(bridge.port, "GET /events?after=0", "");
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.contains("one"), "{answer}");
    }

    /// Once the compositor socket is closed the poll is refused on a closing
    /// connection, not answered with a 204 on a kept one.
    ///
    /// A 204 makes the injected pump ask again immediately, which would spin
    /// this server until the browser dies. Events that were already queued
    /// before the close are still delivered; only the empty poll is refused.
    #[test]
    fn a_poll_after_the_queue_closed_is_refused_instead_of_spinning() {
        let bridge = TestBridge::start();
        bridge
            .queue
            .push(Item::Event(r#"{"type":"last"}"#.to_owned()));
        bridge.queue.close();

        let answer = request(bridge.port, "GET /events?after=0", "");
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.contains("last"), "{answer}");

        let answer = request(bridge.port, "GET /events?after=1", "");
        assert!(answer.starts_with("HTTP/1.1 503"), "{answer}");
        assert!(
            answer.contains("Connection: close"),
            "the connection to a closed bridge must not be kept: {answer}"
        );
    }

    /// A body that ends early: the peer promised more bytes than it sent and
    /// half-closed. The connection gets a definite refusal rather than a
    /// closed socket and silence, the partial message never reaches the
    /// compositor, and the promptness of the answer is what `raw_request`'s
    /// read timeout measures.
    #[test]
    fn a_truncated_body_is_refused_without_reaching_the_compositor() {
        let bridge = TestBridge::start();
        let answer = raw_request(
            bridge.port,
            "POST /send HTTP/1.1\r\n\
             Connection: close\r\n\
             X-Viewport-Token: secret\r\n\
             Content-Length: 64\r\n\
             \r\n\
             {\"type\":\"partial\"}",
        );
        assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
        assert!(
            bridge
                .from_page
                .recv_timeout(Duration::from_millis(250))
                .is_err(),
            "a partial message reached the compositor"
        );
    }

    /// A POST with no Content-Length declares no body, so the message below
    /// cannot be told from the next request's head. It is refused before the
    /// token is even checked, as the bad request it is, with the connection
    /// closed: nothing on a refused socket is read as a request.
    #[test]
    fn a_post_without_a_content_length_is_refused() {
        let bridge = TestBridge::start();
        let answer = raw_request(
            bridge.port,
            "POST /send HTTP/1.1\r\nX-Viewport-Token: secret\r\nConnection: close\r\n\r\n{\"type\":\"view.focus\"}",
        );
        assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
        assert!(
            bridge
                .from_page
                .recv_timeout(Duration::from_millis(250))
                .is_err(),
            "an undeclared body reached the compositor"
        );
    }

    /// A request queued while the server is not yet listening: the client —
    /// the page's long poll, in production — retries with a backoff rather
    /// than giving up, and a request made into the gap lands once the server
    /// accepts. The queue half of this is `Queue::since` on an empty log,
    /// pinned in `queue.rs`; this pins the socket half: a connection refused
    /// before the listener exists is re-issued and answered, and the attempt
    /// that could not connect is nowhere in the log.
    #[test]
    fn a_request_made_before_the_server_listens_is_answered_once_it_does() {
        // Reserve a port and hand it back, so the first attempt is refused
        // for a listener that is not there yet rather than for a wrong port.
        let probe = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a port");
        let port = probe.local_addr().expect("the port").port();
        drop(probe);
        assert!(
            TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err(),
            "the port answered before anything listened on it"
        );

        let (socket, from_page) = fake_compositor();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).expect("the bridge port");
        let queue = Arc::new(Queue::new());
        let out = {
            let queue = queue.clone();
            viewport_shell_bridge::connect(&socket, move |line| match line {
                Line::Event(json) => queue.push(Item::Event(json)),
                Line::Closed => queue.close(),
            })
            .expect("connecting to the fake compositor")
        };
        serve(
            listener,
            Arc::new(Bridge {
                queue: queue.clone(),
                token: "secret".to_owned(),
                out,
            }),
        )
        .expect("the bridge starts");

        // The page's retry, after the refused attempt above.
        let answer = request(port, "POST /send", r#"{"type":"view.focus"}"#);
        assert!(answer.starts_with("HTTP/1.1 204"), "{answer}");
        assert_eq!(
            from_page
                .recv_timeout(Duration::from_secs(5))
                .expect("the compositor hears the page once it listens"),
            r#"{"type":"view.focus"}"#
        );
        let _ = std::fs::remove_file(&socket);
    }

    /// The peer's uid is the transposed row, not the accepted socket's own.
    ///
    /// `/proc/net/tcp` lists both ends of a loopback connection: our accepted
    /// socket has `local` then `remote` and our uid, while the peer's socket
    /// has them the other way round and its uid. The old lookup matched ours
    /// and so reported this process for every peer, which is what made the
    /// uid refusal dead code.
    #[test]
    fn the_peer_uid_comes_from_the_transposed_row() {
        let local = "0100007F:1F90";
        let remote = "0100007F:C350";
        let own =
            format!("0: {local} {remote} 01 00000000:00000000 00:00000000 00000000 1000 0 0 0 0");
        let peer =
            format!("0: {remote} {local} 01 00000000:00000000 00:00000000 00000000 4242 0 0 0 0");
        let table = format!("  sl  local_address rem_address ...\n{own}\n{peer}\n");

        assert_eq!(
            peer_uid_from_table(&table, local, remote),
            Some(4242),
            "the peer row is local=remote, remote=local"
        );
        // Counter-evidence: with only our own row present, the old match
        // returned 1000 (this process); the transpose finds nothing.
        let only_ours = format!("  sl  local_address rem_address ...\n{own}\n");
        assert_eq!(peer_uid_from_table(&only_ours, local, remote), None);
    }

    /// A transient accept failure backs off briefly instead of spinning, and a
    /// permanent one stops the loop instead of flooding the log forever.
    #[test]
    fn accept_failures_back_off_when_transient_and_stop_when_permanent() {
        for code in [
            libc::ECONNABORTED,
            libc::EMFILE,
            libc::ENFILE,
            libc::ENOBUFS,
            libc::ENOMEM,
        ] {
            assert_eq!(
                accept_failure(&std::io::Error::from_raw_os_error(code)),
                AcceptFailure::RetryAfter(ACCEPT_BACKOFF),
                "errno {code} must back off, not stop the bridge"
            );
        }
        // An interrupted accept is retried at once rather than slept behind.
        assert_eq!(
            accept_failure(&std::io::Error::from_raw_os_error(libc::EINTR)),
            AcceptFailure::RetryAfter(Duration::ZERO)
        );
        assert_eq!(
            accept_failure(&std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "interrupted"
            )),
            AcceptFailure::RetryAfter(Duration::ZERO)
        );
        // An error with no errno is still backed off rather than spun on.
        assert_eq!(
            accept_failure(&std::io::Error::new(
                std::io::ErrorKind::Other,
                "unknown accept failure"
            )),
            AcceptFailure::RetryAfter(ACCEPT_BACKOFF)
        );
        // A listener that is closed or not a socket cannot accept again.
        for code in [libc::EBADF, libc::EINVAL, libc::ENOTSOCK, libc::ENOSYS] {
            assert_eq!(
                accept_failure(&std::io::Error::from_raw_os_error(code)),
                AcceptFailure::Stop,
                "errno {code} must stop the accept loop"
            );
        }
    }
}
