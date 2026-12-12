//! Live notes: a loopback-only web page for streaming software.
//!
//! The operator types in the notepad; a browser source in OBS, vMix, or any
//! other compositor pointed at `http://127.0.0.1:<port>/` shows the same text
//! live. Text travels over SSE rather than a WebSocket because the flow is
//! one-way — the server never needs to hear anything back from the page.
//!
//! The listener binds `127.0.0.1` only, so there is no auth to get wrong:
//! nothing off the machine can reach it. Opening it to the LAN is a separate
//! decision that needs a token first, and is not done here.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// Preferred port. A browser source saved in OBS or vMix keeps working across
/// restarts only if the number stays put, so the fallbacks are consecutive and
/// [`LiveNotes::url`] always reports whichever one was actually bound.
pub const DEFAULT_PORT: u16 = 47_830;

/// How many ports past [`DEFAULT_PORT`] to try before giving up on stability.
const PORT_SPAN: u16 = 10;

/// Comment-line keepalive. Some proxies drop an idle SSE connection; a ping
/// every 15 seconds holds it open without re-sending the text.
const HEARTBEAT: Duration = Duration::from_secs(15);

/// The page served at `/`. One file, no external assets, because the CEF and
/// Chromium builds inside streaming tools differ in caching and CORS.
pub const PAGE: &str = include_str!("live_notes_page.html");

/// One running page server.
///
/// The accept thread owns the listener for the life of the process, so this
/// handle is a control surface rather than an owner: dropping it does not
/// close the port. That is deliberate — the page must keep serving while the
/// app runs, and process exit is the only shutdown it needs.
pub struct LiveNotes {
    port: u16,
    text: Arc<Mutex<String>>,
    clients: Arc<Mutex<Vec<Sender<String>>>>,
}

impl LiveNotes {
    /// Binds on the first free port from `first_port` upward and serves the
    /// page plus the event stream on a background thread.
    pub fn start(first_port: u16) -> std::io::Result<Self> {
        let (listener, port) = bind_from(first_port)?;
        let text: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let clients: Arc<Mutex<Vec<Sender<String>>>> = Arc::new(Mutex::new(Vec::new()));
        {
            let text = text.clone();
            let clients = clients.clone();
            std::thread::spawn(move || accept_loop(listener, text, clients));
        }
        Ok(Self {
            port,
            text,
            clients,
        })
    }

    /// The URL to paste into a browser source.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.port)
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Publishes the notepad text to every connected page. A client whose
    /// socket has gone away fails its send and is dropped here, so the list
    /// cannot grow across page reloads or OBS source restarts.
    pub fn set_text(&self, text: &str) {
        *lock(&self.text) = text.to_string();
        let mut clients = lock(&self.clients);
        clients.retain(|c| c.send(text.to_string()).is_ok());
    }
}

/// One SSE frame. The payload is JSON so a newline the operator typed cannot
/// terminate the frame early — the failure that would silently cut a note off
/// mid-sentence.
pub fn event_frame(text: &str) -> String {
    let data = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string());
    format!("event: notes\ndata: {data}\n\n")
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Binds at or after `first`, falling back to an ephemeral port when the whole
/// span is taken. An unstable URL still beats no page at all, and the caller
/// shows whichever port was bound.
fn bind_from(first: u16) -> std::io::Result<(TcpListener, u16)> {
    for p in first..first.saturating_add(PORT_SPAN) {
        if let Ok(l) = TcpListener::bind(("127.0.0.1", p)) {
            let port = l.local_addr()?.port();
            return Ok((l, port));
        }
    }
    let l = TcpListener::bind(("127.0.0.1", 0))?;
    let port = l.local_addr()?.port();
    Ok((l, port))
}

fn accept_loop(
    listener: TcpListener,
    text: Arc<Mutex<String>>,
    clients: Arc<Mutex<Vec<Sender<String>>>>,
) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let text = text.clone();
        let clients = clients.clone();
        // One thread per connection: an SSE client stays open for the whole
        // service, so a shared event loop would have to multiplex anyway.
        std::thread::spawn(move || {
            let _ = serve(stream, text, clients);
        });
    }
}

fn serve(
    stream: TcpStream,
    text: Arc<Mutex<String>>,
    clients: Arc<Mutex<Vec<Sender<String>>>>,
) -> std::io::Result<()> {
    match read_request(&stream)?.as_str() {
        "/" | "/index.html" => {
            respond(&stream, "200 OK", "text/html; charset=utf-8", PAGE.as_bytes())
        }
        "/events" => serve_events(stream, text, clients),
        _ => respond(&stream, "404 Not Found", "text/plain; charset=utf-8", b"Not found"),
    }
}

/// Reads the request line and drains the header block, returning the path with
/// any query string stripped. Draining matters: unread header bytes make some
/// clients reset the connection before the body arrives.
fn read_request(stream: &TcpStream) -> std::io::Result<String> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok("/".to_string());
    }
    let mut header = String::new();
    loop {
        header.clear();
        let n = reader.read_line(&mut header)?;
        if n == 0 || header == "\r\n" || header == "\n" {
            break;
        }
    }
    let path = line.split_whitespace().nth(1).unwrap_or("/");
    Ok(path.split('?').next().unwrap_or("/").to_string())
}

fn respond(
    stream: &TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let mut w = stream;
    write!(
        w,
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    w.write_all(body)?;
    w.flush()
}

fn serve_events(
    stream: TcpStream,
    text: Arc<Mutex<String>>,
    clients: Arc<Mutex<Vec<Sender<String>>>>,
) -> std::io::Result<()> {
    let _ = stream.set_nodelay(true);
    let mut w = &stream;
    write!(
        w,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: keep-alive\r\nX-Accel-Buffering: no\r\n\r\n"
    )?;
    let (tx, rx) = mpsc::channel::<String>();
    lock(&clients).push(tx);
    // Send the current text first: a page added mid-service must not sit blank
    // until the operator happens to type again.
    w.write_all(event_frame(&lock(&text)).as_bytes())?;
    w.flush()?;
    loop {
        match rx.recv_timeout(HEARTBEAT) {
            Ok(t) => w.write_all(event_frame(&t).as_bytes())?,
            Err(mpsc::RecvTimeoutError::Timeout) => w.write_all(b": ping\n\n")?,
            // Every sender is gone, so nothing will publish again.
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        w.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn request(port: u16, path: &str) -> TcpStream {
        let s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut w = &s;
        write!(w, "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
        w.flush().unwrap();
        s
    }

    fn read_to_string(mut s: TcpStream) -> String {
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        String::from_utf8_lossy(&out).into_owned()
    }

    /// Reads until the deadline rather than to EOF: an event stream stays open.
    fn read_for(s: &mut TcpStream, d: Duration) -> String {
        s.set_read_timeout(Some(d)).unwrap();
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    out.extend_from_slice(&buf[..n]);
                    if String::from_utf8_lossy(&out).contains("\n\n") {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    #[test]
    fn frame_keeps_typed_newlines_inside_the_payload() {
        let frame = event_frame("line one\nline two");
        // Exactly one blank line: the frame terminator. A raw newline in the
        // payload would produce two and cut the note in half.
        assert_eq!(frame.matches("\n\n").count(), 1, "frame: {frame:?}");
        assert!(frame.starts_with("event: notes\ndata: "), "frame: {frame:?}");
        let payload = frame.lines().nth(1).unwrap().trim_start_matches("data: ");
        let decoded: String = serde_json::from_str(payload).unwrap();
        assert_eq!(decoded, "line one\nline two");
    }

    #[test]
    fn page_and_stream_are_served_over_a_real_socket() {
        let server = LiveNotes::start(0).unwrap();
        let port = server.port();

        let page = read_to_string(request(port, "/"));
        assert!(page.starts_with("HTTP/1.1 200 OK"), "page: {page:?}");
        assert!(page.contains("id=\"notes\""), "page body missing #notes");
        assert!(page.contains("EventSource"), "page body missing the stream");

        // Unknown paths are a 404, not the page.
        let missing = read_to_string(request(port, "/nope"));
        assert!(missing.starts_with("HTTP/1.1 404"), "404: {missing:?}");

        // A client that connects after the text was set still gets it at once.
        server.set_text("first\nsecond");
        let mut stream = request(port, "/events");
        let head = read_for(&mut stream, Duration::from_secs(5));
        assert!(head.contains("text/event-stream"), "headers: {head:?}");
        assert!(
            head.contains("data: \"first\\nsecond\""),
            "initial event: {head:?}"
        );

        // And a change after connect is pushed to the open socket.
        server.set_text("third");
        let pushed = read_for(&mut stream, Duration::from_secs(5));
        assert!(pushed.contains("data: \"third\""), "pushed: {pushed:?}");
    }
}
