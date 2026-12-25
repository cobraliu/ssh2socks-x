//! A local HTTP proxy in front of a SOCKS5 proxy (the tunnel's `ssh -D`),
//! for programs that only speak HTTP proxy.
//!
//! `CONNECT host:port` becomes a SOCKS CONNECT and then a plain byte pipe.
//! Any other request must name its target in the request line
//! (`GET http://host/path`); it is sent on in origin form with
//! `Connection: close`, so one client connection carries one request and
//! never has to be re-pointed at another server.

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

use crate::probe::socks5_connect;

/// A request head larger than this is refused.
const MAX_HEAD: usize = 64 * 1024;

/// Serve until the task is dropped; open connections go down with it.
pub async fn serve(listener: TcpListener, socks_port: u16) {
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((sock, _)) => {
                    clients.spawn(async move {
                        let _ = handle(sock, socks_port).await;
                    });
                }
                // Out of file descriptors and the like: don't spin.
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
            },
            Some(_) = clients.join_next() => {}
        }
    }
}

/// Where a request goes and what to send there first.
#[derive(Debug, PartialEq)]
struct Plan {
    host: String,
    port: u16,
    /// `None` for CONNECT; otherwise the rewritten request head.
    head: Option<Vec<u8>>,
}

fn split_host_port(authority: &str, default_port: Option<u16>) -> Option<(String, u16)> {
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (host, after) = v6.split_once(']')?;
        (host, after.strip_prefix(':'))
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    let port = match port {
        Some(p) => p.parse().ok()?,
        None => default_port?,
    };
    (!host.is_empty() && port != 0).then(|| (host.to_string(), port))
}

/// `head` is the request line and headers, without the final blank line.
fn plan(head: &str) -> Option<Plan> {
    let mut lines = head.split("\r\n");
    let mut request = lines.next()?.split(' ');
    let (method, target, version) = (request.next()?, request.next()?, request.next()?);
    if request.next().is_some() || !version.starts_with("HTTP/1.") {
        return None;
    }
    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = split_host_port(target, None)?;
        return Some(Plan {
            host,
            port,
            head: None,
        });
    }
    let scheme = target.get(..7)?;
    if !scheme.eq_ignore_ascii_case("http://") {
        return None;
    }
    let rest = &target[7..];
    let (authority, path) = match rest.find(['/', '?']) {
        Some(i) if rest[i..].starts_with('/') => (&rest[..i], rest[i..].to_string()),
        Some(i) => (&rest[..i], format!("/{}", &rest[i..])),
        None => (rest, "/".to_string()),
    };
    // No credentials in the URL: `user@host` is not a host.
    let authority = authority.rsplit('@').next()?;
    let (host, port) = split_host_port(authority, Some(80))?;
    let mut out = format!("{method} {path} {version}\r\n");
    let mut has_host = false;
    for line in lines {
        let name = line.split(':').next().unwrap_or("").trim();
        // Hop-by-hop headers are ours to answer, not the server's.
        if [
            "proxy-connection",
            "proxy-authorization",
            "connection",
            "keep-alive",
        ]
        .iter()
        .any(|h| name.eq_ignore_ascii_case(h))
        {
            continue;
        }
        has_host |= name.eq_ignore_ascii_case("host");
        out.push_str(line);
        out.push_str("\r\n");
    }
    if !has_host {
        out.push_str(&format!("Host: {authority}\r\n"));
    }
    out.push_str("Connection: close\r\n\r\n");
    Some(Plan {
        host,
        port,
        head: Some(out.into_bytes()),
    })
}

async fn refuse(sock: &mut TcpStream, status: &str, message: &str) -> std::io::Result<()> {
    let body = format!("{message}\n");
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    sock.write_all(reply.as_bytes()).await
}

async fn handle(mut client: TcpStream, socks_port: u16) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(2048);
    let head_end = loop {
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        if buf.len() > MAX_HEAD {
            return refuse(&mut client, "431 Request Header Fields Too Large", "").await;
        }
        if client.read_buf(&mut buf).await? == 0 {
            return Ok(());
        }
    };
    let plan = std::str::from_utf8(&buf[..head_end]).ok().and_then(plan);
    let Some(plan) = plan else {
        let message = tr!(
            "这是一个 HTTP 代理：请在程序的代理设置里填写本地址，而不是直接访问。",
            "This is an HTTP proxy: enter this address in a program's proxy settings instead of opening it."
        );
        return refuse(&mut client, "400 Bad Request", &message).await;
    };
    let mut server = match socks5_connect(socks_port, &plan.host, plan.port).await {
        Ok(server) => server,
        Err(e) => return refuse(&mut client, "502 Bad Gateway", &e).await,
    };
    // Whatever the client sent after the head (a body, a TLS hello).
    let extra = &buf[head_end + 4..];
    match plan.head {
        Some(head) => server.write_all(&head).await?,
        None => {
            client
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .await?
        }
    }
    server.write_all(extra).await?;
    tokio::io::copy_bidirectional(&mut client, &mut server).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_connect() {
        assert_eq!(
            plan("CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443"),
            Some(Plan {
                host: "example.com".into(),
                port: 443,
                head: None
            })
        );
        let v6 = plan("CONNECT [::1]:8443 HTTP/1.1").unwrap();
        assert_eq!((v6.host.as_str(), v6.port), ("::1", 8443));
        assert_eq!(plan("CONNECT example.com HTTP/1.1"), None);
    }

    #[test]
    fn rewrites_plain_requests() {
        let p = plan(
            "GET http://example.com:8080/a?b=1 HTTP/1.1\r\nHost: example.com:8080\r\n\
             Proxy-Connection: keep-alive\r\nProxy-Authorization: Basic eDp5\r\nAccept: */*",
        )
        .unwrap();
        assert_eq!((p.host.as_str(), p.port), ("example.com", 8080));
        assert_eq!(
            String::from_utf8(p.head.unwrap()).unwrap(),
            "GET /a?b=1 HTTP/1.1\r\nHost: example.com:8080\r\nAccept: */*\r\nConnection: close\r\n\r\n"
        );
        let bare = plan("GET http://example.com HTTP/1.0").unwrap();
        assert_eq!(bare.port, 80);
        assert_eq!(
            String::from_utf8(bare.head.unwrap()).unwrap(),
            "GET / HTTP/1.0\r\nHost: example.com\r\nConnection: close\r\n\r\n"
        );
    }

    #[test]
    fn refuses_what_is_not_a_proxy_request() {
        assert_eq!(plan("GET / HTTP/1.1\r\nHost: 127.0.0.1:8118"), None);
        assert_eq!(plan("GET https://example.com/ HTTP/1.1"), None);
        assert_eq!(plan("GET http://example.com/ HTTP/2"), None);
        assert_eq!(plan("garbage"), None);
    }

    /// A SOCKS5 server that connects wherever it is asked to.
    async fn fake_socks() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut greeting = [0u8; 3];
                    sock.read_exact(&mut greeting).await.ok()?;
                    sock.write_all(&[5, 0]).await.ok()?;
                    let mut header = [0u8; 5];
                    sock.read_exact(&mut header).await.ok()?;
                    let mut rest = vec![0u8; header[4] as usize + 2];
                    sock.read_exact(&mut rest).await.ok()?;
                    let (host, port) = rest.split_at(header[4] as usize);
                    let host = String::from_utf8(host.to_vec()).ok()?;
                    let port = u16::from_be_bytes([port[0], port[1]]);
                    let Ok(mut target) = TcpStream::connect((host.as_str(), port)).await else {
                        sock.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await.ok()?;
                        return None;
                    };
                    sock.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.ok()?;
                    tokio::io::copy_bidirectional(&mut sock, &mut target)
                        .await
                        .ok()?;
                    Some(())
                });
            }
        });
        port
    }

    /// Answers every connection with what it received, in a 200 response.
    async fn echo_http() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    while !buf.ends_with(b"END") {
                        if sock.read_buf(&mut buf).await.unwrap_or(0) == 0 {
                            return;
                        }
                    }
                    let reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", buf.len());
                    let _ = sock.write_all(reply.as_bytes()).await;
                    let _ = sock.write_all(&buf).await;
                });
            }
        });
        port
    }

    async fn proxy() -> (u16, tokio::task::JoinHandle<()>) {
        let socks = fake_socks().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        (port, tokio::spawn(serve(listener, socks)))
    }

    async fn exchange(port: u16, request: &str) -> String {
        let mut sock = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        sock.write_all(request.as_bytes()).await.unwrap();
        let mut reply = Vec::new();
        let read = sock.read_to_end(&mut reply);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), read).await;
        String::from_utf8_lossy(&reply).into_owned()
    }

    #[tokio::test]
    async fn forwards_a_plain_request_with_its_body() {
        let target = echo_http().await;
        let (port, _server) = proxy().await;
        let reply = exchange(
            port,
            &format!(
                "POST http://127.0.0.1:{target}/x HTTP/1.1\r\nHost: 127.0.0.1:{target}\r\n\
                 Proxy-Connection: keep-alive\r\nContent-Length: 7\r\n\r\nbodyEND"
            ),
        )
        .await;
        assert!(reply.starts_with("HTTP/1.1 200 OK"), "{reply}");
        assert!(reply.contains("POST /x HTTP/1.1\r\n"), "{reply}");
        assert!(reply.contains("Connection: close\r\n"), "{reply}");
        assert!(!reply.contains("Proxy-Connection"), "{reply}");
        assert!(reply.ends_with("bodyEND"), "{reply}");
    }

    #[tokio::test]
    async fn connect_opens_a_pipe() {
        let target = echo_http().await;
        let (port, _server) = proxy().await;
        let mut sock = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        sock.write_all(format!("CONNECT 127.0.0.1:{target} HTTP/1.1\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut established = [0u8; 39];
        sock.read_exact(&mut established).await.unwrap();
        assert_eq!(
            &established[..],
            b"HTTP/1.1 200 Connection established\r\n\r\n"
        );
        sock.write_all(b"rawEND").await.unwrap();
        let mut reply = Vec::new();
        let read = sock.read_to_end(&mut reply);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), read).await;
        assert!(reply.ends_with(b"rawEND"));
    }

    #[tokio::test]
    async fn reports_what_went_wrong() {
        let (port, server) = proxy().await;
        let direct = exchange(port, "GET / HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(direct.starts_with("HTTP/1.1 400 "), "{direct}");
        // A port nothing listens on.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead = closed.local_addr().unwrap().port();
        drop(closed);
        let unreachable =
            exchange(port, &format!("CONNECT 127.0.0.1:{dead} HTTP/1.1\r\n\r\n")).await;
        assert!(unreachable.starts_with("HTTP/1.1 502 "), "{unreachable}");
        // Stopping the proxy closes the port.
        server.abort();
        let _ = server.await;
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
    }
}
