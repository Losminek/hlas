# Hlas for Windows

**Dictation. Not typing.**

Hold **Right Ctrl**, speak Czech or English, release: the text lands at your
cursor, in any app. No subscription, no account, no telemetry, no cloud unless
you ask for it.

The Windows twin of [Hlas for macOS](https://github.com/GedeonDrapak/hlas).
Native Rust, no Electron, no runtime: one small `.exe` that idles at a few MB
of RAM.

## Install

Download `Hlas-windows-x64-setup.exe` from the
[latest release](https://github.com/GedeonDrapak/hlas/releases). It
installs per user, needs no administrator rights and registers a normal
uninstaller.

Until the installer is code-signed, Windows shows "Windows protected your PC".
Click **More info > Run anyway**. The source of every line is in this repo.

On first launch a short welcome tour checks the microphone, lets you pick the
engine and download the local model, and gives you a box to try it in.

## How it works

- **Hold Right Ctrl**, speak, release: the text is pasted where your cursor is.
- **Quick-tap Right Ctrl** to keep listening hands-free; tap again to stop.
- **Esc** cancels at any time. **Shift** held at the start gives a plain
  transcript even when Smart text is on.
- Right Ctrl shortcuts (Right Ctrl+C and friends) keep working: pressing
  another key with it cancels the dictation silently.
- Switched to another app while it was transcribing? Hlas does not paste into
  the wrong place; it shows the text in a small window with a Copy button.
- Windows has no Fn key for apps to listen to, so the macOS "hold Fn" gesture
  maps to Right Ctrl. Settings offers Right Alt, Right Shift, Scroll Lock,
  Pause and F13 to F16 instead.

## Engines

| Engine | What runs | Cost |
|---|---|---|
| **Local** (default) | whisper.cpp `large-v3-turbo-q5_0` on this PC. Audio never leaves it. One-time 547 MB download, verified by SHA-256. | free |
| **Groq** | `whisper-large-v3-turbo`, your own API key | about $1 to 3 a month |
| **OpenAI** | `gpt-transcribe`, your own API key | about $8 a month at heavy use |

**Smart text** (optional) reformats the transcript by intent: messages stay
prose, real lists become bullets, procedures become numbered steps. It uses
Groq or OpenAI with the same prompt and safeguards as the macOS app.

## Privacy

- Local engine: audio is processed on this PC and discarded.
- Cloud engines and Smart text: audio or text goes straight to the provider
  you chose. API keys are stored in Windows Credential Manager.
- History (last 50 results) stays in `%LOCALAPPDATA%\Hlas` and can be turned
  off or cleared in Settings. Dictations are kept out of Windows clipboard
  history and cloud clipboard.
- The log never contains transcripts or keys. Hlas never connects anywhere on
  its own; "Check for updates" asks GitHub only when you click it.

## Build

On Windows with the Rust toolchain:

```powershell
winget install LLVM.LLVM Kitware.CMake
cargo build --release
```

`target\release\hlas.exe` is the whole app. `installer\hlas.nsi` packages it
with NSIS. CI builds both on every push and attaches them to tagged releases.

The platform-independent core (audio preparation, text rules, history,
config) is tested on any OS:

```bash
cargo test
```

More for contributors and coding agents: [AGENTS.md](AGENTS.md). Current state
and the hardware test plan: [docs/HANDOFF.md](docs/HANDOFF.md).

## Linux (experimental)

For x64 Ubuntu 22.04+ and Debian 12+, download the .deb or AppImage from the
[latest release](https://github.com/GedeonDrapak/hlas/releases). Local inference
requires AVX2, FMA and F16C.

```bash
sudo apt install ./Hlas-linux-x64.deb
hlas
# Or keep the AppImage in a permanent location:
chmod +x Hlas-linux-x64.AppImage
./Hlas-linux-x64.AppImage
```

Create a custom keyboard shortcut in your desktop settings that runs
`hlas --toggle` (for AppImage, use its absolute path followed by `--toggle`).
Press once to record, again to transcribe and paste. On GNOME, install and enable
`gnome-shell-extension-appindicator` for the tray. On the first Wayland portal
dialog, enable **Remember This Selection** to remember paste permission.

Run `hlas --set-key groq` (or `openai` or `hlascloud`), paste the key on stdin,
then press Enter and Ctrl+D. Keys live in Secret Service (GNOME Keyring or
KWallet); run inside your desktop session with the keyring unlocked. Use the
AppImage path in place of `hlas` if applicable.

The AppImage uses system ALSA, glibc and C++ runtime libraries, just like the
.deb. If FUSE is unavailable, use `./Hlas-linux-x64.AppImage --appimage-extract`
and run `./squashfs-root/AppRun`. Config and models live in
`${XDG_DATA_HOME:-~/.local/share}/Hlas`. File transcription remains available:
`hlas --transcribe recording.wav --out transcript.txt --engine local --language cs`.

Build from `windows/` with `libasound2-dev libclang-dev cmake` installed:
`cargo build --release --locked`. Package an existing binary without downloads:
`bash packaging/linux/build.sh target/release/hlas dist`. AppImage packaging
requires `APPIMAGETOOL` and `APPIMAGE_RUNTIME` pointing to the pinned files
downloaded by CI and verified by `build.sh`. The optional GPU tarball includes
[Vulkan instructions](packaging/linux/VULKAN.md); its CI job is experimental.

## License

MIT. whisper.cpp and the Whisper model are MIT licensed by their authors.
