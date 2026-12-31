//! Hands a film over to ffmpeg, which only reads from files and addresses. This server can only be reached from this
//! computer, knows a single address that nobody can guess, and goes away together with the film.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::windows::io::AsRawSocket;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use dz_engine::streams::lock;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Security::Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG};
use windows::Win32::System::IO::CancelIoEx;

use crate::stream::{stopped, Source};

pub struct Server {
    shared: Arc<Shared>,
    port: u16,
    listener: Option<JoinHandle<()>>,
}

struct Shared {
    source: Arc<dyn Source>,
    /// Behind the slash.
    path: String,
    /// Other films at the same door, each with an address of its own.
    others: Vec<(String, Arc<dyn Source>)>,
    stop: AtomicBool,
    open: Mutex<Vec<Arc<Guest>>>,
    /// So many bytes were handed out.
    served: AtomicU64,
    /// So often, the film could not be read.
    failures: AtomicU64,
}

struct Guest {
    stream: TcpStream,
    /// This one has to go, and nobody else.
    stop: AtomicBool,
    /// What he wants is not there yet.
    is_waiting: AtomicBool,
}

impl Guest {
    fn send_away(&self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.stream.shutdown(Shutdown::Both);
        // That only counts for what comes next. Somebody may be waiting already.
        let _ = unsafe { CancelIoEx(HANDLE(self.stream.as_raw_socket() as _), None) };
    }
}

/// A film and the subtitles in it do not need more at the same time.
const MOST_GUESTS: usize = 32;
/// Whoever wants to have something says so at once, and listens to the answer.
const POLITE: Duration = Duration::from_secs(10);

impl Server {
    /// Of the name, only the ending gets into the address. Everybody can see which programs run with which words.
    pub fn start(source: Arc<dyn Source>, name: &str) -> io::Result<Server> {
        Server::open(source, address_of(name)?, Vec::new())
    }

    /// Several films at once. [`Server::addresses`] has them in the same order.
    pub fn start_many(films: Vec<(Arc<dyn Source>, String)>) -> io::Result<Server> {
        let mut films = films.into_iter().map(|(source, name)| Ok((address_of(&name)?, source))).collect::<io::Result<Vec<_>>>()?.into_iter();
        let (path, source) = films.next().ok_or(io::ErrorKind::InvalidInput)?;
        Server::open(source, path, films.collect())
    }

    fn open(source: Arc<dyn Source>, path: String, others: Vec<(String, Arc<dyn Source>)>) -> io::Result<Server> {
        let door = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = door.local_addr()?.port();
        let shared = Arc::new(Shared {
            source,
            path,
            others,
            stop: AtomicBool::new(false),
            open: Mutex::default(),
            served: AtomicU64::new(0),
            failures: AtomicU64::new(0),
        });
        let own = shared.clone();
        let listener = std::thread::spawn(move || {
            for guest in door.incoming() {
                if own.stop.load(Ordering::Acquire) {
                    break;
                }
                let Some(guest) = guest.ok().and_then(|guest| own.let_in(guest)) else { continue };
                let shared = own.clone();
                std::thread::spawn(move || shared.welcome(&guest));
            }
        });
        Ok(Server { shared, port, listener: Some(listener) })
    }

    pub fn address(&self) -> String {
        self.address_with(&self.shared.path)
    }

    pub fn addresses(&self) -> Vec<String> {
        std::iter::once(&self.shared.path).chain(self.shared.others.iter().map(|(path, _)| path)).map(|path| self.address_with(path)).collect()
    }

    fn address_with(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}/{path}", self.port)
    }

    /// How much it has handed out so far. As long as that changes, somebody is at work.
    pub fn served(&self) -> u64 {
        self.shared.served.load(Ordering::Relaxed)
    }

    /// How often somebody did not get what is a part of the film. ffmpeg takes that for the end.
    pub fn failures(&self) -> u64 {
        self.shared.failures.load(Ordering::Acquire)
    }
}

/// What stands behind the slash: something that nobody can guess, and the ending of the name.
fn address_of(name: &str) -> io::Result<String> {
    let mut token = [0; 16];
    unsafe { BCryptGenRandom(None, &mut token, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }.ok()?;
    let token: String = token.iter().map(|b| format!("{b:02x}")).collect();
    let ending = name.rsplit_once('.').map(|(_, e)| e).filter(|e| (1..=5).contains(&e.len()) && e.bytes().all(|b| b.is_ascii_alphanumeric()));
    Ok(format!("{token}/film.{}", ending.unwrap_or("bin")))
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        for guest in lock(&self.shared.open).drain(..) {
            guest.send_away();
        }
        // The listener only looks up when somebody comes.
        if TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, self.port).into(), Duration::from_secs(1)).is_ok() {
            let _ = self.listener.take().map(JoinHandle::join);
        }
    }
}

/// What somebody wants to have.
#[derive(Debug, PartialEq)]
struct Request {
    path: String,
    only_head: bool,
    range: Option<Range>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Range {
    /// Until the end, if nothing is said about it. The last byte is part of it.
    From(u64, Option<u64>),
    Last(u64),
}

impl Range {
    /// The first byte and the one after the last. `None` if there is nothing there.
    fn within(self, size: u64) -> Option<(u64, u64)> {
        let (from, to) = match self {
            Range::From(from, last) => (from, last.map_or(size, |l| l.saturating_add(1).min(size))),
            Range::Last(count) => (size.saturating_sub(count), size),
        };
        (from < to).then_some((from, to))
    }
}

fn read_request(head: &str) -> Option<Request> {
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let only_head = match first.next()? {
        "GET" => false,
        "HEAD" => true,
        _ => return None,
    };
    let path = first.next()?.strip_prefix('/')?.to_string();
    first.next()?.strip_prefix("HTTP/1.")?;
    let range = lines.filter_map(|l| l.split_once(':')).find(|(name, _)| name.eq_ignore_ascii_case("range")).and_then(|(_, value)| {
        let (from, last) = value.trim().strip_prefix("bytes=")?.split_once('-')?;
        if from.is_empty() {
            return last.parse().ok().map(Range::Last);
        }
        let last = if last.is_empty() { None } else { Some(last.parse().ok()?) };
        Some(Range::From(from.parse().ok()?, last))
    });
    Some(Request { path, only_head, range })
}

impl Shared {
    /// `None` if there are too many already. Whoever has gone to another place in a film that is still being unpacked may
    /// have left somebody behind who goes on waiting there, and the first of those makes room.
    fn let_in(&self, stream: TcpStream) -> Option<Arc<Guest>> {
        let mut open = lock(&self.open);
        if open.len() >= MOST_GUESTS * (1 + self.others.len()) {
            let oldest = open.iter().position(|guest| guest.is_waiting.load(Ordering::Acquire))?;
            open.remove(oldest).send_away();
        }
        let guest = Arc::new(Guest { stream, stop: AtomicBool::new(false), is_waiting: AtomicBool::new(false) });
        open.push(guest.clone());
        Some(guest)
    }

    fn welcome(&self, guest: &Arc<Guest>) {
        // Whoever comes at the last moment is not told to go.
        if !self.stop.load(Ordering::Acquire) {
            let _ = self.serve(guest);
        }
        let _ = guest.stream.shutdown(Shutdown::Both);
        lock(&self.open).retain(|other| !Arc::ptr_eq(other, guest));
    }

    fn serve(&self, own: &Guest) -> io::Result<()> {
        let mut guest = &own.stream;
        guest.set_read_timeout(Some(POLITE))?;
        guest.set_write_timeout(Some(POLITE))?;
        guest.set_nodelay(true)?;
        let (mut head, mut part) = (Vec::new(), [0; 2048]);
        let end = loop {
            if let Some(end) = head.windows(4).position(|w| w == b"\r\n\r\n") {
                break end;
            }
            let n = guest.read(&mut part)?;
            if n == 0 || head.len() > 16 << 10 {
                return Ok(());
            }
            head.extend_from_slice(&part[..n]);
        };
        let answer = |status: &str, more: &str| format!("HTTP/1.1 {status}\r\nConnection: close\r\n{more}\r\n");
        let nothing = "Content-Length: 0\r\n";
        let Some(request) = std::str::from_utf8(&head[..end]).ok().and_then(read_request) else {
            return guest.write_all(answer("400 Bad Request", nothing).as_bytes());
        };
        let source = if request.path == self.path { Some(&self.source) } else { self.others.iter().find(|(path, _)| *path == request.path).map(|(_, source)| source) };
        let Some(source) = source else {
            return guest.write_all(answer("403 Forbidden", nothing).as_bytes());
        };
        // Without a size, everything comes from the beginning until there is no more.
        let kind = "Content-Type: application/octet-stream\r\n";
        let (status, more, from, to) = match (source.size(), request.range) {
            (None, _) => ("200 OK", kind.to_string(), 0, u64::MAX),
            (Some(size), None) => ("200 OK", format!("{kind}Accept-Ranges: bytes\r\nContent-Length: {size}\r\n"), 0, size),
            (Some(size), Some(range)) => match range.within(size) {
                Some((from, to)) => {
                    let place = format!("Content-Range: bytes {from}-{}/{size}\r\nContent-Length: {}\r\n", to - 1, to - from);
                    ("206 Partial Content", format!("{kind}Accept-Ranges: bytes\r\n{place}"), from, to)
                }
                None => {
                    let place = format!("Content-Range: bytes */{size}\r\n{nothing}");
                    return guest.write_all(answer("416 Range Not Satisfiable", &place).as_bytes());
                }
            },
        };
        guest.write_all(answer(status, &more).as_bytes())?;
        if request.only_head {
            return Ok(());
        }
        // While the film stands still, ffmpeg takes nothing for as long as somebody likes. He is only sent away with everybody
        // else in the end.
        guest.set_write_timeout(None)?;
        // At first in small pieces: ffmpeg often looks at something and goes on somewhere else.
        let (mut at, mut data) = (from, vec![0; 256 << 10]);
        let mut piece = 32 << 10;
        while at < to {
            let wanted = (to - at).min(piece as u64) as usize;
            own.is_waiting.store(true, Ordering::Release);
            let read = source.read_at(&mut data[..wanted], at, &own.stop);
            own.is_waiting.store(false, Ordering::Release);
            if self.stop.load(Ordering::Acquire) || own.stop.load(Ordering::Acquire) {
                return Err(stopped());
            }
            if read.is_err() || matches!(read, Ok(0)) && to < u64::MAX {
                self.failures.fetch_add(1, Ordering::AcqRel);
            }
            let n = read?;
            if n == 0 {
                break;
            }
            guest.write_all(&data[..n])?;
            self.served.fetch_add(n as u64, Ordering::Relaxed);
            at += n as u64;
            piece = (piece * 2).min(data.len());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    use crate::stream::HEARS_AFTER;

    fn ask(server: &Server, path: &str, more: &str) -> (String, Vec<u8>) {
        let mut guest = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port)).unwrap();
        guest.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n{more}\r\n").as_bytes()).unwrap();
        let mut all = Vec::new();
        guest.read_to_end(&mut all).unwrap();
        let end = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        (String::from_utf8(all[..end].to_vec()).unwrap(), all[end + 4..].to_vec())
    }

    #[test]
    fn the_server_hands_out_what_was_asked_for() {
        let film = crate::stream::tests::film(700_000);
        let server = Server::start(Arc::new(film.clone()), "도봉산.이야기.MKV").unwrap();
        let path = format!("/{}", server.shared.path);
        assert!(server.address().ends_with("/film.MKV") && path.len() == 1 + 32 + 9 && !server.address().contains("도봉산"));
        let has = |head: &str, line: &str| assert!(head.split("\r\n").any(|l| l == line), "{line} in\n{head}");

        let (head, body) = ask(&server, &path, "");
        has(&head, "HTTP/1.1 200 OK");
        has(&head, "Content-Length: 700000");
        assert!(body == film);
        let (head, body) = ask(&server, &path, "Range: bytes=1000-1999\r\n");
        has(&head, "HTTP/1.1 206 Partial Content");
        has(&head, "Content-Range: bytes 1000-1999/700000");
        assert!(body == film[1000..2000]);
        // Until the end, and only the end.
        let (head, body) = ask(&server, &path, "RANGE: bytes=699990-\r\n");
        has(&head, "Content-Range: bytes 699990-699999/700000");
        assert!(body == film[699_990..]);
        assert!(ask(&server, &path, "Range: bytes=-5\r\n").1 == film[699_995..]);
        assert!(ask(&server, &path, "Range: bytes=699999-9999999\r\n").1 == film[699_999..]);
        let (head, body) = ask(&server, &path, "Range: bytes=700000-\r\n");
        has(&head, "HTTP/1.1 416 Range Not Satisfiable");
        has(&head, "Content-Range: bytes */700000");
        assert!(body.is_empty());

        // Whoever does not know the address gets nothing.
        for wrong in ["/", "/film.MKV", "/00000000000000000000000000000000/film.MKV", &path[..path.len() - 1], &format!("{path}x"), &path.replace("film", "Film")] {
            let (head, body) = ask(&server, wrong, "Range: bytes=0-\r\n");
            has(&head, "HTTP/1.1 403 Forbidden");
            assert!(body.is_empty());
        }
        // No two films have the same.
        assert_ne!(Server::start(Arc::new(film), "a.mkv").unwrap().shared.path, server.shared.path);
    }

    #[test]
    fn several_films_have_one_door() {
        let films = [700, 90_000, 5].map(crate::stream::tests::film);
        let named = films.iter().zip(["a.mp4", "b.MKV", "이름 없음"]).map(|(film, name)| (Arc::new(film.clone()) as Arc<dyn Source>, name.to_string()));
        let server = Server::start_many(named.collect()).unwrap();
        let addresses = server.addresses();
        assert_eq!((addresses.len(), &addresses[0]), (3, &server.address()));
        let door = format!("http://127.0.0.1:{}", server.port);
        for ((address, film), ending) in addresses.iter().zip(&films).zip([".mp4", ".MKV", ".bin"]) {
            let path = address.strip_prefix(&door).unwrap();
            assert!(address.ends_with(ending) && ask(&server, path, "").1 == *film);
            assert!(ask(&server, path, "Range: bytes=2-3\r\n").1 == film[2..4]);
            assert!(ask(&server, &format!("{path}x"), "").0.starts_with("HTTP/1.1 403 "));
        }
        assert!(addresses[0] != addresses[1] && Server::start_many(Vec::new()).is_err());
    }

    #[test]
    fn requests() {
        let read = |first: &str, more: &str| read_request(&format!("{first}\r\nUser-Agent: Lavf\r\n{more}"));
        let request = |range| Some(Request { path: "a/b".into(), only_head: false, range });
        assert_eq!(read("GET /a/b HTTP/1.1", "Range: bytes=0-"), request(Some(Range::From(0, None))));
        assert_eq!(read("GET /a/b HTTP/1.0", "range:bytes=5-9"), request(Some(Range::From(5, Some(9)))));
        // What is not understood does not count.
        for odd in ["Range: bytes=", "Range: bytes=a-", "Range: bytes=1-x", "Range: pages=1-2", "Range: bytes=-1-", ""] {
            assert_eq!(read("GET /a/b HTTP/1.1", odd), request(None), "{odd}");
        }
        assert!(read("HEAD /a/b HTTP/1.1", "").unwrap().only_head);
        for wrong in ["POST /a/b HTTP/1.1", "GET a/b HTTP/1.1", "GET /a/b", "GET", "", "\u{1}\u{2}"] {
            assert_eq!(read(wrong, ""), None, "{wrong}");
        }
    }

    #[test]
    fn the_server_goes_away_with_the_film() {
        /// Has nothing yet.
        struct Coming;
        impl Source for Coming {
            fn size(&self) -> Option<u64> {
                Some(1 << 40)
            }
            fn read_at(&self, buffer: &mut [u8], at: u64, stop: &AtomicBool) -> io::Result<usize> {
                while at > 100_000 && !stop.load(Ordering::Acquire) {
                    std::thread::sleep(HEARS_AFTER);
                }
                Ok(buffer.len())
            }
        }
        let close = || {
            let source = Arc::new(Coming);
            let server = Server::start(source.clone(), "a.mkv").unwrap();
            let (address, path) = ((Ipv4Addr::LOCALHOST, server.port), server.shared.path.clone());
            // One waits for the server, one does not take what it gets, and one says nothing.
            let mut guests: Vec<TcpStream> = (0..3).map(|_| TcpStream::connect(address).unwrap()).collect();
            for (guest, range) in guests.iter_mut().zip(["200000-", "0-"]) {
                guest.write_all(format!("GET /{path} HTTP/1.1\r\nRange: bytes={range}\r\n\r\n").as_bytes()).unwrap();
            }
            std::thread::sleep(Duration::from_millis(50));
            let began = Instant::now();
            drop(server);
            let took = began.elapsed();
            for guest in &mut guests {
                guest.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let ended = guest.read_to_end(&mut Vec::new());
                assert!(ended.is_ok() || ended.is_err_and(|e| e.kind() != io::ErrorKind::TimedOut && e.kind() != io::ErrorKind::WouldBlock));
            }
            assert!(TcpStream::connect_timeout(&address.into(), Duration::from_millis(300)).is_err());
            let began = Instant::now();
            while Arc::strong_count(&source) > 1 {
                assert!(began.elapsed() < Duration::from_secs(5));
                std::thread::sleep(Duration::from_millis(5));
            }
            took
        };
        // Other tests may keep the computer busy at one moment, but not each time.
        let mut times = vec![close()];
        while times[times.len() - 1] >= Duration::from_millis(500) {
            assert!(times.len() < 5, "{times:?}");
            times.push(close());
        }
    }

    #[test]
    fn there_is_only_room_for_so_many_guests() {
        /// The second half never comes, and what lies at the very end cannot be read.
        struct Half;
        impl Source for Half {
            fn size(&self) -> Option<u64> {
                Some(2000)
            }
            fn read_at(&self, buffer: &mut [u8], at: u64, stop: &AtomicBool) -> io::Result<usize> {
                if at >= 1990 {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                while at >= 1000 && !stop.load(Ordering::Acquire) {
                    std::thread::sleep(HEARS_AFTER);
                }
                Ok(buffer.len())
            }
        }
        let server = Server::start(Arc::new(Half), "a.mkv").unwrap();
        let path = format!("/{}", server.shared.path);
        let come = |range: &str| {
            let mut guest = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port)).unwrap();
            guest.write_all(format!("GET {path} HTTP/1.1\r\nRange: bytes={range}\r\n\r\n").as_bytes()).unwrap();
            guest
        };
        let waiting = || lock(&server.shared.open).iter().filter(|g| g.is_waiting.load(Ordering::Acquire)).count();
        let until = |what: &dyn Fn() -> bool| {
            let began = Instant::now();
            while !what() {
                assert!(began.elapsed() < Duration::from_secs(5));
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let mut guests = Vec::new();
        for i in 0..MOST_GUESTS {
            guests.push(come("1000-1500"));
            until(&|| waiting() == i + 1);
        }
        // One more takes the place of the first one, who hears of it, and nobody else has to go.
        assert!(ask(&server, &path, "Range: bytes=0-99\r\n").1.len() == 100);
        until(&|| waiting() == MOST_GUESTS - 1 && lock(&server.shared.open).len() == MOST_GUESTS - 1);
        guests[0].set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let ended = guests[0].read_to_end(&mut Vec::new());
        assert!(ended.is_ok() || ended.is_err_and(|e| e.kind() != io::ErrorKind::TimedOut && e.kind() != io::ErrorKind::WouldBlock));
        assert_eq!((server.served(), server.failures()), (100, 0));
        // It is known when something could not be read.
        assert!(ask(&server, &path, "Range: bytes=1995-\r\n").1.is_empty());
        until(&|| server.failures() == 1);
    }
}
