//! 두 컴퓨터끼리의 연결. 6자리 코드로 서로를 확인하고(SPAKE2), 그 뒤의 모든 내용을 암호화한다.
//! 코드를 모르면 연결할 수 없고, 오간 내용을 엿들어도 코드를 알아낼 수 없다.

use chacha20poly1305::{ChaCha20Poly1305, KeyInit, aead::Aead};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use spake2::{Ed25519Group, Identity, Password, Spake2};
use std::{
    io::{self, Read, Write},
    net::TcpStream,
};

pub const PORT: u16 = 47800;
/// 키 번호가 운영체제마다 달라서 같은 운영체제끼리만 연결한다
const HELLO: &[u8] = if cfg!(windows) { b"lecture-share1-win" } else { b"lecture-share1-mac" };

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Msg {
    /// 받는 사람이 "허용"을 눌렀다
    Allowed,
    /// 마우스가 넘어왔다. `ratio`는 화면 높이에서의 위치, `from_left`면 왼쪽 끝에서 나타난다
    Enter { ratio: f64, from_left: bool },
    /// 마우스가 돌아간다
    Back { ratio: f64 },
    /// 조작하던 쪽이 비상 키로 되찾아 갔다
    Leave,
    Move { dx: i32, dy: i32 },
    Button { button: u8, down: bool, clicks: i64 },
    Scroll { dy: i32, dx: i32 },
    Key { code: u16, down: bool, flags: u64 },
    Modifier { code: u16, flags: u64 },
    Ping,
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

fn write_frame(w: &mut impl Write, data: &[u8]) -> io::Result<()> {
    let len = u16::try_from(data.len()).map_err(|_| bad("too long"))?;
    w.write_all(&[&len.to_be_bytes(), data].concat())
}

fn read_frame(r: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 2];
    r.read_exact(&mut len)?;
    let mut data = vec![0; u16::from_be_bytes(len) as usize];
    r.read_exact(&mut data)?;
    Ok(data)
}

/// 한 방향의 암호화. 번호를 하나씩 늘려 쓰므로 같은 내용을 다시 보내거나 순서를 바꾸면 거부된다
struct Seal {
    cipher: ChaCha20Poly1305,
    n: u64,
}

impl Seal {
    fn new(key: &[u8], label: &str) -> Seal {
        let mut k = [0u8; 32];
        Hkdf::<Sha256>::new(None, key).expand(label.as_bytes(), &mut k).expect("32 bytes");
        Seal { cipher: ChaCha20Poly1305::new(&k.into()), n: 0 }
    }
    fn nonce(&mut self) -> [u8; 12] {
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&self.n.to_be_bytes());
        self.n += 1;
        nonce
    }
    fn seal(&mut self, data: &[u8]) -> Vec<u8> {
        let nonce = self.nonce();
        self.cipher.encrypt(&nonce.into(), data).expect("encrypt")
    }
    fn open(&mut self, data: &[u8]) -> io::Result<Vec<u8>> {
        let nonce = self.nonce();
        self.cipher.decrypt(&nonce.into(), data).map_err(|_| bad("wrong key"))
    }
}

pub struct Sender {
    stream: TcpStream,
    seal: Seal,
}

impl Sender {
    pub fn send(&mut self, msg: &Msg) -> io::Result<()> {
        let data = self.seal.seal(&serde_json::to_vec(msg)?);
        write_frame(&mut self.stream, &data)
    }
}

pub struct Receiver {
    stream: TcpStream,
    seal: Seal,
}

impl Receiver {
    pub fn recv(&mut self) -> io::Result<Msg> {
        let data = read_frame(&mut self.stream)?;
        Ok(serde_json::from_slice(&self.seal.open(&data)?)?)
    }
}

#[derive(Debug)]
pub enum HandshakeError {
    /// 코드가 틀렸다. 받는 쪽은 그 코드를 더 쓰지 않는다
    WrongCode,
    Io(io::Error),
}

impl From<io::Error> for HandshakeError {
    fn from(e: io::Error) -> Self {
        HandshakeError::Io(e)
    }
}

/// `listener`는 코드를 보여 주는 쪽(받는 쪽)이다
pub fn handshake(mut stream: TcpStream, code: &str, listener: bool) -> Result<(Sender, Receiver), HandshakeError> {
    stream.set_nodelay(true)?;
    let (pw, a, b) = (Password::new(code.as_bytes()), Identity::new(b"controller"), Identity::new(b"receiver"));
    let (state, mine) = if listener { Spake2::<Ed25519Group>::start_b(&pw, &a, &b) } else { Spake2::<Ed25519Group>::start_a(&pw, &a, &b) };
    let theirs = if listener {
        let hello = read_frame(&mut stream)?;
        let theirs = hello.strip_prefix(HELLO).ok_or_else(|| bad("not a share client"))?.to_vec();
        write_frame(&mut stream, &mine)?;
        theirs
    } else {
        write_frame(&mut stream, &[HELLO, &mine].concat())?;
        read_frame(&mut stream)?
    };
    let key = state.finish(&theirs).map_err(|_| bad("bad message"))?;
    let (to_receiver, to_controller) = (Seal::new(&key, "to receiver"), Seal::new(&key, "to controller"));
    let (mut out, mut inp) = if listener { (to_controller, to_receiver) } else { (to_receiver, to_controller) };
    // 서로 같은 열쇠인지 확인한다. 조작하는 쪽이 먼저 보여 준다
    let confirm = |s: &mut TcpStream, seal: &mut Seal| write_frame(s, &seal.seal(HELLO));
    let check = |s: &mut TcpStream, seal: &mut Seal| -> Result<(), HandshakeError> {
        let data = read_frame(s)?;
        seal.open(&data).map(|_| ()).map_err(|_| HandshakeError::WrongCode)
    };
    if listener {
        check(&mut stream, &mut inp)?;
        confirm(&mut stream, &mut out)?;
    } else {
        confirm(&mut stream, &mut out)?;
        // 받는 쪽은 코드가 틀리면 아무 말 없이 끊는다
        check(&mut stream, &mut inp).map_err(|e| match e {
            HandshakeError::Io(e) if e.kind() == io::ErrorKind::UnexpectedEof => HandshakeError::WrongCode,
            e => e,
        })?;
    }
    let read = stream.try_clone()?;
    Ok((Sender { stream, seal: out }, Receiver { stream: read, seal: inp }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    type Side = Result<(Sender, Receiver), HandshakeError>;

    fn pair(shown: &str, typed: &str) -> (Side, Side) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let shown = shown.to_string();
        let host = std::thread::spawn(move || handshake(l.accept().unwrap().0, &shown, true));
        let client = handshake(TcpStream::connect(addr).unwrap(), typed, false);
        (host.join().unwrap(), client)
    }

    #[test]
    fn same_code_connects_and_messages_arrive() {
        let (host, client) = pair("123456", "123456");
        let ((mut htx, mut hrx), (mut ctx, mut crx)) = (host.unwrap(), client.unwrap());
        for m in [Msg::Move { dx: 3, dy: -4 }, Msg::Key { code: 0, down: true, flags: 1 }] {
            ctx.send(&m).unwrap();
            assert_eq!(hrx.recv().unwrap(), m);
        }
        htx.send(&Msg::Allowed).unwrap();
        assert_eq!(crx.recv().unwrap(), Msg::Allowed);
    }

    #[test]
    fn wrong_code_is_refused_on_both_sides() {
        let (host, client) = pair("123456", "123457");
        assert!(matches!(host, Err(HandshakeError::WrongCode)));
        assert!(matches!(client, Err(HandshakeError::WrongCode)));
    }

    #[test]
    fn replayed_or_changed_data_is_refused() {
        let mut send = Seal::new(b"k", "x");
        let mut recv = Seal::new(b"k", "x");
        let first = send.seal(b"click");
        assert_eq!(recv.open(&first).unwrap(), b"click");
        assert!(recv.open(&first).is_err(), "replay");
        let mut changed = send.seal(b"click");
        changed[0] ^= 1;
        assert!(Seal { n: 1, ..Seal::new(b"k", "x") }.open(&changed).is_err());
    }
}
