//! Offline feasibility control for an SDK which requires HTTP to a local
//! proxy. No exemptions, real SDK, credentials, DNS, or provider traffic.
use super::*;
use std::{
    io::{BufRead, BufReader, Write},
    sync::mpsc,
    thread,
};
use token::Mode;
use uuid::Uuid;

const IO_LIMIT: Duration = Duration::from_secs(2);
const CONTROL_LIMIT: Duration = Duration::from_secs(15);

fn connect(port: u16) -> Result<TcpStream, &'static str> {
    let endpoint = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&endpoint, IO_LIMIT).map_err(|e| match e.raw_os_error() {
        Some(10013) => "denied",
        _ => "inconclusive",
    })
}

fn exchange(mut stream: TcpStream, challenge: Uuid, server: bool) -> io::Result<()> {
    stream.set_read_timeout(Some(IO_LIMIT))?;
    stream.set_write_timeout(Some(IO_LIMIT))?;
    // The host feeds fresh challenges to both intended parties through
    // separate inherited pipes. A successful connect is not sufficient.
    let mut reply = *challenge.as_bytes();
    reply.reverse();
    if !server {
        stream.write_all(challenge.as_bytes())?;
    }
    let mut received = [0; 16];
    stream.read_exact(&mut received)?;
    if server && received == *challenge.as_bytes() {
        stream.write_all(&reply)
    } else if !server && received == reply {
        Ok(())
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}

fn accept(listener: &TcpListener, challenge: Uuid) -> io::Result<()> {
    let start = Instant::now();
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                return exchange(stream, challenge, true);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && start.elapsed() < IO_LIMIT * 2 => {
                thread::sleep(Duration::from_millis(10))
            }
            Err(e) => return Err(e),
        }
    }
}

fn request() -> String {
    let mut input = String::new();
    io::stdin().lock().take(128).read_line(&mut input).unwrap();
    input.trim().to_owned()
}

fn serve(challenge: Uuid) {
    let listener = match TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))) {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("peer bind={:?}", e.raw_os_error());
            return;
        }
    };
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let local = match connect(port) {
        Ok(stream) => stream,
        Err(reason) => {
            eprintln!("peer self={reason}");
            return;
        }
    };
    let test = Uuid::new_v4();
    let send = thread::spawn(move || exchange(local, test, false));
    let received = accept(&listener, test);
    if send.join().unwrap().is_err() || received.is_err() {
        eprintln!("peer self=connected-unverified");
        return;
    }
    eprintln!("peer ready={port}");
    assert_eq!(request(), "start");
    let authenticated = accept(&listener, challenge).is_ok();
    eprintln!("peer authenticated={authenticated}");
    // Keep this very listener bound while the host and another package
    // try TCP. Neither negative control needs to exchange a single byte.
    assert_eq!(request(), "finish");
    drop(listener);
}

pub(super) fn run() {
    use windows_sys::Win32::Networking::WinSock::{WSACleanup, WSADATA, WSAStartup};
    let command = request();
    let mut data = WSADATA::default();
    // SAFETY: a writable WSADATA for the version used by std::net.
    let startup = unsafe { WSAStartup(0x0202, &mut data) };
    if startup != 0 {
        eprintln!("peer startup={startup}");
        return;
    }
    let mut fields = command.split_ascii_whitespace();
    let role = fields.next().unwrap();
    if role == "listen" {
        serve(fields.next().unwrap().parse().unwrap());
    } else {
        let port = fields.next().unwrap().parse().unwrap();
        let result = match connect(port) {
            Err(reason) => reason,
            Ok(_) if role == "control" => "connected",
            Ok(stream) => {
                assert_eq!(role, "client");
                let challenge = fields.next().unwrap().parse().unwrap();
                if exchange(stream, challenge, false).is_ok() {
                    "authenticated"
                } else {
                    "connected-unverified"
                }
            }
        };
        eprintln!("peer {result}");
    }
    // SAFETY: balance this fixture's successful startup.
    unsafe {
        WSACleanup();
    }
}

struct Peer {
    process: Suspended,
    input: io::PipeWriter,
    replies: mpsc::Receiver<String>,
    drain: thread::JoinHandle<()>,
}

impl Peer {
    fn start(stage: &Stage, image: &fixture::Installed, job: OwnedHandle) -> Self {
        let (read, input) = io::pipe().unwrap();
        let (output, write) = io::pipe().unwrap();
        let process = Suspended::in_job(
            stage,
            Program::Fixture(image),
            &read,
            &write,
            &write,
            job,
            process::Children::Restricted,
        )
        .unwrap();
        drop((read, write));
        process.verify(stage).unwrap();
        let (send, replies) = mpsc::channel();
        let drain = thread::spawn(move || {
            for line in BufReader::new(output.take(8192)).lines() {
                if let Some(message) = line.unwrap().strip_prefix("peer ") {
                    let _ = send.send(message.to_owned());
                }
            }
        });
        process.resume().unwrap();
        Self {
            process,
            input,
            replies,
            drain,
        }
    }

    fn ask(&mut self, message: &str) -> String {
        writeln!(self.input, "{message}").unwrap();
        self.reply()
    }

    fn reply(&self) -> String {
        self.replies.recv_timeout(CONTROL_LIMIT).unwrap()
    }

    fn finish(self) {
        drop(self.input);
        let result = self.process.wait(CONTROL_LIMIT);
        self.process.retire().unwrap();
        self.drain.join().unwrap();
        require_gone(&self.process.process);
        assert_eq!(result.unwrap(), 0);
    }
}

fn measure(stage: &Stage, marker: &str, candidate: Mode, root: &Path) {
    let image = fixture::install(stage, "peer", &[marker.to_owned()]);
    let job = crate::job::kill_on_close().unwrap();
    let mut server = Peer::start(stage, &image, job.try_clone().unwrap());
    let challenge = Uuid::new_v4();
    let ready = server.ask(&format!("listen {challenge}"));
    let Some(port) = ready.strip_prefix("ready=") else {
        assert!(
            ready.starts_with("startup=")
                || ready.starts_with("bind=")
                || ready.starts_with("self=")
        );
        eprintln!("LPAC peer {candidate:?}: {ready}, qualified=false");
        server.finish();
        return;
    };
    let port: u16 = port.parse().unwrap();
    let mut client = Peer::start(stage, &image, job);
    writeln!(server.input, "start").unwrap();
    let client_result = client.ask(&format!("client {port} {challenge}"));
    let received = server.reply();
    let host = connect(port).map_or_else(|result| result, |_| "connected");
    let id = Uuid::new_v4();
    let package = Package::for_qualification(id, candidate).unwrap();
    let profile = Profile::register(id, &package).unwrap();
    let other = fixture_for_package(&root.join(id.simple().to_string()), package);
    let foreign_image = fixture::install(&other, "peer", &[marker.to_owned()]);
    let mut foreign = Peer::start(&other, &foreign_image, crate::job::kill_on_close().unwrap());
    let control = foreign.ask(&format!("control {port}"));
    foreign.finish();
    drop((foreign_image, other));
    profile.close().unwrap();
    writeln!(server.input, "finish").unwrap();
    // Both intended peers share one Job. Wait for both before retiring either.
    let client_code = client.process.wait(CONTROL_LIMIT);
    server.finish();
    client.finish();
    assert_eq!(client_code.unwrap(), 0);
    let qualified = client_result == "authenticated"
        && received == "authenticated=true"
        && host == "denied"
        && control == "denied";
    eprintln!(
        "LPAC peer {candidate:?}: self=authenticated, client={client_result}, server={received}, host={host}, unrelated={control}, qualified={qualified}"
    );
}

#[test]
fn measure_private_proxy_transport_without_an_sdk_or_network_exemption() {
    let root = tempfile::tempdir().unwrap();
    let private = root.path().join("outside");
    crate::create_private(&private).unwrap();
    let marker = private.join("marker");
    fs::write(&marker, "unchanged").unwrap();
    for candidate in [Mode::Offline, Mode::Registry] {
        let id = Uuid::new_v4();
        let package = Package::for_qualification(id, candidate).unwrap();
        let profile = Profile::register(id, &package).unwrap();
        let stage = fixture_for_package(&root.path().join(id.simple().to_string()), package);
        measure(&stage, marker.to_str().unwrap(), candidate, root.path());
        assert_eq!(fs::read_to_string(&marker).unwrap(), "unchanged");
        drop(stage);
        profile.close().unwrap();
    }
    root.close().unwrap();
}
