//! A small HTTP proxy that notes which hosts the command talks to. It passes encrypted traffic on
//! as it is. If the environment names a proxy already, it goes through that one.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Host {
    pub name: String,
    pub bytes: u64,
}

pub struct Proxy {
    pub port: u16,
    hosts: Arc<Mutex<Vec<Host>>>,
}

struct Upstream {
    address: String,
    login: Option<String>,
}

impl Proxy {
    /// `upstream` is the proxy the environment names. None if that is one we cannot talk to.
    pub fn start(upstream: Option<&str>) -> Option<Proxy> {
        let upstream = match upstream {
            Some(url) => Some(parse_upstream(url)?),
            None => None,
        };
        let listener = TcpListener::bind("127.0.0.1:0").ok()?;
        let port = listener.local_addr().ok()?.port();
        let hosts = Arc::new(Mutex::new(Vec::new()));
        let (shared, upstream) = (hosts.clone(), Arc::new(upstream));
        thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let (hosts, upstream) = (shared.clone(), upstream.clone());
                thread::spawn(move || {
                    let _ = serve(client, upstream.as_ref().as_ref(), &hosts);
                });
            }
        });
        Some(Proxy { port, hosts })
    }

    pub fn hosts(&self) -> Vec<Host> {
        self.hosts.lock().unwrap().clone()
    }
}

fn serve(mut client: TcpStream, up: Option<&Upstream>, hosts: &Mutex<Vec<Host>>) -> io::Result<()> {
    let (head, body) = read_head(&mut client)?;
    let Some(request) = Request::parse(&head) else {
        return client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
    };
    let index = {
        let mut hosts = hosts.lock().unwrap();
        let known = hosts.iter().position(|h| h.name == request.host);
        known.unwrap_or_else(|| {
            hosts.push(Host { name: request.host.clone(), bytes: 0 });
            hosts.len() - 1
        })
    };
    let address = up.map_or(format!("{}:{}", request.host, request.port), |u| u.address.clone());
    let Ok(mut server) = connect(&address) else {
        return client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n");
    };
    match up {
        Some(up) => server.write_all(request.head(true, up.login.as_deref()).as_bytes())?,
        None if request.tunnel => client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?,
        None => server.write_all(request.head(false, None).as_bytes())?,
    }
    server.write_all(&body)?;

    let (mut from, mut to) = (client.try_clone()?, server.try_clone()?);
    let sending = thread::spawn(move || {
        let _ = io::copy(&mut from, &mut to);
        let _ = to.shutdown(Shutdown::Write);
    });
    let mut buf = vec![0; 64 * 1024];
    while let Ok(n @ 1..) = server.read(&mut buf) {
        hosts.lock().unwrap()[index].bytes += n as u64;
        if client.write_all(&buf[..n]).is_err() {
            break;
        }
    }
    let _ = client.shutdown(Shutdown::Both);
    let _ = server.shutdown(Shutdown::Both);
    let _ = sending.join();
    Ok(())
}

fn connect(address: &str) -> io::Result<TcpStream> {
    let mut last = io::Error::other("no address");
    for address in address.to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, Duration::from_secs(10)) {
            Ok(stream) => return Ok(stream),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Everything up to the empty line, and what came after it.
fn read_head(client: &mut TcpStream) -> io::Result<(String, Vec<u8>)> {
    let (mut data, mut buf) = (Vec::new(), [0; 4096]);
    loop {
        let n = client.read(&mut buf)?;
        if n == 0 || data.len() > 64 * 1024 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        data.extend_from_slice(&buf[..n]);
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let body = data.split_off(end + 4);
            return Ok((String::from_utf8_lossy(&data).into_owned(), body));
        }
    }
}

struct Request<'a> {
    method: &'a str,
    target: &'a str,
    /// The path to ask the server itself for.
    path: String,
    host: String,
    port: u16,
    tunnel: bool,
    headers: Vec<&'a str>,
}

impl<'a> Request<'a> {
    fn parse(head: &'a str) -> Option<Request<'a>> {
        let mut lines = head.split("\r\n");
        let mut words = lines.next()?.split(' ');
        let (method, target) = (words.next()?, words.next()?);
        let tunnel = method == "CONNECT";
        let rest = if tunnel { target } else { target.strip_prefix("http://")? };
        let slash = rest.find('/').unwrap_or(rest.len());
        let (authority, path) = rest.split_at(slash);
        let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
        let default = if tunnel { 443 } else { 80 };
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if !port.ends_with(']') => (host, port.parse().ok()?),
            _ => (authority, default),
        };
        // One request per connection, or later ones would pass unnoticed.
        let ours = ["connection:", "proxy-connection:", "proxy-authorization:"];
        let kept = |l: &&str| {
            let l = l.to_ascii_lowercase();
            !l.is_empty() && !ours.iter().any(|o| l.starts_with(o))
        };
        Some(Request {
            method,
            target,
            path: if path.is_empty() { "/".into() } else { path.into() },
            host: host.trim_matches(['[', ']']).to_ascii_lowercase(),
            port,
            tunnel,
            headers: lines.filter(kept).collect(),
        })
    }

    fn head(&self, for_proxy: bool, login: Option<&str>) -> String {
        let target = if for_proxy { self.target } else { &self.path };
        let mut head = format!("{} {target} HTTP/1.1\r\n", self.method);
        for header in &self.headers {
            head += &format!("{header}\r\n");
        }
        if !self.tunnel {
            head += "Connection: close\r\n";
        }
        if let Some(login) = login {
            head += &format!("Proxy-Authorization: Basic {login}\r\n");
        }
        head + "\r\n"
    }
}

fn parse_upstream(url: &str) -> Option<Upstream> {
    let rest = match url.split_once("://") {
        Some(("http", rest)) => rest,
        Some(_) => return None,
        None => url,
    };
    let rest = rest.split('/').next()?;
    let (login, address) = match rest.rsplit_once('@') {
        Some((login, address)) => (Some(base64(&percent_decode(login))), address),
        None => (None, rest),
    };
    let has_port = address.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok());
    let address = if has_port { address.to_string() } else { format!("{address}:80") };
    Some(Upstream { address, login })
}

fn percent_decode(text: &str) -> Vec<u8> {
    let (bytes, mut out, mut i) = (text.as_bytes(), Vec::new(), 0);
    while i < bytes.len() {
        let hex = bytes.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok());
        match hex.and_then(|h| u8::from_str_radix(h, 16).ok()).filter(|_| bytes[i] == b'%') {
            Some(byte) => (out.push(byte), i += 3),
            None => (out.push(bytes[i]), i += 1),
        };
    }
    out
}

fn base64(data: &[u8]) -> String {
    const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let n = chunk.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - chunk.len()));
        for i in 0..4 {
            let c = ABC[(n >> (18 - 6 * i) & 63) as usize] as char;
            out.push(if i <= chunk.len() { c } else { '=' });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_pads() {
        let all = ["", "f", "fo", "foo", "foob"].map(|s| base64(s.as_bytes()));
        assert_eq!(all, ["", "Zg==", "Zm8=", "Zm9v", "Zm9vYg=="]);
    }

    #[test]
    fn upstream_addresses() {
        let up = parse_upstream("http://me:p%40ss@proxy.example:8080/").unwrap();
        assert_eq!(up.address, "proxy.example:8080");
        assert_eq!(up.login.unwrap(), base64(b"me:p@ss"));
        assert_eq!(parse_upstream("127.0.0.1:12").unwrap().address, "127.0.0.1:12");
        assert!(parse_upstream("socks5://127.0.0.1:1080").is_none());
    }

    #[test]
    fn plain_requests_are_rewritten_for_the_server() {
        let head =
            "GET http://Example.com:81/a?b HTTP/1.1\r\nHost: example.com\r\nProxy-Connection: Keep-Alive\r\n\r\n";
        let request = Request::parse(head).unwrap();
        assert_eq!((&*request.host, request.port, request.tunnel), ("example.com", 81, false));
        assert_eq!(request.head(false, None), "GET /a?b HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n");
    }

    #[test]
    fn passes_requests_on_and_counts() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        thread::spawn(move || {
            let (mut s, _) = server.accept().unwrap();
            read_head(&mut s).unwrap();
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi").unwrap();
        });
        let proxy = Proxy::start(None).unwrap();
        let mut client = TcpStream::connect(("127.0.0.1", proxy.port)).unwrap();
        write!(client, "GET http://127.0.0.1:{port}/ HTTP/1.1\r\n\r\n").unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        assert!(answer.ends_with("hi"));
        let hosts = proxy.hosts();
        assert_eq!((&*hosts[0].name, hosts[0].bytes), ("127.0.0.1", answer.len() as u64));
    }
}
