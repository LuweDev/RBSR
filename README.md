# RBSR
Rolling Buffer Screen Recorder - A Windows screen and audio recorder that continuously encodes gameplay into a rolling in-memory buffer using GPU hardware encoding. Works similar to the 'Save Recent Gameplay' feature on the PlayStation 5.

## Requirements

- Windows 11
- NVIDIA, AMD, or Intel GPU with a hardware video encoder

## Usage

- `Alt+F9`, or hold a controller's Share button: open the overlay.
- `Alt+F10`: save the default recording length.
- Browse and play recordings from the library on the overlay.

Controller support uses GameInput, which ships with Windows 11.

## Building

Requires Rust (stable, MSVC toolchain) and the Visual Studio C++ build tools.

```
cd app
cargo build --release
```

The executable is written to `app\target\release\InstantReplay.exe`.

## License

GPL-3.0-or-later. Third-party notices are in `dist\THIRD-PARTY-NOTICES.txt`.
