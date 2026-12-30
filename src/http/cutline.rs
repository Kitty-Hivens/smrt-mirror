//! Downloads over a line that goes silent.
//!
//! Some networks let a connection to a foreign host carry about its first
//! sixteen kilobytes and then drop every packet after them. Nothing is closed:
//! the client waits out its own timeout, asks for the rest, gets the next
//! sixteen and waits again, so ten megabytes take hours of silence. The count is
//! kept per connection and the handshake is in it.
//!
//! The mirror cannot carry more over such a connection, but it can end one
//! before the network does. A client that resumes then asks for the rest at once
//! instead of after half a minute. So for a line seen to behave this way, and
//! for no other, a file goes out a piece at a time, each on a connection of its
//! own.
//!
//! What gives such a line away is the asking: the same file, continued several
//! times running from a little further on, each time after a long silence. The
//! addresses this is remembered by are held in memory, forgotten at the first
//! download ten minutes later, and written nowhere.

use axum::body::Body;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How much one connection is given. The handshake takes about four kilobytes of
/// the sixteen and the headers half of one, and an overrun costs the client its
/// whole timeout where a smaller piece costs a second.
const PIECE: usize = 8 * 1024;

/// Between the last byte of a piece and the end of its connection. A client that
/// meets both in one read reports the end and loses the bytes.
const PAUSE: Duration = Duration::from_millis(250);

/// A continuation that got less than this since the one before it got little.
const LITTLE: u64 = 64 * 1024;

/// And this long between the two is a wait rather than a dropped connection,
/// which a client comes back from in a second or so.
const SILENCE: Duration = Duration::from_secs(10);

/// Continuations of that kind, one after another, before the line is believed
/// to be cut.
const ENOUGH: u8 = 2;

/// How long either fact is kept after the last download it was seen in.
const REMEMBERED: Duration = Duration::from_secs(10 * 60);

/// The most files watched at once. Past it the watch starts over, which costs a
/// cut line a minute.
const WATCHED: usize = 4096;

/// A file as one address asks for it. The last byte asked for is part of it,
/// because a large file is fetched as several ranges at once and each of them is
/// continued on its own.
type Asked = (IpAddr, PathBuf, u64);

struct Last {
    from: u64,
    at: Instant,
    stalls: u8,
}

#[derive(Default)]
struct Lines {
    asked: HashMap<Asked, Last>,
    cut: HashMap<IpAddr, Instant>,
}

#[derive(Default)]
pub struct CutLines(Mutex<Lines>);

impl CutLines {
    /// `resp`, or the next piece of it when the line it goes to is a cut one.
    pub fn send(
        &self,
        method: &Method,
        headers: &HeaderMap,
        file: &Path,
        resp: Response,
    ) -> Response {
        if method != Method::GET || !resumes(headers) {
            return resp;
        }
        let (Some(addr), Some((from, to))) = (client(headers), span(&resp)) else {
            return resp;
        };
        if to - from < PIECE as u64 || goes_out_compressed(&resp) {
            return resp;
        }
        if self.is_cut((addr, file.to_path_buf(), to), from, Instant::now()) {
            a_piece_of(resp)
        } else {
            resp
        }
    }

    /// Take note of one request and say whether its line is a cut one.
    fn is_cut(&self, asked: Asked, from: u64, now: Instant) -> bool {
        let mut lines = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let recent = |at: Instant| now.duration_since(at) < REMEMBERED;
        lines.cut.retain(|_, at| recent(*at));
        lines.asked.retain(|_, last| recent(last.at));
        let addr = asked.0;
        if let Some(at) = lines.cut.get_mut(&addr) {
            *at = now;
            return true;
        }
        if lines.asked.len() >= WATCHED {
            lines.asked.clear();
        }
        let stalls = match lines.asked.get(&asked) {
            Some(last) if from == last.from => last.stalls,
            Some(last)
                if from > last.from
                    && from - last.from < LITTLE
                    && now.duration_since(last.at) >= SILENCE =>
            {
                last.stalls + 1
            }
            _ => 0,
        };
        if stalls >= ENOUGH {
            lines.asked.retain(|(a, _, _), _| *a != addr);
            lines.cut.insert(addr, now);
            tracing::info!(
                cut = lines.cut.len(),
                "a line goes silent, sending in pieces"
            );
            return true;
        }
        lines.asked.insert(
            asked,
            Last {
                from,
                at: now,
                stalls,
            },
        );
        false
    }
}

/// Whether the client takes a body that ends early for the first part of a file
/// and asks for the rest. The launcher does. Anything else would be left with a
/// broken download, so it is never sent one.
fn resumes(headers: &HeaderMap) -> bool {
    headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ua| ua.starts_with("Nexira/"))
}

/// The address the proxy in front says the request came from. Without a proxy
/// there is none, and nothing is done.
fn client(headers: &HeaderMap) -> Option<IpAddr> {
    headers.get("x-real-ip")?.to_str().ok()?.trim().parse().ok()
}

/// The first and the last byte of the file that `resp` carries.
fn span(resp: &Response) -> Option<(u64, u64)> {
    let text = |name| resp.headers().get(name)?.to_str().ok();
    match resp.status() {
        StatusCode::OK => {
            let len: u64 = text(header::CONTENT_LENGTH)?.parse().ok()?;
            Some((0, len.checked_sub(1)?))
        }
        StatusCode::PARTIAL_CONTENT => {
            let (span, _) = text(header::CONTENT_RANGE)?
                .strip_prefix("bytes ")?
                .split_once('/')?;
            let (from, to) = span.split_once('-')?;
            Some((from.parse().ok()?, to.parse().ok()?))
        }
        _ => None,
    }
}

/// Whether the router may still compress this answer. Its length on the wire is
/// then not the one it names, and ended early it would read as a whole file.
fn goes_out_compressed(resp: &Response) -> bool {
    let kind = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    resp.status() == StatusCode::OK
        && !matches!(
            kind,
            "application/java-archive" | "application/zip" | "application/octet-stream"
        )
        && (!kind.starts_with("image/") || kind == "image/svg+xml")
}

/// The first [`PIECE`] of `resp` under the headers of the whole, so the client
/// knows how much is missing. A body that ends short of its declared length ends
/// the connection with it.
fn a_piece_of(resp: Response) -> Response {
    let (mut parts, body) = resp.into_parts();
    // nginx would otherwise hold the bytes back and send them with the end
    parts
        .headers
        .insert("x-accel-buffering", header::HeaderValue::from_static("no"));
    let piece = async_stream::stream! {
        let mut left = PIECE;
        for await part in body.into_data_stream() {
            let part = part.map(|mut bytes| {
                bytes.truncate(left);
                bytes
            });
            left -= part.as_ref().map_or(left, |bytes| bytes.len());
            yield part;
            if left == 0 {
                break;
            }
        }
        tokio::time::sleep(PAUSE).await;
    };
    Response::from_parts(parts, Body::from_stream(piece))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::routing::get;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const TO: u64 = 10_000_000;

    fn ask(lines: &CutLines, addr: &str, from: u64, at: Instant) -> bool {
        lines.is_cut((addr.parse().unwrap(), "a.jar".into(), TO), from, at)
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn a_line_is_cut_once_it_has_stalled_twice_running() {
        let (lines, t) = (CutLines::default(), Instant::now());
        assert!(!ask(&lines, "10.0.0.1", 0, t));
        assert!(!ask(&lines, "10.0.0.1", 16_000, t + secs(31)));
        assert!(ask(&lines, "10.0.0.1", 32_000, t + secs(62)));
        // from here every file of that address goes in pieces, and nobody else's
        assert!(lines.is_cut(
            ("10.0.0.1".parse().unwrap(), "b.png".into(), 5),
            0,
            t + secs(63)
        ));
        assert!(!ask(&lines, "10.0.0.2", 0, t + secs(63)));
    }

    #[test]
    fn a_line_that_drops_or_is_slow_is_not_a_cut_one() {
        // comes back at once: the connection was dropped, not silenced
        let (lines, t) = (CutLines::default(), Instant::now());
        for n in 0..20 {
            assert!(!ask(&lines, "10.0.0.1", n * 16_000, t + secs(n)));
        }
        // stalls as often, and gets something done in between
        let lines = CutLines::default();
        for n in 0..20 {
            assert!(!ask(&lines, "10.0.0.1", n * 400_000, t + secs(n * 31)));
        }
        // asks for the same byte again: nothing came, which says nothing of where it stops
        let lines = CutLines::default();
        for n in 0..20 {
            assert!(!ask(&lines, "10.0.0.1", 0, t + secs(n * 31)));
        }
    }

    #[test]
    fn a_cut_line_is_forgotten_when_it_stops_downloading() {
        let (lines, t) = (CutLines::default(), Instant::now());
        for n in 0..3 {
            ask(&lines, "10.0.0.1", n * 16_000, t + secs(n * 31));
        }
        let used = t + secs(62) + REMEMBERED - secs(1);
        assert!(ask(&lines, "10.0.0.1", 0, used));
        assert!(ask(&lines, "10.0.0.1", 0, used + REMEMBERED - secs(1)));
        assert!(!ask(&lines, "10.0.0.1", 0, used + REMEMBERED * 2));
    }

    #[test]
    fn nobody_is_remembered_past_their_time() {
        let (lines, t) = (CutLines::default(), Instant::now());
        for n in 0..50 {
            ask(&lines, &format!("10.0.1.{n}"), 0, t);
        }
        ask(&lines, "10.0.0.1", 0, t + REMEMBERED);
        assert_eq!(lines.0.lock().unwrap().asked.len(), 1);
    }

    fn marked_cut(addr: &str) -> CutLines {
        let lines = CutLines::default();
        lines
            .0
            .lock()
            .unwrap()
            .cut
            .insert(addr.parse().unwrap(), Instant::now());
        lines
    }

    fn asking(ua: &str, addr: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::USER_AGENT, ua.parse().unwrap());
        if let Some(a) = addr {
            h.insert("x-real-ip", a.parse().unwrap());
        }
        h
    }

    fn whole(kind: &str, len: usize) -> Response {
        Response::builder()
            .header(header::CONTENT_TYPE, kind)
            .header(header::CONTENT_LENGTH, len)
            .body(Body::from(vec![7u8; len]))
            .unwrap()
    }

    async fn sent(headers: &HeaderMap, method: Method, resp: Response) -> usize {
        let resp = marked_cut("10.0.0.1").send(&method, headers, Path::new("a"), resp);
        axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .len()
    }

    #[tokio::test]
    async fn only_the_launcher_on_a_cut_line_is_sent_a_piece() {
        const JAR: &str = "application/java-archive";
        let launcher = asking("Nexira/2.6.0", Some("10.0.0.1"));
        let big = 100_000;
        assert_eq!(sent(&launcher, Method::GET, whole(JAR, big)).await, PIECE);
        // what fits goes whole
        assert_eq!(sent(&launcher, Method::GET, whole(JAR, PIECE)).await, PIECE);
        assert_eq!(sent(&launcher, Method::GET, whole(JAR, 500)).await, 500);
        // so does anything that would be left with half a file
        for other in [
            asking("Mozilla/5.0", Some("10.0.0.1")),
            asking("Nexira/2.6.0", Some("10.0.0.2")),
            asking("Nexira/2.6.0", None),
        ] {
            assert_eq!(sent(&other, Method::GET, whole(JAR, big)).await, big);
        }
        assert_eq!(sent(&launcher, Method::HEAD, whole(JAR, big)).await, big);
        // and text, which the router is about to compress
        for text in [
            "text/plain; charset=utf-8",
            "application/json",
            "image/svg+xml",
        ] {
            assert_eq!(sent(&launcher, Method::GET, whole(text, big)).await, big);
        }
    }

    /// Over a real socket, because what matters is how the connection ends: the
    /// whole length declared, one piece delivered, then closed.
    #[tokio::test]
    async fn a_file_is_whole_again_after_enough_pieces() {
        let file: Vec<u8> = (0..PIECE * 3 + 100).map(|n| (n % 251) as u8).collect();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.jar");
        std::fs::write(&path, &file).unwrap();
        let lines = Arc::new(marked_cut("10.0.0.1"));
        let app = Router::new().route(
            "/a.jar",
            get(move |method: Method, headers: HeaderMap| async move {
                let resp = super::super::public::serve_file(
                    &method,
                    &headers,
                    &path,
                    "application/java-archive",
                )
                .await
                .unwrap();
                lines.send(&method, &headers, &path, resp)
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });

        let (mut got, mut pieces) = (Vec::new(), 0);
        while got.len() < file.len() {
            let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
            let have = got.len();
            let ask = format!(
                "GET /a.jar HTTP/1.1\r\nHost: m\r\nUser-Agent: Nexira/2.6.0\r\n\
                 X-Real-IP: 10.0.0.1\r\nRange: bytes={have}-\r\nConnection: close\r\n\r\n"
            );
            conn.write_all(ask.as_bytes()).await.unwrap();
            let mut answer = Vec::new();
            conn.read_to_end(&mut answer).await.unwrap();
            let body = answer.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            let head = String::from_utf8_lossy(&answer[..body]).to_lowercase();
            assert!(head.starts_with("http/1.1 206"), "{head}");
            let owed = format!("content-length: {}\r\n", file.len() - have);
            assert!(head.contains(&owed), "{head}");
            assert!(answer.len() - body <= PIECE);
            got.extend_from_slice(&answer[body..]);
            pieces += 1;
            assert!(pieces <= 4, "no progress");
        }
        assert_eq!((got == file, pieces), (true, 4));
    }
}
