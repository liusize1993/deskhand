<p align="center">
  <img src="assets/banner.svg" alt="DeskHand" width="720">
</p>

<p align="center">
  <strong>Give any AI a hand on your desktop.</strong><br>
  A tiny Rust agent that lets an AI see and operate a Windows or macOS computer — screenshot, mouse, keyboard, clipboard, windows, shell.
</p>

<p align="center">
  <a href="https://github.com/liusize1993/deskhand/releases"><img src="https://img.shields.io/github/v/release/liusize1993/deskhand?style=flat&color=0071e3" alt="Release"></a>
  <img src="https://img.shields.io/badge/platform-Windows%20%7C%20macOS-1d1d1f?style=flat" alt="Platform">
  <img src="https://img.shields.io/badge/Rust-single%20binary-dea584?style=flat" alt="Rust">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-green?style=flat" alt="MIT License"></a>
</p>

<p align="center">
  <a href="#quick-start">Quick start</a> ·
  <a href="#features">Features</a> ·
  <a href="#how-it-works">How it works</a> ·
  <a href="#command-reference">Commands</a> ·
  <a href="#security">Security</a> ·
  <a href="#faq">FAQ</a>
</p>

---

## What is DeskHand?

An SSH session on Windows runs in session 0, cut off from the desktop: it
cannot see the screen, click GUI apps, read the clipboard, or touch
Credential Manager. DeskHand is a single executable that lives in the
interactive desktop session instead, and takes plain-text commands from any
AI or script that can reach the machine.

No cloud service, no vendor lock-in. Muse, Doubao, GPT, Gemini, Codex — if
it can write a file or send an HTTP request, it can drive your desktop.

## Features

| | |
|---|---|
| **See** | Screenshot as compressed JPEG by default (~100 KB, not 5 MB BMP), PNG/BMP on request, optional downscale |
| **QQ-style capture** | Region crop, box/arrow/text annotation, mosaic, OCR text extraction, color picker, pin-to-screen |
| **Point** | Move, click, right-click, double-click, drag, scroll |
| **Type** | Verbatim Unicode text and key combos (`ctrl+shift+esc`, `cmd+space`) |
| **Clipboard** | Read and write clipboard text — the part SSH can't reach |
| **Windows** | List visible windows, focus by title, read the foreground window |
| **Run** | PowerShell / zsh inside the desktop session, output captured |
| **Notify** | Balloon / Notification Center messages to the person at the desk |
| **Two transports** | Command folder over SSH, or HTTP bound to your Tailscale address only |
| **Tiny** | One Rust binary, zero dependencies, no installer service, starts at logon |

## Quick start

### Windows

Download `deskhand-v0.2.0-windows-x64.zip` from
[Releases](https://github.com/liusize1993/deskhand/releases), unzip, then:

```powershell
.\install.ps1
```

It installs to `%LOCALAPPDATA%\Programs\deskhand\`, registers a logon task,
and starts now. You should see `DeskHand installed and running` with a
session id. Uninstall: `.\install.ps1 -Uninstall`.

### macOS (Intel & Apple Silicon)

Download the matching zip from
[Releases](https://github.com/liusize1993/deskhand/releases), unzip, then:

```sh
./install-macos.sh
```

Grant **Accessibility** and **Screen Recording** permission to `deskhand`
in System Settings → Privacy & Security, or clicks and screenshots will
return `ERR` with a hint.

### First command

Over SSH, drop a command file and read the result:

```bash
ssh user@pc 'powershell -Command "Set-Content $env:LOCALAPPDATA\DeskHand\inbox\1.cmd screenshot"'
# result: %LOCALAPPDATA%\DeskHand\outbox\1.result.txt  (+ 1.jpg)
```

Over Tailscale, skip SSH entirely. The token is generated on first run in
`token.txt` inside the data folder; read it once and hand it to your agents:

```bash
curl http://100.x.y.z:47653/ping
curl -H "Authorization: Bearer <token>" --data-binary "click 500 300" http://100.x.y.z:47653/cmd
curl -H "Authorization: Bearer <token>" "http://100.x.y.z:47653/screenshot?width=1280&quality=80" -o screen.jpg
```

## How it works

```mermaid
flowchart LR
    AI["Any AI / script"] -->|"command file over SSH"| Inbox["inbox/"]
    AI -->|"HTTP + token, Tailscale only"| HTTP["100.x.y.z:47653"]
    Inbox --> Agent["DeskHand<br/>(desktop session)"]
    HTTP --> Agent
    Agent --> Screen["Screenshot · mouse · keyboard<br/>clipboard · windows · shell"]
    Agent -->|"result file / HTTP response"| AI
```

DeskHand polls `inbox/*.cmd` every 200 ms, executes in the desktop session,
and writes `outbox/<id>.result.txt` atomically. The optional HTTP transport
binds **only** to the Tailscale IPv4 address — never LAN, never public — and
requires a bearer token. No Tailscale installed? The HTTP transport stays
off and the command folder still works.

Data folder: `%LOCALAPPDATA%\DeskHand` on Windows,
`~/Library/Application Support/DeskHand` on macOS.

## Command reference

One command per file (or per HTTP POST body). First line is the command;
free-text commands (`type`, `run`, `clipboard_set`, `notify`) take the rest
of the file verbatim. Results start with `OK` or `ERR`.

<details>
<summary><strong>All commands</strong></summary>

| Command | Effect |
|---|---|
| `ping` | Liveness, session id, pid |
| `screenshot [jpg\|png\|bmp] [width] [quality] [x y w h]` | Compressed screenshot (default jpg q82), optional region crop; following lines annotate: `box x y w h [color]`, `arrow x1 y1 x2 y2 [color]`, `text x y words`, `mosaic x y w h [block]`. HTTP `GET /screenshot?width=1280&quality=80` returns the image directly |
| `ocr [x y w h]` | Extract text from the screen or a region (Windows OCR, user-profile language) |
| `color x y` | Pick a pixel color, returns `#RRGGBB` |
| `pin [path]` / `unpin` | Pin an image (default: latest screenshot) topmost on screen; drag to move, right-click to close |
| `move x y` | Move cursor |
| `click x y [right] [double]` | Click |
| `drag x1 y1 x2 y2` | Drag |
| `scroll delta` | Mouse wheel |
| `cursor` | Current cursor position |
| `type` + text | Type verbatim (Unicode) |
| `key ctrl+shift+esc` | Key combo (`enter`, `alt+tab`, `win+r`, `cmd+space`, `f5`, …) |
| `clipboard_get` | Read clipboard text |
| `clipboard_set` + text | Write clipboard text |
| `windows` | List visible windows |
| `focus <title substring>` | Bring a window to the front |
| `foreground` | Foreground window / app |
| `open <path or URL>` | Open with the default handler |
| `run` + script | PowerShell (Windows) / zsh (macOS) in the desktop session |
| `notify` + text | Desktop notification |
| `sysinfo` | Host, user, session, screen size, Tailscale IP |
| `tailscale_status` | `tailscale status` output |
| `wait ms` | Sleep |
| `exit` | Stop the agent |

</details>

## Security

DeskHand is remote control. Treat it that way.

- The HTTP transport binds only to the Tailscale address and requires the
  bearer token. Never expose it through Tailscale Funnel or a port forward.
- Anyone who can write to the inbox folder or present the token can fully
  control the desktop, including running shell commands. Both are credentials.
- It cannot click UAC consent prompts (Windows isolates that desktop) and
  cannot act on the lock screen. That is by design.
- Commands are logged by name, not payload, to `agent.log` in the data folder.

## FAQ

**Do I need Tailscale?**
No. The command-folder transport works over plain SSH. Tailscale only adds
the direct HTTP transport for agents already on your tailnet.

**Which AIs can use it?**
Any that can write a file over SSH or send an HTTP request. The protocol is
plain text; there is no SDK to install.

**Why not just use SSH / RDP / VNC?**
SSH can't see the desktop session. RDP/VNC stream video for a human.
DeskHand gives an AI discrete, scriptable actions with text results.

## Build from source

```sh
cargo build --release
```

Zero dependencies; the Windows and macOS implementations talk to WinAPI and
CoreGraphics directly.

## License

[MIT](LICENSE)
