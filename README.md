# DeskBridge

[![CI](https://github.com/rainerregan/deskbridge-remote-desktop/actions/workflows/ci.yml/badge.svg)](https://github.com/rainerregan/deskbridge-remote-desktop/actions/workflows/ci.yml)

See and control your Mac from your Windows PC over the local network, in an
ordinary window you can drag to any monitor, resize or make fullscreen. The
Mac's sound plays on the PC, the clipboard is shared both ways, and files
move in either direction. It's written in Rust.

You use two of its programs: an app on each machine.

| Program | Runs on | What it does |
|---|---|---|
| **DeskBridge.app** | the **Mac** | Sits in the menu bar and shares the Mac. Its menu shows the address and password |
| **DeskBridge.exe** | the **PC** | A small window: pick the Mac, type the password, click Connect |

Underneath are two commands, which you can also run yourself:

| Command | Runs on | What it does |
|---|---|---|
| `deskbridge-host` | the **Mac** (also works on Windows) | Captures its displays (one viewer each), sends the parts that changed, replays your mouse and keyboard. DeskBridge.app is this program |
| `deskbridge-viewer` | the **PC** (also builds on macOS/Linux) | Shows the host screen in a window and sends your mouse and keyboard. DeskBridge.exe starts it for you |

```
  PC (you sit here)                           Mac (being controlled)
 ┌────────────────────┐   TCP port 5960   ┌──────────────────────────┐
 │ deskbridge-viewer   │ ◀── screen ────── │ deskbridge-host           │
 │  window + scaling   │ ◀── sound ─────── │  ScreenCaptureKit capture │
 │  speakers           │ ── mouse/keys ──▶ │  CGEvent input            │
 │  H.264 decoding     │ ◀─ clipboard ──▶  │  VideoToolbox H.264       │
 │                     │ ◀─── files ───▶   │                           │
 └────────────────────┘                   └──────────────────────────┘
```

## Quick start

### On the Mac

1. Download the app in Terminal. (After a browser download, macOS blocks
   the unsigned app until you run
   `xattr -dr com.apple.quarantine deskbridge-macos`.)

   ```bash
   curl -LO https://github.com/rainerregan/deskbridge-remote-desktop/releases/latest/download/deskbridge-macos.zip
   unzip deskbridge-macos.zip
   ```

2. Drag `DeskBridge.app` from the `deskbridge-macos` folder to
   **Applications** and open it. It has no window and no Dock icon: look for
   the two small screens in the **menu bar**, at the top right.

3. macOS asks for two permissions the first time. Both are under System
   Settings → Privacy & Security, and both go to **DeskBridge**:
   - **Screen & System Audio Recording**, so it can show the screen and
     send the sound. Quit and reopen DeskBridge afterwards.
   - **Accessibility**, so the PC's mouse and keyboard work.

   The menu says `Allow Screen Recording…` or `Allow Accessibility…` while
   one is missing; click the line to open the right page of System Settings.
   If the macOS firewall asks whether DeskBridge may accept incoming
   connections, click **Allow**.

4. Click the icon. The menu shows what the PC needs:

   | In the menu | What it does |
   |---|---|
   | `Ready for a viewer` | The first line says how things are: ready, how many viewers are connected, or what is wrong |
   | `Copy Address: 192.168.1.23` | The Mac's address. Click to copy it |
   | `Copy Password: abcd-efgh-jkmn` | The password. It stays the same until you choose **New Password**, which also disconnects whoever is connected |
   | **Second Display** | Adds a display in software, in the size of the PC monitor it will be shown on. See [A second monitor](#a-second-monitor) |
   | **Mouse and Keyboard Control**, **Sound**, **Clipboard**, **Files** | What viewers get. Changing one reconnects the viewers with the new setting |
   | **Open at Login** | Starts DeskBridge whenever you log in to the Mac |
   | **Show Log** | What the host has been doing, for when something doesn't work |

After an update, macOS treats the new app as a different program: turn
DeskBridge off and on again under both permissions (or remove it there with
**−** and let it ask again).

### On the PC

1. Download `deskbridge-windows.zip` from the
   [latest release](https://github.com/rainerregan/deskbridge-remote-desktop/releases/latest)
   and unzip it. Use the same release on the Mac and the PC.

2. Open **DeskBridge.exe**. If Windows says it protected your PC, choose
   **More info**, then **Run anyway**. The first time, Windows Firewall may
   ask whether DeskBridge may use the network; allow it on private networks,
   so it can find the Mac.

3. Your Mac appears under **On this network** within a couple of seconds.
   Click it, type the password from the Mac's menu, and click **Connect**
   (or double-click the Mac once its password is remembered).

   - **Remember the password on this PC** keeps it in the Windows Credential
     Manager, so next time it is one click.
   - **Open a window for every display** gives you one window per Mac
     display; untick it for just the main one.
   - If the Mac is not listed (some networks don't pass the search on), type
     the address from the Mac's menu into **Address**. Macs you have
     connected to stay in the list, marked `not answering` while they are
     away; **Forget** removes one and its password.

4. The DeskBridge window gets out of the way while you are connected.
   **Disconnect** in it, or closing it, closes the Mac's windows. Closing
   those windows yourself brings it back.

Keep `deskbridge-viewer.exe` in the same folder: DeskBridge.exe is the front
door, the viewer does the work.

## The Mac from Terminal (host)

Everything the app does can be done with the `deskbridge-host` command,
which has more options (see [Tuning](#tuning)).

1. Get the host. The quickest way is the ready-built one from the
   [latest release](https://github.com/rainerregan/deskbridge-remote-desktop/releases/latest),
   downloaded in Terminal. (After a browser download, macOS blocks the
   unsigned program.)

   ```bash
   curl -LO https://github.com/rainerregan/deskbridge-remote-desktop/releases/latest/download/deskbridge-macos.zip
   unzip deskbridge-macos.zip
   cd deskbridge-macos
   ```

   To build it yourself instead, install the build tools and Rust, then
   build the source:

   ```bash
   xcode-select --install
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   git clone https://github.com/rainerregan/deskbridge-remote-desktop.git
   cd deskbridge-remote-desktop
   cargo build --release -p deskbridge-host
   cd target/release
   ```

2. Run it with a password you choose:

   ```bash
   DESKBRIDGE_PASSWORD='pick-a-password' ./deskbridge-host
   ```

   It prints the Mac's address, for example `192.168.1.23:5960`. Leave out
   the password and it prints a random one each time it starts.

3. Give the permissions macOS asks for. Both go to **Terminal** (or whichever
   terminal app runs the host):
   - **Screen & System Audio Recording**, under System Settings → Privacy &
     Security. Quit and reopen Terminal afterwards. Without it the viewer
     stays black and silent.
   - **Accessibility**, same place. Without it you can see the Mac but not
     control it, and the host logs `viewer input is disabled`. Reconnect the
     viewer after granting it.
   - If the macOS firewall asks whether `deskbridge-host` may accept incoming
     connections, click **Allow**.
   - If macOS asks whether Terminal may paste from other apps, click
     **Allow**. Otherwise text you copy on the Mac can't reach the PC.
   - The first time files go to or from your Downloads, Documents or Desktop
     folder, macOS asks whether Terminal may access it. Click **Allow**; you
     can do that through the viewer.

To put a host you start this way in the menu bar, add `--menu-bar`. The
app's permissions then belong to Terminal, as above.

## The PC from PowerShell (viewer)

1. Get the viewer: download `deskbridge-windows.zip` from the
   [latest release](https://github.com/rainerregan/deskbridge-remote-desktop/releases/latest)
   and unzip it. Use the same release on the Mac and the PC.

   To build it yourself instead, install Rust with the installer from
   [rustup.rs](https://rustup.rs) (on Windows it also offers the Visual
   Studio build tools Rust needs), then build the source:

   ```powershell
   git clone https://github.com/rainerregan/deskbridge-remote-desktop.git
   cd deskbridge-remote-desktop
   cargo build --release -p deskbridge-viewer
   cd target\release
   ```

2. In PowerShell, in the folder with `deskbridge-viewer.exe`, run it with
   the address the host printed:

   ```powershell
   .\deskbridge-viewer.exe 192.168.1.23 --password pick-a-password
   ```

   If Windows says it protected your PC, choose **More info**, then **Run
   anyway**.

Instead of the IP you can usually use the Mac's name with `.local`, e.g.
`.\deskbridge-viewer.exe Your-MacBook.local`. Set `$env:DESKBRIDGE_PASSWORD`
once and you can leave out `--password`.

Don't know the address? `.\deskbridge-viewer.exe --find` lists the hosts
that answer on your network, and `--list-displays` after an address shows
that host's displays.

## Using it

- The window opens as big as the Mac's screen has pixels, or as much of
  that as fits on the monitor. Resize it freely; the image scales and keeps
  its aspect ratio. For a picture with no scaling at all, see
  [A second monitor](#a-second-monitor): a software display the size of your
  PC monitor, shown fullscreen, is pixel for pixel.
- **Ctrl+Alt+Enter** toggles fullscreen on whichever monitor the window is on.
- **Keyboard:** with a Mac host, PC **Ctrl acts as ⌘ Command** (so Ctrl+C,
  Ctrl+V, Ctrl+Tab do what you expect), the **Windows key acts as Control**,
  and **Alt is ⌥ Option**. Use `--no-swap-ctrl-cmd` to keep Ctrl as Control.
- **Switching desktops (Spaces):** while the viewer window is in front, the
  Windows key and its shortcuts go to the Mac instead of Windows. Since Win
  is Control there:

  | On the PC | On the Mac |
  |---|---|
  | Win+← / Win+→ | Move one desktop left / right |
  | Win+↑ | Mission Control |
  | Win+↓ | App Exposé |
  | Win+1, Win+2… | Go to desktop 1, 2… (turn these on under System Settings → Keyboard → Keyboard Shortcuts → Mission Control) |

  Click any other window and the Windows key is the PC's again. Start the
  viewer with `--local-win-key` to always leave it to the PC.
- Windows still keeps Win+L, Ctrl+Alt+Del and Alt+Tab for itself, so those
  never reach the Mac.
- The title bar shows the frame rate, bandwidth and the round trip to the
  Mac (`3 ms ping`). On a home network the ping should stay under 10 ms; if it
  jumps to 100 ms or more, the network is the bottleneck, not DeskBridge.
- Leaving the window releases any keys or buttons still held on the Mac.
- **If the connection drops** (the Mac sleeps, Wi-Fi blips, the host
  restarts), the window stays open with the last picture dimmed and the title
  says `Reconnecting…`. It tries again every 2 seconds and carries on by
  itself once the Mac answers. Close the window to give up.

### A second monitor

The viewer can show each of the Mac's displays in a window of its own, so
two monitors on the PC work like two monitors on the Mac.

If the Mac has only its own screen, the host can add a display in software.
Give it the size of the PC monitor it will be shown on, so it appears pixel
for pixel. In the app, choose that size under **Second Display** in the
menu (and **Off** to take it away); the app adds it again each time it
starts. From Terminal:

```bash
./deskbridge-host --virtual-display 2560x1440
```

macOS now has a second monitor of that size for as long as the host runs.
The host lists it with the others when it starts:

```
  Displays: 0: Built-in Retina Display, 1512x982 at scale 2 (main)  <- shown unless the viewer asks for another
            1: DeskBridge 1, 2560x1440 at scale 1 (software)
```

On the PC, DeskBridge.exe opens a window for every display unless you
untick that. So does one command:

```powershell
.\deskbridge-viewer.exe 192.168.1.23 --all-displays
```

- Put each window on a monitor and press **Ctrl+Alt+Enter** in it for
  fullscreen. The title says which display a window shows.
- Move the pointer into a window to use that display. Click in it before
  typing, so Windows sends the keyboard to that window.
- **Arrange the displays on the Mac to match your desk:** System Settings →
  Displays → Arrange, then drag the new display to the side its PC monitor
  is on. macOS remembers this for next time.
- To move a Mac window to the other display, hover over its green button
  and choose **Move to …** (or use the Window menu). A drag can't cross from
  one viewer window into the other.
- Sound, the clipboard and file transfer go through the first window. The
  others only show their display and send your mouse and keyboard.
- Each window is a viewer of its own: closing one leaves the others open,
  and each reconnects by itself.
- `--display 1` shows just that display. Without either option the viewer
  gets the Mac's main display, or the one the host was started with
  `--display` for.
- A real second monitor attached to the Mac works the same way, without
  `--virtual-display`. Repeat `--virtual-display` for more than one.

The software display uses a part of macOS that Apple doesn't document
(`CGVirtualDisplay`, there since macOS 10.14). If a version of macOS doesn't
have it, the host says so and carries on with the displays it has.

### Clipboard

While a viewer is connected, anything you copy on either machine can be
pasted on the other: copy on the PC with Ctrl+C, paste on the Mac with Ctrl+V
in the viewer window (that's ⌘V, thanks to the key swap), and the other way
round.

- **Text and images** are shared. Formatting (rich text, HTML) arrives as plain
  text. Files and folders aren't shared.
- Only what you copy **during the session** is shared. What was on each
  clipboard when you connected stays where it was.
- Text over 32 MB and images over about 5000×5000 pixels are skipped.
- Both terminals log each transfer, e.g. `clipboard: sending text (42 characters)`.
  The contents themselves are never logged.
- `--no-clipboard` on either side turns it off.

### Sound

Everything the Mac plays comes out of the PC's speakers or headphones.

- It plays on the PC's default output device at the moment the viewer
  starts. To switch, pick another device in Windows, then reconnect.
- The Mac needs macOS 13 (Ventura) or newer, and the same Screen & System
  Audio Recording permission the screen uses.
- The Mac keeps playing its own sound as well.
- The viewer buffers 60 ms of sound to start with. Each time sound arrives
  late (busy Wi-Fi, a big screen update) the buffer grows by 20 ms, up to
  300 ms, so dropouts don't repeat.
- It's 48 kHz stereo, sent uncompressed: about 1.5 Mbit/s while sound plays,
  small next to the screen.
- The terminals log `capturing the Mac's sound` (host) and
  `playing the host's sound on …` (viewer).
- `--no-audio` on either side turns it off. With it on the host, the Mac's
  sound isn't recorded at all.

### Files

- **PC to Mac:** drag files or folders from Explorer onto the viewer window
  (the title says `Drop to send to …`). They go into the Mac's Downloads
  folder.
- **Mac to PC:** select files or folders in Finder and press Ctrl+C (that's
  ⌘C), then press **Ctrl+Alt+D** in the viewer. They go into the PC's
  Downloads folder.
- The title bar shows the progress, then where the files were saved.
  **Ctrl+Alt+X** cancels.
- Folders arrive with everything in them, and files keep their dates. If a
  name is taken, the new item gets " (1)" instead of replacing anything.
- Files appear only once the whole transfer has arrived. Until then they
  wait in a hidden `.deskbridge-partial-…` folder, which a cancelled or
  broken transfer deletes.
- Names Windows doesn't allow are adjusted: `a:b` arrives as `a_b`, `CON` as
  `_CON`. Links inside folders and Finder's `.DS_Store` files are skipped.
  Mac-only details such as permissions and tags aren't kept, so zip an app
  before sending it.
- Transfers are paced: at most 1 MB is in flight ahead of what the other
  side has saved, so the screen, sound and typing stay responsive.
- `--save-to FOLDER` on either side changes where arriving files go.
  `--no-files` on either side turns file transfer off.
- Without a window (from a script, say), the viewer can do one transfer and
  exit. Each display has one viewer at a time, so close its window first:

  ```powershell
  .\deskbridge-viewer.exe 192.168.1.23 --send report.pdf Photos
  .\deskbridge-viewer.exe 192.168.1.23 --fetch
  ```

## Tuning

| Situation | Host flag |
|---|---|
| Default: crisp for typing, H.264 video for scrolling and animation | `--codec auto` |
| Sharper motion on a cable or fast Wi-Fi | `--bitrate 80` (Mbit/s; default 53 for a Retina screen, 13 at point size) |
| Slow Wi-Fi | `--bitrate 15`, and maybe `--resolution points` |
| Wired gigabit, want every frame pixel-perfect | `--codec lossless` |
| No video: JPEG for big changes, as before 0.3 | `--codec jpeg --quality 60` |
| Less CPU and bandwidth, motion a bit less smooth | `--fps 30` (default 60) |
| Always send every Retina pixel, whatever the window size | `--resolution native` |
| Always send the point size (a quarter of the pixels), e.g. on slow Wi-Fi | `--resolution points` |
| Show another display than the main one by default | `--list-displays`, then `--display 1` (a viewer can still ask for any with its own `--display`) |
| Use a second PC monitor as a second Mac monitor | `--virtual-display 2560x1440`, and `--all-displays` on the viewer (see [A second monitor](#a-second-monitor)) |
| Scrolling too fast or slow | `--scroll-speed 2` (default 3 on Mac) |
| No clipboard sharing | `--no-clipboard` on either side |
| No sound | `--no-audio` on either side |
| No file transfer | `--no-files` on either side |
| Watch only (no mouse or keyboard) | `--view-only` on either side; add `--no-clipboard --no-files` to share nothing back |

`auto` sends small changes, like typing, losslessly. When a big part of the
screen changes (scrolling, dragging a window) or the same area keeps changing
(a video, an animation), it sends H.264 video made by the Mac's hardware
encoder, which the PC decodes on its graphics card. Only the 16×16 blocks
that changed are taken from the video, and they're resent losslessly once
they've been still for 0.3 s, so text sharpens again. In a test scroll of a
Retina-sized page, video frames averaged about 50 KB where JPEG took about
690 KB. A viewer that can't decode video (one running on macOS or Linux, or
on a Windows edition without H.264) gets JPEG instead, and the host's log
says so.

On a Retina Mac the default, `--resolution auto`, follows the viewer window:
as soon as the window shows the Mac's screen bigger than its point size (a
1512×982-point MacBook screen in any window larger than that), the host sends
every Retina pixel, so text stays sharp; in a window that size or smaller it
sends the point size, a quarter of the data. The host's log says when it
switches. The viewer opens its window large enough for every pixel when the
monitor has room, so on a 1440p monitor a MacBook screen arrives sharp from
the start. Before 0.5.0 the window opened at the point size and the host
held back until it was 25% bigger, which is why text could look soft.

For the lowest latency, use a cable on at least one side, or keep both on
5 GHz Wi-Fi close to the router.

## Security: read this

- **Everything is encrypted**: the screen, the sound, your keystrokes, the
  clipboard, files, even the Mac's name. The password itself never crosses the network.
- The password is checked with a PAKE (password-authenticated key exchange),
  so someone recording your Wi-Fi can't take the recording away and guess
  the password at leisure. Each guess needs a live connection, and the host
  waits 2 seconds after every wrong one. A long password is still better than
  a short one.
- Both sides prove they know the password, so a fake "host" on your network
  can't trick the viewer into sending it your keystrokes. The viewer says so
  if this check fails.
- Any message that is changed, replayed or dropped on the way breaks the
  connection instead of being accepted.
- Files only move when you start it at the PC: the viewer refuses files it
  didn't ask for. Names from the other side are cleaned so they can't lead
  outside the Downloads folder.
- This is a hobby project and its security has not been reviewed by
  anyone else. It's fine for your home or office network, but **don't forward
  port 5960 to the internet**. To reach your Mac from outside, use a VPN such
  as Tailscale or WireGuard and connect through that.
- **Finding hosts:** a host answers the question "is a DeskBridge host
  here?" on UDP port 5960 with its name, system and port, and only to
  addresses on a local network. That is all anyone learns without the
  password, and an answer that lies gets nowhere: connecting still needs the
  password on both sides. Start the host with `--no-discovery` to stay
  silent; viewers then need the address.
- **Where passwords are kept:** the Mac app keeps its password in
  `~/Library/Application Support/DeskBridge/host.conf`, which only your
  account can read, so it survives a restart. The PC keeps a password only
  if you tick **Remember**, and then in the Windows Credential Manager, not
  in a file. Passwords are never put on a command line or in a log: the
  window hands the password to the viewer through its environment.
- macOS shows its screen-recording indicator while a viewer is connected.
- While a viewer is connected the host runs `caffeinate`, so the Mac's
  display doesn't sleep or lock in the middle of a session, and (on power)
  the Mac itself doesn't go to sleep.

## Limitations

- The Mac has to be awake, logged in and unlocked: macOS doesn't let apps
  capture the login or lock screen.
- **Closing a MacBook's lid puts it to sleep**, whatever DeskBridge does,
  unless an external display, keyboard and power are connected. The viewer
  then shows `Reconnecting…` until you open the lid. Leave the lid open
  (you can turn the brightness all the way down), and keep the Mac on power:
  on battery macOS may still sleep it.
- One viewer per display at a time. A second viewer for the same display
  waits up to 12 seconds for the first to leave; after that it is told the
  display is taken. A viewer that vanishes without saying goodbye (its PC
  slept or lost the network) is dropped after 10 seconds.
- A drag can't cross from one display's window into another's, and a
  software display is always one pixel per point (not Retina).
- Sound goes one way, Mac to PC: the PC's microphone isn't sent.
- You can't drag files out of the window onto the PC. Copy them in Finder
  and press Ctrl+Alt+D instead.
- The PC's own pointer is shown, so the Mac's pointer shape (text cursor,
  resize arrows) doesn't appear.

## How it works

- **Capture:** `xcap`'s video recorder, which uses ScreenCaptureKit on macOS
  and DXGI on Windows. On Retina displays the Mac scales frames down to point
  size, a quarter of the data, unless the viewer reports a window bigger than
  that; then the host restarts the capture at full resolution. The host tells
  the viewer each display's size in pixels, and the viewer opens its window
  at that size, or as much of it as fits.
- **Scaling:** the viewer fits the picture to its window with Lanczos when
  shrinking it, which keeps small text sharpest, and Catmull-Rom when
  enlarging it, which doesn't ring around letters. Several threads share the
  work: on a desktop PC a Retina screen takes 4 to 8 ms.
- **Diffing:** each frame is split into 64×64 tiles. Only tiles that changed
  are sent, with runs of neighbouring tiles merged into rectangles. Single-colour
  areas cost 3 bytes; the rest is LZ4-compressed RGB or JPEG. Encoding runs in
  parallel with `rayon`.
- **Video:** once the viewer says it can decode H.264, big or repeating
  changes go out as one H.264 frame of the whole screen, with a list of the
  16×16 blocks that changed. The Mac encodes with VideoToolbox in its
  low-latency mode (no frame reordering, so every frame leaves at once); a
  host on Windows uses Media Foundation's encoder. The viewer decodes every
  frame with Media Foundation, on the graphics card through DXVA when it can,
  and copies only the listed blocks into its screen, converting BT.709 YUV to
  RGB in parallel. If a frame fails to decode, the viewer asks for a full
  refresh and the host starts the video again from a keyframe. If the encoder
  fails, the host carries on with JPEG.
- **Flow control:** the viewer acks each update and the host stays at most two
  captures ahead. On a slow link you get fewer but fresh frames, not lag.
- **Finding hosts:** the window (and `--find`) sends `DeskBridge?` to the
  network's broadcast addresses and to the hosts it remembers, on UDP port
  5960, every three seconds. Hosts answer with a line of text each. To list
  a host's displays the viewer connects, proves it knows the password, and
  asks for the list in place of a display; that takes no display's seat, so
  it works while other viewers are connected.
- **The two apps:** DeskBridge.exe is a small `egui` window. It doesn't
  contain the viewer: it starts `deskbridge-viewer.exe` once per display and
  reads what each one reports. DeskBridge.app is `deskbridge-host` in an app
  bundle; started that way (or with `--menu-bar`) it serves viewers on
  background threads while the main thread runs the menu (`tray-icon`). The
  menu's switches replace the options the next viewer is served with and
  drop the connected ones, which reconnect by themselves. **Open at Login**
  writes a launch agent to `~/Library/LaunchAgents`.
- **Displays:** a viewer's first encrypted message names the display it
  wants, and the host's answer lists all of them. Passwords are still checked
  one connection at a time, which keeps guessing slow; after that each
  display's session runs in a thread of its own, with its own capture,
  encoder and pointer mapping. `--all-displays` starts one more viewer
  process per display and hands it the password through its environment, not
  its command line. A software display is a `CGVirtualDisplay` with a single
  mode of the size you gave, kept alive by the host process.
- **Input:** the viewer sends physical keys as USB HID codes (layout
  independent) and the pointer as a fraction of the screen. The host maps
  them to macOS key codes and posts them with `enigo` (CGEvent), including
  drag events and double-click counts. On Windows a low-level keyboard hook
  (`WH_KEYBOARD_LL`) takes the Windows key and the keys pressed with it
  before the shell sees them, but only while the viewer window is in front.
- **Staying connected:** the viewer pings the host every second and the host
  answers, which gives the ping in the title. Either side that hears nothing
  for 10 seconds treats the connection as dead, instead of waiting for TCP to
  give up minutes later. The viewer then reconnects with the same window,
  asks for sound again, and passes on anything you copied meanwhile.
- **Clipboard:** each side polls the OS clipboard's change counter four times
  a second (`changeCount` on macOS, `GetClipboardSequenceNumber` on Windows),
  which costs nothing until something is copied. It then reads the contents
  with `arboard` and sends them, with images LZ4-compressed. Whatever arrives
  from the other side is remembered, so it isn't echoed straight back.
- **Sound:** on macOS, ScreenCaptureKit records the system's sound (with a
  tiny 2×2 video stream it requires alongside). On Windows, `cpal` uses
  WASAPI loopback on the default output. The host sends it as 16-bit PCM as
  soon as it's captured, without waiting for frame acks. The viewer plays it
  with `cpal` through a buffer that nudges the playback speed by up to 0.5%
  to stay at its target, which absorbs the two machines' clocks drifting
  apart. The same resampler converts between sample rates.
- **Files:** the viewer starts every transfer: it sends what was dropped,
  or asks the host for the files on its clipboard (read with `arboard`).
  Contents go in 128 KB chunks between the screen updates. The receiver
  confirms what it has written, and the sender stays at most 1 MB ahead.
  Paths travel as lists of names, cleaned on arrival.
- **Encryption:** the two sides run SPAKE2 (on Curve25519) with the
  password, which gives both the same fresh secret only if their passwords
  match. They exchange HMAC-SHA256 proofs derived from it, then derive one
  ChaCha20-Poly1305 key per direction. Every message is encrypted and
  authenticated, with a message counter as the nonce. On a desktop PC,
  packing and encrypting a typical 300 KiB update takes about 0.3 ms, and a
  full 3440×1440 screen about 3 ms.
- **Wire format:** length-prefixed `postcard` messages over TCP, defined in
  `protocol/src/lib.rs`. The handshake is in the clear; everything after it
  is encrypted (`protocol/src/secure.rs`).

| Path | Contents |
|---|---|
| `protocol/` | Messages, framing, key exchange and encryption, HID key codes |
| `protocol/src/discovery.rs` | Finding hosts on the network |
| `protocol/src/conf.rs`, `icon.rs` | Settings files; the icon, drawn in code |
| `clipboard/` | Clipboard sync shared by host and viewer |
| `files/` | File transfer shared by host and viewer |
| `video/` | H.264 encoding and decoding (VideoToolbox, Media Foundation), colour conversion, the test page |
| `host/src/main.rs` | Listener, authentication, capture/send loop |
| `host/src/encode.rs` | Tile diffing; choosing lossless, video or JPEG; encoding |
| `host/src/input.rs`, `keymap.rs` | Replaying mouse and keyboard |
| `host/src/audio.rs` | Sound capture (ScreenCaptureKit, WASAPI loopback) |
| `host/src/menubar.rs` | The Mac's menu bar icon and menu |
| `host/src/virtual_display.rs` | Software displays |
| `launcher/` | DeskBridge.exe: the window, the list of hosts, remembered passwords, starting viewers |
| `scripts/make-mac-app.sh` | Wraps the host in DeskBridge.app |
| `viewer/src/main.rs` | Connecting, reconnecting, network threads, `--snapshot`, `--send` and `--fetch` |
| `viewer/src/keygrab.rs` | Sending Windows-key shortcuts to the host |
| `viewer/src/audio.rs` | Sound playback and its buffer |
| `viewer/src/transfer.rs` | File transfer progress in the title bar |
| `viewer/src/app.rs` | Window, scaling, input capture |
| `viewer/src/screen.rs` | Decoding updates and video into the screen buffer |

## Testing without the Mac

The host also runs on Windows, so you can test both programs on one PC:

```powershell
cargo run --release -p deskbridge-host -- --bind 127.0.0.1 --password test --view-only
cargo run --release -p deskbridge-viewer -- 127.0.0.1 --password test --snapshot shot.png
```

`--snapshot` saves the host screen to a PNG without opening a window, then
reports the sound that arrived, e.g. `Sound: 1.53 s received at 48000 Hz,
peak level 25%`. It doesn't play it. On a PC with two monitors, add
`--all-displays` and it saves one picture per display (`shot.png` and
`shot-display1.png`), each from its own connection to the one host.

When both programs run on one PC, start one of them with `--no-audio` before
opening the viewer window. Otherwise the viewer plays the captured sound back
into the speakers the host is recording, and it echoes louder and louder.

To test video without moving anything, add `--test-pattern` to the host: it
sends a page the size of a Retina MacBook screen that scrolls down and up,
then animates a box, every 8 seconds. Like a Mac, it sends the point size
until a viewer window is bigger than that; add `--resolution native` for
every pixel from the start (a `--snapshot` has no window, so it gets the
point size otherwise). Give the viewer `--snapshot shot.png --snapshot-updates 300`
and it logs each update it receives, `video` or lossless rects.
`cargo test --release -p deskbridge-video bench -- --ignored --nocapture`
times encoding and decoding a scroll on Windows.

`--send` and `--fetch` test file transfer the same way. With the host on
Windows, `--fetch` brings over what's copied in Explorer. Measured with both
programs on one PC: 210 MB went each way in about 0.6 s, and a 2.1 GB file
in 13 s. Over a network the link sets the pace.

The window can be tried the same way. Start the host as above, then
`cargo run --release -p deskbridge-launcher`; build the viewer first, since
the window looks for it next to itself. With `DESKBRIDGE_UI_TEST` set to a
folder, `DESKBRIDGE_UI_TEST_HOST` to the host's address and
`DESKBRIDGE_PASSWORD` to its password, the window connects, disconnects and
closes by itself, saving pictures of each stage and a `report.txt` in that
folder. `DESKBRIDGE_CONFIG` names another folder for its settings.

The menu bar needs a Mac. `deskbridge-host --menu-bar --check` builds the
real menu, clicks through it without a hand on the mouse (a switch, a new
password, a second display on and off) and reports what happened. GitHub
Actions runs that on a Mac for every push, against an app bundle put
together the way a release does it, and shows the result as a notice on the
run.

`cargo test --workspace` runs the unit tests. GitHub Actions also runs them
on a Mac and on Windows for every push (`.github/workflows/ci.yml`); the
badge at the top shows the latest result. `cargo test -p deskbridge-viewer
-- --ignored` also plays a moment of silence through the real output device.

## Making a release

Push a tag that starts with `v`:

```bash
git tag v0.5.0
git push origin v0.5.0
```

GitHub Actions then builds the programs on a Mac (one file each for Apple
Silicon and Intel together) and on Windows, runs the tests on both, wraps
the host in DeskBridge.app and clicks through its menu, and publishes the
zips as a release. The steps are in `.github/workflows/release.yml`.

## Troubleshooting

| Problem | Fix |
|---|---|
| The Mac isn't listed in DeskBridge.exe | Type the address from the Mac's menu into **Address**: connecting doesn't need the list. The search needs both machines on the same network (not a guest Wi-Fi), Windows Firewall to let DeskBridge use private networks, and a host that wasn't started with `--no-discovery` |
| A host is listed as `another version of DeskBridge` | Use the same release on both machines |
| `deskbridge-viewer.exe has to be in the same folder as this program` | Keep the files of the zip together: DeskBridge.exe starts the viewer that sits next to it |
| macOS says DeskBridge.app is damaged or can't be opened | A browser download marked it. Run `xattr -dr com.apple.quarantine` on the folder you unzipped (or on the app), then open it again |
| No icon in the menu bar after opening the app | A crowded menu bar hides icons behind the notch on some MacBooks: quit a few menu bar apps. Otherwise run `DeskBridge.app/Contents/MacOS/DeskBridge --menu-bar` in Terminal and read what it says |
| The menu says `Port 5960 is in use` | Another DeskBridge host is running, perhaps one you started in Terminal. Stop it; the app takes over within five seconds |
| It worked until the app was updated | macOS ties the permissions to the exact program. Under Privacy & Security, turn DeskBridge off and on again for Screen & System Audio Recording and for Accessibility, then quit and reopen it |
| `cannot reach the host` | Check the IP, check that the host is running, and allow it through the Mac firewall |
| `wrong password` | The password is case-sensitive. The app keeps its password until you choose New Password; a host started in Terminal without one makes up a new one every time |
| Black window | Grant Screen Recording to DeskBridge (or to Terminal, if the host runs there), then quit and reopen it |
| You can see the Mac but not control it | Grant Accessibility to DeskBridge (or Terminal), then reconnect. In the app, check that **Mouse and Keyboard Control** is ticked |
| Paste doesn't bring over what you copied | Copy it again after connecting; check both terminals for `clipboard:` lines; make sure neither side runs with `--no-clipboard` |
| No sound | The viewer must log `playing the host's sound on …` and the host `capturing the Mac's sound`. If the host logs `sound is off`, check macOS is 13 or newer and Screen & System Audio Recording is granted. Make sure neither side runs with `--no-audio`, and check the PC's volume and output device |
| Sound crackles or drops out | Usually Wi-Fi congestion: the buffer grows by itself after each dropout. A wired connection or a lower `--bitrate` leaves more room for it |
| Scrolling looks blocky or smeared | Moving areas are video and sharpen 0.3 s after they stop. For sharper motion raise `--bitrate` (say 80 on a cable); if motion stutters on Wi-Fi, lower it (say 15) |
| The host logs `the viewer cannot decode video` | The viewer found no H.264 decoder. On Windows N editions, install the Media Feature Pack. Everything else works; moving content comes as JPEG |
| The host logs `no video` or `video stopped` | The Mac's video encoder refused to start or failed. The host carries on with JPEG; the message says why |
| `no files are copied on the Mac` after Ctrl+Alt+D | Select the files in Finder and press Ctrl+C in the viewer (⌘C) first. Copied text doesn't count |
| `Sending stopped: … Operation not permitted` (or receiving) | macOS blocked Terminal from that folder. Allow it under System Settings → Privacy & Security → Files and Folders, or start the host with `--save-to` another folder |
| `display 1 already has a viewer` | Each display shows in one viewer at a time. Close the other window for that display, or pick another with `--display`. A window that was reconnecting keeps trying by itself |
| `there is no display 2` | The numbers are the ones `deskbridge-host --list-displays` prints, starting at 0. A software display only exists while the host that added it is running |
| The host logs `no 2560x1440 software display: …` | macOS refused to add the display; the message says why. The host carries on with the Mac's real displays. Sizes from 640x480 to 7680x4320 are accepted |
| The pointer moves the wrong way between the two windows | The Mac thinks the displays sit the other way round. Fix it under System Settings → Displays → Arrange |
| `host speaks protocol 9, viewer speaks 8` (or the other way round) | Use the same version on both sides: download both zips from the same release, or rebuild both from the same version of this folder |
| `Reconnecting to … (no answer for 10 s)` | The Mac stopped answering: usually it went to sleep (lid closed, or on battery) or its Wi-Fi dropped. Open the lid, plug it in, and the viewer carries on by itself. The host's log says `the viewer went silent` if it was the PC's side instead |
| Win+←/→ moves Windows windows instead of switching Mac desktops | Click inside the viewer window first so it's in front, and check you didn't start it with `--local-win-key`. The viewer's terminal should say `while this window is in front, the Windows key and its shortcuts go to the host` when it starts |
| Win+←/→ does nothing at all | Look at the viewer's terminal. If it says `Win+ArrowRight went to the host as Control+ArrowRight`, the keys reached the Mac: check that you have more than one desktop (Mission Control, + at the top) and that the shortcuts are on under System Settings → Keyboard → Keyboard Shortcuts → Mission Control. If it says nothing, the PC kept the keys |
| `the host could not prove it knows the password` | Something on your network answered in place of your Mac. Check the address; don't continue on that network until you know why |
| `a message failed its integrity check` | The connection was corrupted or tampered with on the way. Reconnect; if it keeps happening, check your network |
| Windows build fails with `LNK1104: cannot open file` | The folder path is too long for the MSVC linker: build from a shorter path or set `CARGO_TARGET_DIR=C:\t` |
