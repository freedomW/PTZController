//! Camera protocols and the controller-to-camera logic.
use std::collections::{HashSet, VecDeque};
use std::net::{SocketAddr, UdpSocket};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};

use crate::calibrate::DEADZONE_MAX;

/// Recent messages, shown in the window (a release build has no console).
pub static LOG: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

pub fn log(message: impl Into<String>) {
    let message = message.into();
    eprintln!("{message}");
    let mut lines = LOG.lock().unwrap();
    lines.push_back(message);
    if lines.len() > 200 {
        lines.pop_front();
    }
}

pub const PORT: u16 = 52381;
// shortcut: tilt capped at 0x14, a value all VISCA models take; raise if Sony tilt feels slow.
const PAN_MAX: i32 = 0x18;
const TILT_MAX: i32 = 0x14;
const ZOOM_STEPS: i32 = 8;
const XC_PT_SPEEDS: [u32; 10] = [10, 40, 75, 150, 300, 625, 1250, 2500, 5000, 10000];
const XC_ZOOM_MAX: i32 = 127;
const SPEEDS: [f32; 4] = [0.15, 0.35, 0.65, 1.0];

/// Stick -1..1 with a dead zone, squared for fine control near centre.
fn curve(value: f32, deadzone: f32) -> f32 {
    let size = value.abs().min(1.0);
    if size < deadzone {
        return 0.0;
    }
    ((size - deadzone) / (1.0 - deadzone)).powi(2).copysign(value)
}

/// Velocity -1..1 to a camera speed step -top..top; any movement is at least 1.
fn step(velocity: f32, top: i32) -> i32 {
    if velocity == 0.0 {
        return 0;
    }
    ((velocity.abs() * top as f32).round() as i32).max(1) * velocity.signum() as i32
}

/// `data` is a VISCA payload or an XC path. XC keeps only the newest command per `slot`.
#[derive(Clone, PartialEq, Debug)]
pub struct Command {
    slot: String,
    data: Vec<u8>,
}

fn command(slot: &str, data: impl Into<Vec<u8>>) -> Command {
    Command { slot: slot.into(), data: data.into() }
}

pub trait Camera {
    fn name(&self) -> &str;
    /// Pan/tilt, zoom and focus commands for velocities -1..1 and a focus direction.
    fn drive(&self, pan: f32, tilt: f32, zoom: f32, focus: i32) -> [Command; 3];
    fn preset(&self, save: bool, number: u8) -> Command;
    fn home(&self) -> Command;
    fn focus_mode(&self, auto: bool) -> Command;
    fn send(&mut self, command: &Command);
    /// Wait for queued commands to leave before the program exits.
    fn close(&mut self) {}
    fn stopped(&self) -> [Command; 3] {
        self.drive(0.0, 0.0, 0.0, 0)
    }
}

/// Sony: VISCA over IP (UDP).
pub struct Visca {
    name: String,
    socket: Arc<UdpSocket>,
    addr: SocketAddr,
    seq: u32,
}

impl Visca {
    pub fn new(socket: Arc<UdpSocket>, name: &str, addr: SocketAddr) -> Self {
        let mut camera = Visca { name: name.into(), socket, addr, seq: 0 };
        camera.transmit([0x02, 0x00], &[0x01]); // reset the camera's sequence counter
        camera.seq = 0;
        camera
    }

    fn transmit(&mut self, kind: [u8; 2], payload: &[u8]) {
        let mut packet = kind.to_vec();
        packet.extend((payload.len() as u16).to_be_bytes());
        packet.extend(self.seq.to_be_bytes());
        packet.extend(payload);
        self.seq = self.seq.wrapping_add(1);
        if let Err(error) = self.socket.send_to(&packet, self.addr) {
            log(format!("{}: send failed: {error}", self.name));
        }
    }
}

impl Camera for Visca {
    fn name(&self) -> &str {
        &self.name
    }

    fn drive(&self, pan: f32, tilt: f32, zoom: f32, focus: i32) -> [Command; 3] {
        let (pan, tilt, zoom) = (step(pan, PAN_MAX), step(tilt, TILT_MAX), step(zoom, ZOOM_STEPS));
        let speed = |value: i32| value.unsigned_abs().max(1) as u8;
        let pan_dir = match pan.signum() { -1 => 1, 1 => 2, _ => 3 };
        let tilt_dir = match tilt.signum() { 1 => 1, -1 => 2, _ => 3 };
        let zoom_byte = match zoom.signum() {
            1 => 0x20 | (zoom - 1) as u8,
            -1 => 0x30 | (-zoom - 1) as u8,
            _ => 0,
        };
        let focus_byte = match focus.signum() { 1 => 2, -1 => 3, _ => 0 };
        [
            command("pan tilt", [0x81, 1, 6, 1, speed(pan), speed(tilt), pan_dir, tilt_dir, 0xFF]),
            command("zoom", [0x81, 1, 4, 7, zoom_byte, 0xFF]),
            command("focus", [0x81, 1, 4, 8, focus_byte, 0xFF]),
        ]
    }

    fn preset(&self, save: bool, number: u8) -> Command {
        command("preset", [0x81, 1, 4, 0x3F, if save { 1 } else { 2 }, number, 0xFF])
    }

    fn home(&self) -> Command {
        command("home", [0x81, 1, 6, 4, 0xFF])
    }

    fn focus_mode(&self, auto: bool) -> Command {
        command("focus mode", [0x81, 1, 4, 0x38, if auto { 2 } else { 3 }, 0xFF])
    }

    fn send(&mut self, command: &Command) {
        self.transmit([0x01, 0x00], &command.data);
    }
}

#[derive(Default)]
struct Pending {
    commands: Vec<Command>,
    busy: bool,
    quit: bool,
}

#[derive(Default)]
struct Queue {
    state: Mutex<Pending>,
    changed: Condvar,
}

/// Canon: XC protocol (HTTP), sent from a worker thread so a slow camera never stalls the sticks.
pub struct Xc {
    name: String,
    queue: Arc<Queue>,
}

struct Client {
    agent: ureq::Agent,
    name: String,
    base: String,
    user: String,
    password: String,
    answered: bool,
}

const XC_ROOT: &str = "/-wvhttp-01-/";

impl Client {
    /// Returns the camera's Livescope-Status header ("0" means accepted).
    fn fetch(&self, path: &str) -> Result<String, Box<dyn std::error::Error>> {
        let url = format!("{}{path}", self.base);
        let mut reply = self.agent.get(&url).call()?;
        if reply.status() == 401 && !self.user.is_empty() {
            let challenge = reply
                .headers()
                .get("www-authenticate")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string();
            let answer = if challenge.to_ascii_lowercase().starts_with("digest") {
                let uri = format!("{XC_ROOT}{path}");
                let context = digest_auth::AuthContext::new(&*self.user, &*self.password, &*uri);
                digest_auth::parse(&challenge)?.respond(&context)?.to_header_string()
            } else {
                format!("Basic {}", STANDARD.encode(format!("{}:{}", self.user, self.password)))
            };
            reply = self.agent.get(&url).header("Authorization", answer).call()?;
        }
        if !reply.status().is_success() {
            return Err(format!("HTTP {}", reply.status()).into());
        }
        reply.body_mut().read_to_vec()?;
        let status = reply.headers().get("livescope-status").and_then(|value| value.to_str().ok());
        Ok(status.unwrap_or("0").to_string())
    }

    fn get(&mut self, path: &str) -> bool {
        match self.fetch(path) {
            Err(error) => {
                log(format!("{}: {error}", self.name));
                return false;
            }
            Ok(status) if !status.starts_with('0') => {
                log(format!("{} rejected {path}: {status}", self.name));
            }
            Ok(_) if !self.answered => {
                self.answered = true;
                log(format!("{} is responding", self.name));
            }
            Ok(_) => {}
        }
        true
    }

    fn work(mut self, queue: Arc<Queue>) {
        loop {
            let next = {
                let mut state = queue.state.lock().unwrap();
                state.busy = false;
                queue.changed.notify_all();
                let mut state = queue
                    .changed
                    .wait_while(state, |state| state.commands.is_empty() && !state.quit)
                    .unwrap();
                if state.commands.is_empty() {
                    return;
                }
                state.busy = true;
                state.commands.remove(0)
            };
            let path = String::from_utf8_lossy(&next.data);
            if !self.get(&path) {
                let replaced =
                    queue.state.lock().unwrap().commands.iter().any(|c| c.slot == next.slot);
                if !replaced {
                    self.get(&path); // one retry; a lost "stop" means a runaway camera
                }
            }
        }
    }
}

impl Xc {
    pub fn new(name: &str, ip: &str, port: u16, user: &str, password: &str) -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(2)))
            .http_status_as_error(false)
            .proxy(None) // cameras are on the LAN
            .build()
            .into();
        let client = Client {
            agent,
            name: name.into(),
            base: format!("http://{ip}:{port}{XC_ROOT}"),
            user: user.into(),
            password: password.into(),
            answered: false,
        };
        let queue = Arc::new(Queue::default());
        let worker = queue.clone();
        thread::spawn(move || client.work(worker));
        let mut camera = Xc { name: name.into(), queue };
        let stop = camera.stopped()[0].clone();
        camera.send(&stop); // harmless, and shows at start-up whether the camera answers
        camera
    }
}

impl Drop for Xc {
    fn drop(&mut self) {
        self.queue.state.lock().unwrap().quit = true;
        self.queue.changed.notify_all();
    }
}

fn path(slot: &str, path: String) -> Command {
    command(slot, path.into_bytes())
}

impl Camera for Xc {
    fn name(&self) -> &str {
        &self.name
    }

    fn drive(&self, pan: f32, tilt: f32, zoom: f32, focus: i32) -> [Command; 3] {
        let axis = |axis: &str, velocity: f32, positive: &str, negative: &str| {
            let speed = step(velocity, XC_PT_SPEEDS.len() as i32);
            if speed == 0 {
                return format!("{axis}=stop");
            }
            let direction = if speed > 0 { positive } else { negative };
            let value = XC_PT_SPEEDS[speed.unsigned_abs() as usize - 1];
            format!("{axis}={direction}&{axis}.speed.dir={value}")
        };
        let moves = format!(
            "control.cgi?{}&{}",
            axis("pan", pan, "right", "left"),
            axis("tilt", tilt, "up", "down")
        );
        let speed = step(zoom, XC_ZOOM_MAX);
        let zooming = match speed.signum() {
            0 => "control.cgi?zoom=stop".to_string(),
            sign => format!(
                "control.cgi?zoom={}&zoom.speed.dir={}",
                if sign > 0 { "tele" } else { "wide" },
                speed.unsigned_abs()
            ),
        };
        let focusing = match focus.signum() { 1 => "far", -1 => "near", _ => "stop" };
        [
            path("pan tilt", moves),
            path("zoom", zooming),
            path("focus", format!("control.cgi?focus.action={focusing}")),
        ]
    }

    fn preset(&self, save: bool, number: u8) -> Command {
        let number = number + 1; // XC presets count from 1
        let url = if save {
            format!("preset/set?p={number}&name=preset{number}&ptz=enabled&focus=enabled")
        } else {
            format!("control.cgi?p={number}")
        };
        path(&url.clone(), url) // own slot, so a save is never replaced by a later recall
    }

    fn home(&self) -> Command {
        path("home", "control.cgi?pan=0&tilt=0".into())
    }

    fn focus_mode(&self, auto: bool) -> Command {
        let mode = if auto { "auto" } else { "manual" };
        path("focus mode", format!("control.cgi?focus={mode}"))
    }

    fn send(&mut self, command: &Command) {
        let mut state = self.queue.state.lock().unwrap();
        state.commands.retain(|c| c.slot != command.slot); // re-insert at the back to keep order
        state.commands.push(command.clone());
        self.queue.changed.notify_all();
    }

    fn close(&mut self) {
        let state = self.queue.state.lock().unwrap();
        let _ = self.queue.changed.wait_timeout_while(state, Duration::from_secs(5), |state| {
            state.busy || !state.commands.is_empty()
        });
    }
}

/// One reading of the controller: axes -1..1 and the names of the buttons held.
#[derive(Default, Clone)]
pub struct Input {
    pub pan: f32,
    pub tilt: f32,
    pub zoom: f32,
    pub focus: f32,
    pub buttons: HashSet<&'static str>,
}

pub struct App {
    pub cameras: Vec<Box<dyn Camera>>,
    /// Stick travel around the centre that is ignored, 0..1.
    pub deadzone: f32,
    index: usize,
    level: usize,
    held: HashSet<&'static str>,
    sent: [Command; 3],
    repeat: [bool; 3],
}

impl App {
    /// `cameras` must not be empty.
    pub fn new(cameras: Vec<Box<dyn Camera>>) -> Self {
        let sent = cameras[0].stopped();
        App {
            cameras,
            deadzone: DEADZONE_MAX,
            index: 0,
            level: 2,
            held: HashSet::new(),
            sent,
            repeat: [false; 3],
        }
    }

    /// Current speed level and the number of levels.
    pub fn level(&self) -> (usize, usize) {
        (self.level + 1, SPEEDS.len())
    }

    pub fn camera(&mut self) -> &mut Box<dyn Camera> {
        &mut self.cameras[self.index]
    }

    pub fn stop(&mut self) {
        let stopped = self.camera().stopped();
        for slot in [0, 1, 0, 1, 2] {
            self.camera().send(&stopped[slot]);
        }
        self.sent = stopped;
        self.repeat = [false; 3];
    }

    pub fn tick(&mut self, input: &Input) {
        let pressed: HashSet<&str> = input.buttons.difference(&self.held).copied().collect();
        self.held = input.buttons.clone();
        let count = self.cameras.len();

        let forward = pressed.contains("next");
        if forward != pressed.contains("prev") {
            self.stop();
            self.index = (self.index + if forward { 1 } else { count - 1 }) % count;
            self.sent = self.camera().stopped();
            log(format!("Controlling {}", self.camera().name()));
        }
        let faster = pressed.contains("faster");
        if faster != pressed.contains("slower") {
            self.level = if faster {
                (self.level + 1).min(SPEEDS.len() - 1)
            } else {
                self.level.saturating_sub(1)
            };
            log(format!("Speed {}/{}", self.level + 1, SPEEDS.len()));
        }
        let save = self.held.contains("save");
        for (number, button) in ["a", "b", "x", "y"].into_iter().enumerate() {
            if pressed.contains(button) {
                let camera = self.camera();
                let preset = camera.preset(save, number as u8);
                camera.send(&preset);
                let action = if save { "save" } else { "recall" };
                log(format!("{}: {action} preset {}", camera.name(), number + 1));
            }
        }
        if pressed.contains("home") {
            let home = self.camera().home();
            self.camera().send(&home);
        }
        if pressed.contains("af") {
            let auto = self.camera().focus_mode(true);
            self.camera().send(&auto);
        }

        let speed = SPEEDS[self.level];
        let focus = (input.focus > 0.5) as i32 - (input.focus < -0.5) as i32;
        let curve = |value| curve(value, self.deadzone);
        let (pan, tilt, zoom) = (curve(input.pan), curve(input.tilt), curve(input.zoom));
        let commands = self.camera().drive(pan * speed, tilt * speed, zoom * speed, focus);
        for (slot, command) in commands.into_iter().enumerate() {
            if command != self.sent[slot] {
                if slot == 2 && command != self.camera().stopped()[2] {
                    let manual = self.camera().focus_mode(false);
                    self.camera().send(&manual);
                }
                self.camera().send(&command);
                self.sent[slot] = command;
                self.repeat[slot] = true;
            } else if self.repeat[slot] {
                // UDP can drop packets; a lost "stop" means a runaway camera
                self.camera().send(&command);
                self.repeat[slot] = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn input(change: impl FnOnce(&mut Input)) -> Input {
        let mut input = Input::default();
        change(&mut input);
        input
    }

    fn server() -> UdpSocket {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        server.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        server
    }

    fn packets(server: &UdpSocket) -> Vec<Vec<u8>> {
        let mut buffer = [0; 64];
        std::iter::from_fn(|| server.recv(&mut buffer).ok().map(|n| buffer[..n].to_vec()))
            .collect()
    }

    fn payloads(server: &UdpSocket) -> Vec<Vec<u8>> {
        packets(server).into_iter().map(|packet| packet[8..].to_vec()).collect()
    }

    #[test]
    fn stick_curve() {
        assert_eq!((curve(0.04, 0.05), curve(1.0, 0.05), curve(-1.0, 0.08)), (0.0, 1.0, -1.0));
        assert!(curve(0.06, 0.05) > 0.0 && curve(0.06, 0.08) == 0.0);
        assert_eq!((step(0.0, 24), step(0.001, 24), step(-1.0, 24)), (0, 1, -24));
    }

    #[test]
    fn visca_over_udp() {
        let (sony, other) = (server(), server());
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let camera = |name: &str, server: &UdpSocket| -> Box<dyn Camera> {
            Box::new(Visca::new(socket.clone(), name, server.local_addr().unwrap()))
        };
        let mut app = App::new(vec![camera("sony", &sony), camera("other", &other)]);
        assert_eq!(packets(&sony), [vec![2, 0, 0, 1, 0, 0, 0, 0, 1]]);
        packets(&other);
        let stop = vec![0x81, 1, 6, 1, 1, 1, 3, 3, 0xFF];

        app.tick(&Input::default());
        assert!(payloads(&sony).is_empty(), "idle stick must send nothing");
        for _ in 0..4 {
            app.tick(&input(|i| i.pan = -1.0));
        }
        let moving = payloads(&sony);
        assert_eq!(moving.len(), 2, "held stick: command plus one repeat");
        assert_eq!(moving[0], [0x81, 1, 6, 1, 16, 1, 1, 3, 0xFF]);
        for _ in 0..4 {
            app.tick(&Input::default());
        }
        assert_eq!(payloads(&sony), [stop.clone(), stop.clone()], "release must stop, twice");

        app.tick(&input(|i| i.buttons = HashSet::from(["save"])));
        app.tick(&input(|i| i.buttons = HashSet::from(["save", "b"])));
        app.tick(&input(|i| i.buttons = HashSet::from(["save", "b"])));
        assert_eq!(payloads(&sony), [vec![0x81, 1, 4, 0x3F, 1, 1, 0xFF]], "save preset 2 once");

        app.tick(&input(|i| i.pan = 1.0));
        payloads(&sony);
        app.tick(&input(|i| {
            i.pan = 1.0;
            i.buttons = HashSet::from(["next"]);
        }));
        assert!(payloads(&sony).contains(&stop), "switching cameras stops the old one");
        assert_eq!(payloads(&other)[0][..4], [0x81, 1, 6, 1], "held stick drives the new one");
    }

    #[test]
    fn xc_over_http_with_digest_login() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = log.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 1024];
                while !request.ends_with(b"\r\n\r\n") {
                    match stream.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend(&buffer[..n]),
                    }
                }
                let request = String::from_utf8_lossy(&request).into_owned();
                let reply = if request.to_ascii_lowercase().contains("authorization: digest ") {
                    let path = request.split(' ').nth(1).unwrap_or("");
                    seen.lock().unwrap().push(path.trim_start_matches(XC_ROOT).to_string());
                    "200 OK\r\nLivescope-Status: 0"
                } else {
                    "401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"c\", nonce=\"n\", qop=\"auth\""
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {reply}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
        });

        let mut app = App::new(vec![Box::new(Xc::new("canon", "127.0.0.1", port, "u", "p"))]);
        app.level = SPEEDS.len() - 1;
        let mut after = |input: Input| {
            app.camera().close(); // wait for anything still queued
            log.lock().unwrap().clear();
            app.tick(&input);
            app.camera().close();
            log.lock().unwrap().clone()
        };
        let buttons = |names: &[&'static str]| input(|i| i.buttons = names.iter().copied().collect());

        let moved = after(input(|i| {
            i.pan = -1.0;
            i.tilt = 1.0;
        }));
        assert_eq!(moved, ["control.cgi?pan=left&pan.speed.dir=10000&tilt=up&tilt.speed.dir=10000"]);
        assert_eq!(after(Input::default()), ["control.cgi?pan=stop&tilt=stop"]);
        assert!(after(input(|i| i.zoom = 1.0))
            .contains(&"control.cgi?zoom=tele&zoom.speed.dir=127".to_string()));
        assert!(after(input(|i| i.focus = -1.0))
            .ends_with(&["control.cgi?focus=manual".into(), "control.cgi?focus.action=near".into()]));
        after(Input::default());
        after(Input::default());
        assert_eq!(after(buttons(&["a"])), ["control.cgi?p=1"]);
        after(Input::default());
        assert_eq!(
            after(buttons(&["save", "b"])),
            ["preset/set?p=2&name=preset2&ptz=enabled&focus=enabled"]
        );
        after(Input::default());
        assert_eq!(after(buttons(&["home"])), ["control.cgi?pan=0&tilt=0"]);
    }
}
