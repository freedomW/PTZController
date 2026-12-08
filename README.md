# PTZ Controller

Drive a Sony BRC-X1000 (VISCA over IP, UDP 52381) and a Canon CR-N700
(XC protocol, HTTP port 80) with a game controller.

## Setup

1. Copy `config.example.json` to `config.json` and put the camera IP addresses in it (add more entries for more cameras).
2. Canon: if the camera asks for a login, fill in `user` and `password` in `config.json`
   (stored as plain text, so use a control-only account if you can).
3. Sony: connect it by LAN on the same network as the PC.
4. `cargo run --release` (allow it through Windows Firewall on first run).

## Another PC

Copy `target/release/ptz-controller.exe` and `config.json` into one folder and run the exe.
SDL is built in; the PC may need the Microsoft Visual C++ Redistributable.

## Build and test

`cargo build --release` and `cargo test`. Needs Rust, CMake and the Visual C++ build tools.

## Controls (Xbox names; same positions on other pads)

| Control | Action |
|---|---|
| Left stick | Pan / tilt |
| Right stick up / down | Zoom in / out |
| LT / RT | Focus near / far (switches to manual focus) |
| Start | Autofocus |
| LB / RB | Previous / next camera |
| D-pad up / down | Speed (4 levels) |
| A B X Y | Recall preset 1-4 |
| Back + A B X Y | Save preset 1-4 (overwrites; Canon names it preset1-4) |
| Left stick click | Home position |

## Unrecognised controllers

The app says "generic mapping" and prints button numbers as you press them.
Add overrides to `config.json`, for example `"joystick": {"zoom": 2, "next": 7}`.
Focus triggers are not available in this mode.

## License

[The Unlicense](LICENSE) (public domain). Libraries it builds with keep their own licenses.
