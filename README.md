# Plain Music

Plain Music is a minimal Wayland music player for KDE Plasma. It plays local MP3, FLAC, Ogg Vorbis, and PCM WAV files with mono or stereo audio at 8–192 kHz. Press Ctrl+O and select one or more files. Playback advances through the selection in the order returned by the file picker.

On KDE Plasma, the media keys and Media Player widget control play, pause, resume, stop, and track navigation through MPRIS. Use Previous or Ctrl+Left to go back one song, and Next or Ctrl+Right to go forward. Going back keeps the upcoming songs in the queue. Stop keeps the remaining queue available. If a track fails, use Next to continue.

Use the timeline or KDE’s Media Player widget to seek through a track with a known duration. Press Left or Right in Plain Music to move ten seconds at a time.

The application and decoder are written in Rust. GTK provides the interface and PulseAudio handles audio output. A separate decoder process reads the selected audio file and streams PCM one packet at a time. Before probing the file, the decoder restricts itself to its file and pipe descriptors with Linux seccomp and caps its address space at 256 MiB. The player validates its replies and stops the track if the decoder exits or exceeds a response deadline.

## Flatpak on Fedora KDE

With Flathub configured, run the following from the directory containing the bundle. Plasma shows Plain Music under Multimedia.

```sh
flatpak install --user ./PlainMusic.flatpak
flatpak run io.github.secure_code_jpg.PlainMusic
```

The Flatpak requests the Wayland and PulseAudio sockets plus DRI GPU access. It uses the system file chooser portal for selected files and Flatpak’s built-in MPRIS rule for the media controls. The PulseAudio socket is a shared audio-server permission. Plain Music opens playback streams only.

On systems that use software graphics, you can reduce renderer memory by selecting Cairo.

```sh
flatpak run --env=GSK_RENDERER=cairo io.github.secure_code_jpg.PlainMusic
```

## Build the Flatpak

Install `flatpak`, `flatpak-builder`, the AppStream compose tool, and stable Rust 1.100.1 or newer. Configure the Flathub remote for your user before building.

```sh
./packaging/build-flatpak.sh
flatpak install --user ./dist/PlainMusic.flatpak
```

The manifest targets KDE Platform and SDK 6.11 and bundles checksummed GTK, GLib, and Pango releases. It pins Rust 1.100.1 for x86-64 and AArch64. The build script vendors the locked crates so Cargo can compile offline inside the build sandbox.

## Native build

Install the GTK 4.24 and PulseAudio development libraries, then build with `cargo build --locked --release --bins`. Run `./target/release/plain-music` in a Wayland session. Keep `plain-music-decoder` alongside the player executable. Playback requires PulseAudio or PipeWire's PulseAudio compatibility service.

Run `cargo audit` to check the locked Rust dependencies against RustSec. PulseAudio comes from the KDE runtime in the Flatpak, and the manifest pins the bundled interface libraries.

## License

GNU General Public License, version 3 only. See [LICENSE](LICENSE).
