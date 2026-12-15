//! A small websocket client for plugins: plain `ws://` only (there is no TLS
//! stack to offer `wss://` with), text messages, and a non-blocking read so a
//! plugin can poll from its own loop.
//!
//! The handshake and framing here are the RFC 6455 minimum a client needs:
//! masked sends, fragmented-message reassembly, ping answered with pong, and
//! close honoured both ways. Anything malformed closes the socket instead of
//! guessing.

use std::{
   io::{
      ErrorKind,
      Read,
      Write,
   },
   net::{
      TcpStream,
      ToSocketAddrs,
   },
   time::Duration,
};

use base64::{
   Engine as _,
   engine::general_purpose::STANDARD,
};

/// How long the handshake may take.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// The most handshake bytes read while looking for the header end.
const HANDSHAKE_MOST: usize = 16 * 1024;
/// The most one incoming message may grow to, fragments included.
const MESSAGE_MOST: usize = 4 * 1024 * 1024;

/// Why a websocket could not be opened or used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WsError {
   /// The URL is not a plain `ws://` one, or names no host.
   Refused,
   /// Connecting, the handshake, or the socket itself failed.
   Failed,
}

/// What one `poll` found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Received {
   /// Nothing has arrived yet.
   Waiting,
   /// The other side closed, or the socket failed.
   Closed,
   /// One text message.
   Text(String),
}

/// A tiny xor-shift generator for handshake keys and frame masks. Not
/// cryptographic; it only needs to differ per run and per frame.
struct Rng(u64);

impl Rng {
   fn next(&mut self) -> u64 {
      let mut value = self.0;
      value ^= value >> 12;
      value ^= value << 25;
      value ^= value >> 27;
      self.0 = value;
      value.wrapping_mul(0x2545_F491_4F6C_DD1D)
   }

   fn fill(&mut self, out: &mut [u8]) {
      for chunk in out.chunks_mut(8) {
         let bytes = self.next().to_le_bytes();
         chunk.copy_from_slice(&bytes[..chunk.len()]);
      }
   }
}

fn seeded_rng() -> Rng {
   let nanos = std::time::SystemTime::now()
      .duration_since(std::time::UNIX_EPOCH)
      .map_or(0, |span| span.as_nanos() as u64);
   let mut seed = nanos ^ (u64::from(std::process::id()) << 32) ^ 0x9E37_79B9_7F4A_7C15;
   if seed == 0 {
      seed = 0x2545_F491_4F6C_DD1D;
   }
   Rng(seed)
}

/// SHA-1, for the handshake accept value. Written here so the client needs
/// no new dependency for one digest.
fn sha1(message: &[u8]) -> [u8; 20] {
   let mut h: [u32; 5] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];
   let bit_len = (message.len() as u64).wrapping_mul(8);
   let mut padded = message.to_vec();
   padded.push(0x80);
   while padded.len() % 64 != 56 {
      padded.push(0);
   }
   padded.extend_from_slice(&bit_len.to_be_bytes());
   for block in padded.chunks_exact(64) {
      let mut w = [0u32; 80];
      for (at, word) in w.iter_mut().take(16).enumerate() {
         let start = at * 4;
         *word = u32::from_be_bytes([
            block[start],
            block[start + 1],
            block[start + 2],
            block[start + 3],
         ]);
      }
      for at in 16..80 {
         w[at] = (w[at - 3] ^ w[at - 8] ^ w[at - 14] ^ w[at - 16]).rotate_left(1);
      }
      let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
      for (at, &word) in w.iter().enumerate() {
         let (f, k) = match at {
            0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
            20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
            40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
            _ => (b ^ c ^ d, 0xCA62_C1D6),
         };
         let next = a
            .rotate_left(5)
            .wrapping_add(f)
            .wrapping_add(e)
            .wrapping_add(k)
            .wrapping_add(word);
         e = d;
         d = c;
         c = b.rotate_left(30);
         b = a;
         a = next;
      }
      h[0] = h[0].wrapping_add(a);
      h[1] = h[1].wrapping_add(b);
      h[2] = h[2].wrapping_add(c);
      h[3] = h[3].wrapping_add(d);
      h[4] = h[4].wrapping_add(e);
   }
   let mut out = [0u8; 20];
   for (at, word) in h.iter().enumerate() {
      out[at * 4..at * 4 + 4].copy_from_slice(&word.to_be_bytes());
   }
   out
}

/// The `Sec-WebSocket-Accept` value for a client key.
fn accept_value(key: &str) -> String {
   let mut joined = key.as_bytes().to_vec();
   joined.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
   STANDARD.encode(sha1(&joined))
}

fn header_value(headers: &str, name: &str) -> Option<String> {
   headers.lines().find_map(|line| {
      let (key, value) = line.split_once(':')?;
      key.trim()
         .eq_ignore_ascii_case(name)
         .then(|| value.trim().to_owned())
   })
}

/// Splits `ws://host[:port][/path]` into its parts. `None` for anything else,
/// `wss://` included.
fn parse_url(url: &str) -> Option<(String, u16, String)> {
   let rest = url.strip_prefix("ws://")?;
   if rest.is_empty() || rest.contains('@') {
      return None;
   }
   let (authority, path) = match rest.find('/') {
      Some(at) => (&rest[..at], &rest[at..]),
      None => (rest, "/"),
   };
   let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
      let end = v6.find(']')?;
      let host = &v6[..end];
      let port = v6[end + 1..]
         .strip_prefix(':')
         .and_then(|port| port.parse().ok())
         .unwrap_or(80);
      (host.to_owned(), port)
   } else {
      match authority.rsplit_once(':') {
         Some((host, port)) if !host.contains(':') => {
            (host.to_owned(), port.parse().ok()?)
         },
         _ => (authority.to_owned(), 80),
      }
   };
   if host.is_empty() {
      return None;
   }
   Some((host, port, path.to_owned()))
}

/// An open websocket. Reads never block: `poll` answers `Waiting` until a
/// whole message is in.
pub struct Websocket {
   stream:   TcpStream,
   rng:      Rng,
   incoming: Vec<u8>,
   partial:  String,
   closed:   bool,
}

impl Websocket {
   /// Opens `url` and completes the handshake, with a few seconds allowed.
   pub fn connect(url: &str) -> Result<Websocket, WsError> {
      let (host, port, path) = parse_url(url).ok_or(WsError::Refused)?;
      let addr = (host.as_str(), port)
         .to_socket_addrs()
         .map_err(|_| WsError::Failed)?
         .next()
         .ok_or(WsError::Failed)?;
      let mut stream = TcpStream::connect_timeout(&addr, HANDSHAKE_TIMEOUT).map_err(|_| WsError::Failed)?;
      let _ = stream.set_nodelay(true);
      let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
      let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));
      let buffered = handshake(&mut stream, &host, port, &path).map_err(|_| WsError::Failed)?;
      let _ = stream.set_nonblocking(true);
      let _ = stream.set_read_timeout(None);
      let _ = stream.set_write_timeout(None);
      Ok(Websocket {
         stream,
         rng: seeded_rng(),
         incoming: buffered,
         partial: String::new(),
         closed: false,
      })
   }

   /// Sends one text message as a single masked frame.
   pub fn send(&mut self, text: &str) -> Result<(), WsError> {
      if self.closed {
         return Err(WsError::Failed);
      }
      self.frame(0x1, text.as_bytes())
   }

   /// Takes the next whole text message if one has arrived.
   pub fn poll(&mut self) -> Received {
      if self.closed {
         return Received::Closed;
      }
      // Read whatever is there without waiting.
      let mut chunk = [0u8; 16 * 1024];
      loop {
         match self.stream.read(&mut chunk) {
            Ok(0) => {
               self.closed = true;
               return Received::Closed;
            },
            Ok(read) => {
               self.incoming.extend_from_slice(&chunk[..read]);
               if self.incoming.len() > MESSAGE_MOST {
                  self.closed = true;
                  return Received::Closed;
               }
               if read < chunk.len() {
                  break;
               }
            },
            Err(err) if err.kind() == ErrorKind::WouldBlock || err.kind() == ErrorKind::Interrupted => {
               break;
            },
            Err(_) => {
               self.closed = true;
               return Received::Closed;
            },
         }
      }
      match self.next_frame() {
         Ok(Some(Received::Text(text))) => Received::Text(text),
         Ok(Some(Received::Waiting) | None) => Received::Waiting,
         Ok(Some(Received::Closed)) | Err(()) => {
            self.closed = true;
            Received::Closed
         },
      }
   }

   /// Closes the socket, saying so first when it still can.
   pub fn close(&mut self) {
      if self.closed {
         return;
      }
      self.closed = true;
      let _ = self.frame(0x8, &[0x03, 0xE8]);
      let _ = self.stream.shutdown(std::net::Shutdown::Both);
   }

   /// Reads one frame from the buffered bytes. `Ok(None)` when more bytes are
   /// needed; control frames are answered inside.
   fn next_frame(&mut self) -> Result<Option<Received>, ()> {
      let Some((fin, opcode, payload)) = take_frame(&mut self.incoming) else {
         return Ok(None);
      };
      match opcode {
         0x0 => {
            self.partial.push_str(&String::from_utf8_lossy(&payload));
            if self.partial.len() > MESSAGE_MOST {
               return Err(());
            }
            if fin {
               Ok(Some(Received::Text(std::mem::take(&mut self.partial))))
            } else {
               Ok(Some(Received::Waiting))
            }
         },
         0x1 | 0x2 => {
            if fin {
               // A fresh message while one is partial replaces it: servers
               // that fragment always finish first, so this never mixes.
               Ok(Some(Received::Text(String::from_utf8_lossy(&payload).into_owned())))
            } else {
               self.partial = String::from_utf8_lossy(&payload).into_owned();
               Ok(Some(Received::Waiting))
            }
         },
         0x8 => Ok(Some(Received::Closed)),
         0x9 => {
            self.frame(0xA, &payload).map_err(|_| ())?;
            Ok(None)
         },
         0xA => Ok(None),
         _ => Err(()),
      }
   }

   /// Writes one masked client frame.
   fn frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), WsError> {
      let mut mask = [0u8; 4];
      self.rng.fill(&mut mask);
      let mut out = Vec::with_capacity(payload.len() + 14);
      out.push(0x80 | opcode);
      let len = payload.len();
      if len < 126 {
         #[expect(clippy::cast_possible_truncation, reason = "under 126")]
         out.push(0x80 | len as u8);
      } else if len <= u16::MAX as usize {
         out.push(0x80 | 126);
         #[expect(clippy::cast_possible_truncation, reason = "checked range")]
         out.extend_from_slice(&(len as u16).to_be_bytes());
      } else {
         out.push(0x80 | 127);
         #[expect(clippy::cast_possible_truncation, reason = "usize to u64 on 64-bit hosts")]
         out.extend_from_slice(&(len as u64).to_be_bytes());
      }
      out.extend_from_slice(&mask);
      out.extend(payload.iter().enumerate().map(|(at, byte)| byte ^ mask[at % 4]));
      // The socket does not block; a full send buffer gets a brief retry
      // instead of cutting the frame in half.
      let mut written = 0usize;
      let mut tries = 0;
      while written < out.len() {
         match self.stream.write(&out[written..]) {
            Ok(0) => return Err(WsError::Failed),
            Ok(got) => written += got,
            Err(err) if err.kind() == ErrorKind::WouldBlock && tries < 50 => {
               tries += 1;
               std::thread::sleep(Duration::from_millis(1));
            },
            Err(_) => return Err(WsError::Failed),
         }
      }
      Ok(())
   }
}

impl Drop for Websocket {
   fn drop(&mut self) {
      self.close();
   }
}

/// Takes one complete frame off `buffer`, unmasking when masked. `None` when
/// the frame is not all there yet.
fn take_frame(buffer: &mut Vec<u8>) -> Option<(bool, u8, Vec<u8>)> {
   let first = *buffer.first()?;
   let second = *buffer.get(1)?;
   let fin = first & 0x80 != 0;
   let opcode = first & 0x0F;
   let masked = second & 0x80 != 0;
   let mut at = 2usize;
   let mut len = u64::from(second & 0x7F);
   if len == 126 {
      let bytes = buffer.get(at..at + 2)?;
      len = u64::from(u16::from_be_bytes([bytes[0], bytes[1]]));
      at += 2;
   } else if len == 127 {
      let bytes = buffer.get(at..at + 8)?;
      let mut raw = [0u8; 8];
      raw.copy_from_slice(bytes);
      len = u64::from_be_bytes(raw);
      at += 8;
   }
   let mask_at = at;
   if masked {
      at += 4;
   }
   // A length past what memory can buffer simply never completes; the
   // caller's size cap closes the socket.
   let len = usize::try_from(len).unwrap_or(usize::MAX);
   let payload = buffer.get(at..at + len)?.to_vec();
   let payload = if masked {
      let mask = buffer.get(mask_at..mask_at + 4)?;
      payload
         .iter()
         .enumerate()
         .map(|(index, byte)| byte ^ mask[index % 4])
         .collect()
   } else {
      payload
   };
   buffer.drain(..at + len);
   Some((fin, opcode, payload))
}

/// The client half of the opening handshake. Returns any bytes that arrived
/// past the headers, which belong to the first frame.
fn handshake(stream: &mut TcpStream, host: &str, port: u16, path: &str) -> Result<Vec<u8>, ()> {
   let mut rng = seeded_rng();
   let mut key_bytes = [0u8; 16];
   rng.fill(&mut key_bytes);
   let key = STANDARD.encode(key_bytes);
   let authority = if port == 80 {
      host.to_owned()
   } else {
      format!("{host}:{port}")
   };
   let request = format!(
      "GET {path} HTTP/1.1\r\nHost: {authority}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
   );
   stream.write_all(request.as_bytes()).map_err(|_| ())?;
   let mut read: Vec<u8> = Vec::new();
   let mut chunk = [0u8; 1024];
   let header_end = loop {
      if let Some(at) = find(&read, b"\r\n\r\n") {
         break at + 4;
      }
      if read.len() > HANDSHAKE_MOST {
         return Err(());
      }
      match stream.read(&mut chunk) {
         Ok(0) => return Err(()),
         Ok(got) => read.extend_from_slice(&chunk[..got]),
         Err(_) => return Err(()),
      }
   };
   let headers = String::from_utf8_lossy(&read[..header_end]).into_owned();
   let status_ok = headers.starts_with("HTTP/1.1 101");
   let accept_ok = header_value(&headers, "sec-websocket-accept").is_some_and(|value| value == accept_value(&key));
   if !status_ok || !accept_ok {
      return Err(());
   }
   Ok(read[header_end..].to_vec())
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
   haystack.windows(needle.len()).position(|window| window == needle)
}

#[cfg(test)]
mod tests {
   use super::*;

   /// Client frame for `text`, built the way the socket builds them.
   fn client_frame(opcode: u8, text: &[u8], mask: [u8; 4]) -> Vec<u8> {
      let mut out = vec![0x80 | opcode];
      if text.len() < 126 {
         #[expect(clippy::cast_possible_truncation, reason = "test frames are short")]
         out.push(0x80 | text.len() as u8);
      } else {
         out.push(0x80 | 126);
         #[expect(clippy::cast_possible_truncation, reason = "test frames fit u16")]
         out.extend_from_slice(&(text.len() as u16).to_be_bytes());
      }
      out.extend_from_slice(&mask);
      out.extend(text.iter().enumerate().map(|(at, byte)| byte ^ mask[at % 4]));
      out
   }

   #[test]
   fn accept_matches_the_rfc_example() {
      assert_eq!(accept_value("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
      assert_eq!(STANDARD.encode(sha1(b"")), "2jmj7l5rSw0yVb/vlWAYkK/YBwk=");
      assert_eq!(STANDARD.encode(sha1(b"abc")), "qZk+NkcGgWq6PiVxeFDCbJzQ2J0=");
   }

   #[test]
   fn parses_only_plain_ws_urls() {
      assert_eq!(parse_url("ws://127.0.0.1:42070/"), Some(("127.0.0.1".into(), 42070, "/".into())));
      assert_eq!(parse_url("ws://example.com"), Some(("example.com".into(), 80, "/".into())));
      assert_eq!(parse_url("wss://example.com/"), None);
      assert_eq!(parse_url("https://example.com/"), None);
      assert_eq!(parse_url("ws://"), None);
   }

   #[test]
   fn takes_masked_and_plain_frames() {
      let mut buffer = client_frame(0x1, b"hello", [1, 2, 3, 4]);
      buffer.extend_from_slice(&[0x81, 0x02, b'h', b'i']);
      assert_eq!(take_frame(&mut buffer), Some((true, 1, b"hello".to_vec())));
      assert_eq!(take_frame(&mut buffer), Some((true, 1, b"hi".to_vec())));
      assert_eq!(take_frame(&mut buffer), None);
      // Half a frame waits for the rest.
      let mut partial = client_frame(0x1, b"hello", [9, 9, 9, 9]);
      partial.truncate(4);
      assert_eq!(take_frame(&mut partial), None);
   }

   #[test]
   fn frames_round_trip_through_a_pair() {
      // A loopback pair: server side written by hand, client side by Socket.
      let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
      let port = listener.local_addr().expect("local addr").port();
      let url = format!("ws://127.0.0.1:{port}/chat");
      let server = std::thread::spawn(move || {
         let (mut stream, _) = listener.accept().expect("accept");
         stream.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
         let mut head: Vec<u8> = Vec::new();
         let mut chunk = [0u8; 512];
         let header_end = loop {
            let got = stream.read(&mut chunk).expect("read head");
            head.extend_from_slice(&chunk[..got]);
            if let Some(at) = find(&head, b"\r\n\r\n") {
               break at + 4;
            }
         };
         let text = String::from_utf8_lossy(&head[..header_end]).into_owned();
         let key = header_value(&text, "sec-websocket-key").expect("client key");
         let reply = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
            accept_value(&key)
         );
         stream.write_all(reply.as_bytes()).expect("write head");
         // Answer the first client frame with a plain text frame, and read
         // whatever the client sends next (a pong or the close frame).
         stream.write_all(&[0x81, 0x05, b'h', b'e', b'l', b'l', b'o']).expect("write frame");
         let mut rest = Vec::new();
         let _ = stream.read_to_end(&mut rest);
         rest
      });
      let mut socket = Websocket::connect(&url).expect("connect");
      let mut seen = None;
      for _ in 0..100 {
         match socket.poll() {
            Received::Text(text) => {
               seen = Some(text);
               break;
            },
            Received::Waiting => std::thread::sleep(Duration::from_millis(10)),
            Received::Closed => break,
         }
      }
      assert_eq!(seen.as_deref(), Some("hello"));
      socket.send("hi back").expect("send");
      socket.close();
      let rest = server.join().expect("server thread");
      // The client's masked frame(s) reached the server (payload is masked,
      // so only the shape is checked here).
      assert!(rest.len() > 10);
   }
}
