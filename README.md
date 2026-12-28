# Glide

One mouse and keyboard for several Windows PCs, with drag and drop and a shared clipboard. Push the
mouse out of one screen and it appears on the next PC. Written in Rust, free, and without a server.

**[Download the latest release](https://github.com/rpxexe/glide/releases/latest)**

![Glide showing two connected PCs](docs/images/my-pcs.png)

## Features

- Mouse and keyboard move between PCs at the screen edge or with a shortcut, with smooth vertical and
  horizontal scrolling.
- Drag files, folders and text from one PC to another.
- Copy on one PC and paste on another: text, pictures and files.
- Arrange your PCs by dragging their pictures.
- Always encrypted between your PCs, which are paired with a 6-digit code.
- Optional: control administrator prompts and the sign-in screen, and send Ctrl+Alt+Del.
- Optional: lock, screensaver and shutdown together, and dim the screen you left.
- Signed updates that spread from one of your PCs to the others.

## Setup

1. Download `GlideSetup.exe` and `glide.sig` from the [latest release](https://github.com/rpxexe/glide/releases/latest) into the
   same folder on each PC, and start `GlideSetup.exe`. Windows warns about an unknown publisher, because
   the program has no code-signing certificate. To use Glide without installing, start `glide.exe`.
2. Click **Add a PC** on both PCs. The PC you already use shows a code; type it on the new one.
3. Drag the picture of the other PC to the side where it really stands.

For a third PC, do the same again: the new PC is always the one that types the code.

| Add a PC | Mouse and keyboard |
|---|---|
| ![The pairing code](docs/images/add-a-pc.png) | ![Mouse and keyboard settings](docs/images/mouse-and-keyboard.png) |

### The other PC is not found

This often happens on a new Wi-Fi. Glide shows these steps too, under **How to fix this**. Check them on
both PCs:

1. The PC is on, and Glide is open. Both PCs run the same version.
2. Both use the same Wi-Fi or network. Guest Wi-Fi often keeps PCs apart.
3. Windows treats the network as **Private**. On a Public network it blocks your other PCs:
   1. Open **Settings > Network & Internet**.
   2. Click **Properties** at the network you are connected to.
   3. Under **Network profile**, choose **Private**.

   Do this only on a network you trust, such as at home or in the office, never in a café or hotel.

PCs you added before then connect by themselves within a few seconds. If they do not, enter the other
PC's network address under **Advanced > Addresses of PCs that are not found**.

Glide uses port 24810, TCP and UDP.

## Use

- Push the mouse out of the screen to use the PC on that side, and on to the next one.
- Drag files, folders or text across and drop them there. Drags always copy. Esc cancels.
- Copy on one PC and paste on another. Files are transferred when you paste, so the PC they come from
  must still be connected then.
- **Ctrl+Alt+Backspace** moves the mouse to the other PC and back.
- Windows may hide the icon next to the clock behind the **^** arrow. Drag it from there to the taskbar.
- That icon is blue when connected, grey when alone, and amber when paused.

Settings are saved as you change them. They are also in `%APPDATA%\Glide\settings.txt`, with
explanations, and apply as soon as that file is saved.

## Sign-in and administrator screens

Windows keeps UAC prompts, administrator windows and the login screen away from normal programs. To
control them on a PC, install Glide there, open **Advanced**, click **Sign-in and administrator
screens**, and type its 8-digit code on the other PC under **Add a PC**.

This installs a service that runs as SYSTEM. Whoever has the code's key can do anything on that PC.
The key is separate from the normal one, and only administrators can read it on the PC it opens; the
controlling PC keeps its copy in `%APPDATA%\Glide\protected.txt`. **Stop allowing** removes service
and key. While it is on, the Windows policy `SoftwareSASGeneration` lets services send Ctrl+Alt+Del;
it is put back afterwards. The service uses TCP port 24811, and 24812 while a code shows.

Allow this on a PC as well if you use Task Manager or other administrator windows on it. While one has
the focus, Windows hides the mouse from normal programs, and only this service lets it leave the PC.

## Updates

An installed copy asks paired PCs, and a web folder if you enter one, for a newer version. It accepts
only what is signed with the key that belongs to `update.pub`, never an older version, and asks before
installing, with a message by the clock. So a new release has to be installed on one PC only.

**Check for updates**, in the window and in the menu of the icon by the clock, asks your connected PCs
and the newest release on GitHub right away. Glide contacts GitHub only when you click it.

Where **Sign-in and administrator screens** are allowed, it does not ask: the service there already has
the rights, checks the signature itself, and installs the update once that PC was not used and copied no
files for five minutes. Glide then restarts by itself. Files copied on one PC but not yet pasted on
another have to be copied again. The service takes updates on TCP port 24813, from its own PC only. To
decide yourself, turn off **Get new versions of Glide from my other PCs**; Glide then no longer
looks for updates.

## Limits

- Windows only. Every PC must run the same version of Glide.
- One PC per screen side.
- Do not run Glide as administrator: Explorer cannot drag onto an elevated program.
- With a full-screen program in front, the mouse stays on that PC. Use the shortcut or turn that off.
- From the sign-in screen of a PC where nobody has signed in since it started, the mouse can return but not
  move on to a third PC at the edge. A shortcut for that PC works.
- When a PC is locked, the mouse returns once; push it across again to unlock.
- Backlight dimming and input switching need a monitor with DDC/CI.
- A file edited after it was first pasted must be copied again before pasting it again.
- Text is limited to 4 MB and images to 160 MB.
- Relative paths over 259 characters fail the drag, and linked folders are skipped.

## Build

With [Rust](https://rustup.rs) and its `stable-x86_64-pc-windows-gnu` toolchain, the one Glide is
developed with:

    cargo +stable-x86_64-pc-windows-gnu build --release

The program is then `target\release\glide.exe`. Run the tests with `cargo test`. Three tests are ignored:
one overwrites the clipboard, one needs the internet, and one measures how fast small files are copied.

### Make a release

    (raise `version` in Cargo.toml)
    cargo build --release
    cargo run --example release -- sign <private key file> target\release\glide.exe

This writes `glide.sig` next to the program. `GlideSetup.exe` is a copy of `glide.exe` under that name.
Keep the private key secret and backed up: without it, installed copies can no longer be updated this
way. A fork needs its own key: `cargo run --example release` has a `keygen` command, and `update.pub`
holds the public half.

## Code

| File | Contents |
|---|---|
| `src/core.rs` | Decides which PC has the cursor; no Windows calls, tested with simulated PCs |
| `src/input.rs` | Hooks, injection, and carrying out what `core` decides |
| `src/dnd.rs` | OLE drag and drop on both ends |
| `src/clipboard.rs` | Clipboard sharing |
| `src/files.rs` | Offering and serving files and images |
| `src/link.rs` | Discovery, pairing, and a session with each PC |
| `src/net.rs` | Encryption and messages |
| `src/motion.rs` | Even cursor movement on uneven Wi-Fi |
| `src/wheel.rs` | Even scrolling |
| `src/guard.rs`, `src/service.rs` | Sign-in and administrator screens |
| `src/install.rs`, `src/update.rs`, `src/signing.rs` | Installer and signed updates |
| `src/icon.rs`, `build.rs` | The icon, and putting it into the program file |
| `src/together.rs` | Lock, screensaver, shutdown, dimming, monitor input |
| `src/settings.rs`, `src/gui.rs`, `src/log.rs` | Settings file, tray and windows (`src/gui/`), log |

[docs/ROADMAP.md](docs/ROADMAP.md) lists what is built, what still needs testing on real PCs, and what is
not planned.

Glide is an independent project, not connected with ShareMouse or Bartels Media GmbH. It contains none
of their code.

## License

[MIT](LICENSE)
