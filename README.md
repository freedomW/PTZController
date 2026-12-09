# PTZ Controller

Drive a Sony BRC-X1000 (VISCA over IP, UDP 52381) and a Canon CR-N700
(XC protocol, HTTP port 80) with a game controller.

## Setup

1. Run `ptz-controller.exe` (double-click it), or `cargo run --release`.
2. In the window, enter each camera's name, protocol and IP address, then **Save and apply**.
   Canon: add the user and password if the camera asks for a login.
3. Allow it through Windows Firewall if asked, and connect the cameras by LAN.

**Find cameras** searches this PC's networks (addresses ending .1 to .254) and lists each camera's
name and model; **Add** puts one in the table. It sends no password. Canon cameras are asked over
their web port 80, so a Canon on another port must be typed in. Sony names come from UDP port
52380, so close Sony's IP setup tool first. A camera set to a different address range will not be
found.

Settings are saved in `%APPDATA%\PTZController\config.json` (the password is plain text, so use
a control-only account if you can). The window must stay open or minimized; closing it stops
the camera and quits.

## Calibration and dead zone

**Calibrate sticks** in the window measures where each stick rests and how far it travels:
let go of both sticks, click **Next**, circle both sticks to the edges, click **Save**. Cameras
are held still meanwhile. The dead zone is then set between 5 and 8 %, and you can change it
with the slider. Calibration is stored per controller in
`%APPDATA%\PTZController\controller.json`.

**Test buttons** shows every button lighting up as you press it. Cameras are held while testing,
so nothing is recalled or overwritten. The stick circles show the dead zone as a small square:
a dot inside it does not move the camera. The right stick's left/right is not used.

## Another PC

Copy `ptz-controller.exe` (from `target/release`) and run it. SDL is built in; the PC may need
the Microsoft Visual C++ Redistributable.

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

The window shows "generic mapping" and logs button numbers as you press them.
Close the app, add overrides to the settings file, for example
`"joystick": {"zoom": 2, "next": 7}`, and start it again. Focus triggers are not available
in this mode.

## License

[The Unlicense](LICENSE) (public domain). Libraries it builds with keep their own licenses.
