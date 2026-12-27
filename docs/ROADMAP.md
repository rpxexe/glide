# ShareMouse parity and beyond

How Glide compares with ShareMouse 7. macOS is not planned.

## Built

| Area | ShareMouse features | Where Glide goes further |
|---|---|---|
| Settings and tray | Tray icon, options, start with Windows, hotkeys, speed options, no switching in chosen or full-screen programs | One readable settings file, applied without a restart |
| Setup | Automatic discovery | Pairing with a 6-digit code; encryption cannot be turned off |
| Several PCs | More than two PCs, layout | Files go straight from the PC that has them to the one they are dropped on; layout set on one PC reaches the other |
| Together | Lock, screensaver, shutdown, lock-key sync, dimming, brightness, monitor input | |
| Transfers | Files, folders, text, images | Dragging on and back again; a transfer survives a lost connection of up to 30 seconds |
| Protected screens | UAC prompts, login screen, remote Ctrl+Alt+Del | Off until an administrator allows it, with a key of its own |
| Distribution | Installer, signed updates | Updates also spread between paired PCs, without a server |

## Not yet proven

Automated tests cannot move a real mouse between real PCs or install a service. These need a check by hand:

1. Touchpad scrolling on another PC, vertical and horizontal.
2. Dragging files and text across, back, and to a third PC.
3. Installing, updating an installed copy, and removing it.
4. Leaving a PC while Task Manager has the focus, and Ctrl+Shift+Enter on the other PC.
5. UAC prompt, administrator window, lock screen, login screen after a restart, and Ctrl+Alt+Del.
6. Lock, screensaver and shutdown together, and matching Caps Lock.
7. Dimming, backlight and monitor input, which depend on the monitor.

## Not built

| Feature | What it needs |
|---|---|
| Touch gestures other than scrolling | A way to pass on pinch and swipe; Windows gives programs no hook for them |
| No "unknown publisher" warning | A code-signing certificate |
