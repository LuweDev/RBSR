# RBG Recorder

A Windows screen and audio recorder that continuously encodes gameplay into a rolling in-memory buffer using GPU hardware encoding. A hotkey saves the last N seconds of the buffer to an MP4 file.

Works similarly to the "Save recent gameplay" feature on PlayStation 5. Not affiliated with Sony.

## Requirements

- Windows 11
- NVIDIA, AMD or Intel GPU with a hardware video encoder

## Usage

- `Alt+F9`, or hold the controller's Share/View button: open the overlay and pick a length to save.
- `Alt+F10`: save the default length.
- Clips are saved to `Videos\Instant Replay\<game>`. Browse and play them from the library on the overlay.
- The tray icon has Save, Pause, Clips folder and Quit.

Controller support uses GameInput, which ships with Windows 11. Keyboard and mouse work without it.

## Building

Requires Rust (stable, MSVC toolchain) and the Visual Studio C++ build tools.

```
cd app
cargo build --release
```

The executable is written to `app\target\release\RBSR.exe`.

The version lives in one place, `version` in `app/Cargo.toml`: the exe's file version and the updater both read it. Tag each GitHub release with that same number (for example `v1.4.0`) and attach the matching `RBSR.exe`, otherwise the updater can offer an older build as new.

## License

GPL-3.0-or-later. Third-party notices are in `dist\THIRD-PARTY-NOTICES.txt`.
