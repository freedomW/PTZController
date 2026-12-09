//! Looking for cameras on the local network.
//!
//! Three questions, none of which changes a camera or carries a password:
//! - VISCA (UDP 52381): who can be driven that way. The control thread holds the port, so it asks
//!   and passes the answers back here.
//! - Sony's setup protocol (UDP 52380): the name given to the camera.
//! - HTTP: a Canon states its model and name; a Sony names its model in the login challenge.
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Mutex;
use std::sync::mpsc::Sender;
use std::thread;
use std::time::Duration;

use crate::control::Message;

/// VISCA over IP "what are you?" inquiry: changes nothing on the camera.
const QUESTION: [u8; 13] = [0x01, 0x10, 0, 5, 0, 0, 0, 0, 0x81, 0x09, 0x00, 0x02, 0xFF];

/// The only packet ever sent on this port: the same protocol can also change a camera's address.
const NAME_QUESTION: &[u8] = b"\x02ENQ:network\xff\x03";
pub const SETUP_PORT: u16 = 52380;

#[derive(Debug, PartialEq)]
pub struct Found {
    pub ip: Ipv4Addr,
    pub xc: bool,
    /// The camera's own name; empty if it did not give one.
    pub name: String,
    pub note: String,
}

/// VISCA devices that have replied; `None` when no search is running.
static REPLIES: Mutex<Option<BTreeSet<Ipv4Addr>>> = Mutex::new(None);

pub fn ask(socket: &UdpSocket, hosts: &[Ipv4Addr], port: u16) {
    for &host in hosts {
        let _ = socket.send_to(&QUESTION, (host, port)); // most addresses have nothing there
    }
}

/// Every datagram arriving on the VISCA socket is shown to the search.
pub fn heard(ip: Ipv4Addr, packet: &[u8]) {
    // a reply, a control reply, or an error such as "wrong sequence number" (which a BRC-X1000
    // sends as type 02 00): each shows that something speaks VISCA here
    let visca = matches!(
        packet,
        [0x01, 0x11, ..] | [0x02, 0x01, ..] | [0x02, 0x00, _, _, _, _, _, _, 0x0F, ..]
    );
    if let (true, Some(replies)) = (visca, REPLIES.lock().unwrap().as_mut()) {
        replies.insert(ip);
    }
}

/// shortcut: assumes each network adapter is on a /24 (addresses x.x.x.1-254); scan wider if a
/// camera is missed.
fn around(own: &[Ipv4Addr]) -> Vec<Ipv4Addr> {
    let networks: BTreeSet<[u8; 3]> = own
        .iter()
        .filter(|ip| !ip.is_loopback() && !ip.is_link_local())
        .map(|ip| {
            let [a, b, c, _] = ip.octets();
            [a, b, c]
        })
        .collect();
    networks
        .iter()
        .flat_map(|&[a, b, c]| (1..=254).map(move |d| Ipv4Addr::new(a, b, c, d)))
        .filter(|ip| !own.contains(ip))
        .collect()
}

/// Every address worth asking, on all of this PC's networks.
pub fn local_hosts() -> Vec<Ipv4Addr> {
    // Windows resolves its own name to the addresses of all adapters
    let name = std::env::var("COMPUTERNAME").unwrap_or_default();
    let own: Vec<Ipv4Addr> = (name.as_str(), 0)
        .to_socket_addrs()
        .into_iter()
        .flatten()
        .filter_map(|address| match address.ip() {
            std::net::IpAddr::V4(ip) => Some(ip),
            std::net::IpAddr::V6(_) => None,
        })
        .collect();
    around(&own)
}

/// Where to send the name question: each network's broadcast address.
pub fn broadcasts(hosts: &[Ipv4Addr]) -> Vec<SocketAddr> {
    let all: BTreeSet<Ipv4Addr> = hosts
        .iter()
        .map(|ip| {
            let [a, b, c, _] = ip.octets();
            Ipv4Addr::new(a, b, c, 255)
        })
        .collect();
    all.into_iter().map(|ip| SocketAddr::from((ip, SETUP_PORT))).collect()
}

/// The socket for the name question. Cameras answer to the setup port.
pub fn setup_socket() -> Option<UdpSocket> {
    let socket = UdpSocket::bind(("0.0.0.0", SETUP_PORT)).ok()?;
    socket.set_broadcast(true).ok()?;
    Some(socket)
}

/// "NAME:Stage L" out of a setup reply, whose fields are separated by 0xFF.
fn setup_name(packet: &[u8]) -> Option<String> {
    let name = packet.split(|&byte| byte == 0xFF).find_map(|field| field.strip_prefix(b"NAME:"))?;
    Some(String::from_utf8_lossy(name).trim().to_string())
}

fn read_names(socket: &UdpSocket) -> BTreeMap<Ipv4Addr, String> {
    let mut names = BTreeMap::new();
    let mut data = [0u8; 1024];
    let _ = socket.set_nonblocking(true);
    for _ in 0..2000 {
        match socket.recv_from(&mut data) {
            Ok((length, from)) => {
                if let (IpAddr::V4(ip), Some(name)) = (from.ip(), setup_name(&data[..length])) {
                    names.insert(ip, name);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(_) => {}
        }
    }
    names
}

/// What a device's web server gave away without a login.
struct Web {
    canon: bool,
    locked: bool,
    model: String,
    name: String,
}

/// A Canon marks its XC replies with a Livescope-Status header and lists itself in info.cgi.
/// A Sony asks for a login and names its model as the realm. The challenge is never answered.
fn ask_web(agent: &ureq::Agent, ip: Ipv4Addr, port: u16) -> Option<(Ipv4Addr, Web)> {
    let url = format!("http://{ip}:{port}/-wvhttp-01-/info.cgi");
    let mut reply = agent.get(&url).call().ok()?;
    let canon = reply.headers().contains_key("livescope-status");
    let locked = reply.status() == 401;
    if !canon && !locked {
        return None;
    }
    let mut web = Web { canon, locked, model: String::new(), name: String::new() };
    if !canon {
        let challenge = reply.headers().get("www-authenticate").and_then(|v| v.to_str().ok());
        let realm = challenge.and_then(|text| text.split_once("realm=\"")?.1.split('"').next());
        // a model has no spaces; "This site requires authorization" is not one
        web.model = realm.filter(|realm| !realm.contains(' ')).unwrap_or("").to_string();
    } else if !locked {
        let body = reply.body_mut().read_to_string().unwrap_or_default();
        let value = |key: &str| {
            let line = body.lines().find_map(|line| line.strip_prefix(key)?.strip_prefix(":="));
            line.unwrap_or("").trim().to_string()
        };
        web.model = value("s.hardware");
        web.name = value("c.1.name.utf8");
    }
    Some((ip, web))
}

/// One row per address. A Canon also answers VISCA and the name question, so it is checked first.
fn describe(ip: Ipv4Addr, web: Option<Web>, visca: bool, setup_name: Option<String>) -> Option<Found> {
    let or = |text: String, other: &str| if text.is_empty() { other.into() } else { text };
    let found = |xc, name, note| Some(Found { ip, xc, name, note });
    match web {
        Some(web) if web.canon => {
            let login = if web.locked { ", needs its login" } else { "" };
            let note = format!("{}, XC{login}", or(web.model, "Canon"));
            // the name from the Canon itself: the other protocol cuts it to 8 letters
            found(true, or(web.name, setup_name.as_deref().unwrap_or("")), note)
        }
        web if visca || setup_name.is_some() => {
            let model = web.map(|web| web.model).unwrap_or_default();
            let name = setup_name.unwrap_or_default();
            found(false, name, format!("{}, VISCA", or(model, "camera")))
        }
        Some(web) => {
            let note = format!("{} asks for a login, did not answer VISCA", or(web.model, "something"));
            found(false, String::new(), note)
        }
        None => None,
    }
}

/// Takes a few seconds; run it off the window's thread. Without `setup` there are no Sony names.
pub fn search(
    controller: &Sender<Message>,
    hosts: Vec<Ipv4Addr>,
    web_port: u16,
    setup: Option<UdpSocket>,
    setup_targets: &[SocketAddr],
) -> Vec<Found> {
    *REPLIES.lock().unwrap() = Some(BTreeSet::new());
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(2)))
        .http_status_as_error(false)
        .max_redirects(0)
        .proxy(None)
        .build()
        .into();
    let probes: Vec<_> = hosts
        .iter()
        .map(|&ip| {
            let agent = agent.clone();
            thread::Builder::new()
                .stack_size(256 * 1024)
                .spawn(move || ask_web(&agent, ip, web_port))
        })
        .collect();
    // twice: the first packet to a new address is easily lost
    for _ in 0..2 {
        let _ = controller.send(Message::Find(hosts.clone()));
        if let Some(socket) = &setup {
            for target in setup_targets {
                let _ = socket.send_to(NAME_QUESTION, target);
            }
        }
        thread::sleep(Duration::from_millis(700));
    }
    thread::sleep(Duration::from_millis(800));
    let mut web: BTreeMap<Ipv4Addr, Web> =
        probes.into_iter().filter_map(|probe| probe.ok()?.join().ok()?).collect();
    let visca = REPLIES.lock().unwrap().take().unwrap_or_default();
    let mut names = setup.as_ref().map(read_names).unwrap_or_default();
    let all: BTreeSet<Ipv4Addr> = hosts.into_iter().collect();
    all.into_iter()
        .filter_map(|ip| describe(ip, web.remove(&ip), visca.contains(&ip), names.remove(&ip)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::channel;

    #[test]
    fn scans_each_network_once_without_ourselves() {
        let own = ["192.168.1.105", "192.168.1.106", "169.254.1.2", "127.0.0.1"];
        let hosts = around(&own.map(|ip| ip.parse().unwrap()));
        assert_eq!(hosts.len(), 252);
        assert!(hosts.iter().all(|ip| ip.octets()[..3] == [192, 168, 1]));
    }

    /// Stand-ins on this PC that answer the way the real cameras did: a BRC-X1000 on 127.0.0.1,
    /// a CR-N700 (which also speaks VISCA) on .2, an unrelated locked device on .3.
    #[test]
    fn names_each_camera_once_and_sends_no_password() {
        let udp = |address: (&str, u16)| UdpSocket::bind(address).unwrap();
        let first = udp(("127.0.0.1", 0));
        let visca_port = first.local_addr().unwrap().port();
        // exactly what the real cameras answered: error "wrong sequence number"
        const REPLY: [u8; 10] = [2, 0, 0, 2, 0, 0, 0, 0, 0x0F, 1];
        for socket in [first, udp(("127.0.0.2", visca_port))] {
            thread::spawn(move || {
                let mut data = [0u8; 64];
                while let Ok((length, from)) = socket.recv_from(&mut data) {
                    assert_eq!(&data[..length], &QUESTION);
                    socket.send_to(&REPLY, from).unwrap();
                }
            });
        }

        let targets: Vec<SocketAddr> = [("127.0.0.1", "Stage L"), ("127.0.0.2", "Stage Ri")]
            .map(|(ip, name)| {
                let socket = udp((ip, 0));
                let address = socket.local_addr().unwrap();
                thread::spawn(move || {
                    let mut data = [0u8; 64];
                    while let Ok((length, from)) = socket.recv_from(&mut data) {
                        assert_eq!(&data[..length], NAME_QUESTION);
                        let mut reply = b"\x02MAC:00-00\xffINFO:network\xffMODEL:IPCARD\xffNAME:".to_vec();
                        reply.extend(name.as_bytes());
                        reply.extend(b"\xffWRITE:on\xff\x03");
                        socket.send_to(&reply, from).unwrap();
                    }
                });
                address
            })
            .to_vec();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let web_port = listener.local_addr().unwrap().port();
        let requests = std::sync::Arc::new(Mutex::new(Vec::new()));
        let serve = |listener: TcpListener, status: &'static str, body: &'static str| {
            let requests = requests.clone();
            thread::spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    let mut data = [0u8; 1024];
                    let length = stream.read(&mut data).unwrap_or(0);
                    requests.lock().unwrap().push(String::from_utf8_lossy(&data[..length]).into_owned());
                    let size = body.len();
                    let reply = format!("HTTP/1.1 {status}\r\nContent-Length: {size}\r\n\r\n{body}");
                    let _ = stream.write_all(reply.as_bytes());
                }
            });
        };
        let at = |ip: &str| TcpListener::bind((ip, web_port)).unwrap();
        serve(listener, "401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"BRC-X1000\", nonce=\"1\"", "");
        let info = "s.hardware:=Canon CR-N700\ns.hardware.id:=114\nc.1.name.utf8:=Stage Right\n";
        serve(at("127.0.0.2"), "200 OK\r\nLivescope-Status: 0", info);
        let generic = "401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"This site requires authorization\"";
        serve(at("127.0.0.3"), generic, "");
        serve(at("127.0.0.4"), "404 Not Found", "");

        // plays the control thread, with the real code for reading replies
        let (sender, receiver) = channel();
        thread::spawn(move || {
            let socket = UdpSocket::bind("0.0.0.0:0").unwrap();
            socket.set_nonblocking(true).unwrap();
            loop {
                if let Ok(Message::Find(hosts)) = receiver.try_recv() {
                    // .3-.5 have nothing listening: Windows reports that as a receive error
                    ask(&socket, &hosts, visca_port);
                }
                crate::control::drain_replies(&socket, &[], &mut Default::default());
                thread::sleep(Duration::from_millis(20));
            }
        });

        let hosts = (1..=5).rev().map(|d| Ipv4Addr::new(127, 0, 0, d)).collect();
        let found = search(&sender, hosts, web_port, Some(udp(("127.0.0.1", 0))), &targets);
        let summary: Vec<_> = found
            .iter()
            .map(|c| (c.ip.octets()[3], c.xc, c.name.as_str(), c.note.as_str()))
            .collect();
        assert_eq!(
            summary,
            [
                (1, false, "Stage L", "BRC-X1000, VISCA"),
                (2, true, "Stage Right", "Canon CR-N700, XC"),
                (3, false, "", "something asks for a login, did not answer VISCA"),
            ]
        );
        let requests = requests.lock().unwrap();
        assert!(requests.iter().all(|r| !r.to_ascii_lowercase().contains("authorization:")));
    }
}
