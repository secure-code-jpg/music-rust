# Plain Music

Plain Music is a minimal Wayland music player. It plays local MP3, FLAC, Ogg Vorbis, and PCM WAV files with mono or stereo audio at 8–192 kHz. Press Ctrl+O and select one or more files. Playback advances through the selection in the order returned by the file picker.

Choose up to 4,096 files at a time. If a selection exceeds this limit or needs more than 4 MiB for local paths, Plain Music keeps the current queue and playback unchanged.

The media keys and Media Player widget control play, pause, resume, stop, and track navigation through MPRIS. Use Previous or Ctrl+Left to go back one song, and Next or Ctrl+Right to go forward. Going back keeps the upcoming songs in the queue. Stop keeps the remaining queue available. If a track fails, use Next to continue.

Use the timeline or DE Media Player widget to seek through a track with a known duration. Press Left or Right in Plain Music to move ten seconds at a time.

The application and decoder are written in Rust. egui provides the interface, a CPU software rasterizer writes pixels to a Wayland shared-memory surface, and PulseAudio handles audio output. GIO/GLib provide MPRIS and asynchronous playback dispatch. A separate decoder process reads the selected audio file and streams PCM one packet at a time. Before probing the file, the decoder restricts itself to its file and pipe descriptors with Linux seccomp and caps its address space at 256 MiB. The player validates its replies and stops the track if the decoder exits or exceeds a response deadline.

## Flatpak 

With Flathub configured, run the following from the directory containing the bundle. Plasma shows Plain Music under Multimedia.

```sh
flatpak install --user ./PlainMusic.flatpak
flatpak run io.github.secure_code_jpg.PlainMusic
```

The Flatpak requests the Wayland and PulseAudio sockets without direct GPU device access. It uses the system file chooser portal for selected files and Flatpak’s built-in MPRIS rule for the media controls. The PulseAudio socket is a shared audio-server permission. Plain Music opens playback streams only.

The Flatpak uses egui with CPU software rendering for its controls and timeline; it does not use OpenGL or Vulkan. The playback timeline refreshes at 5 Hz (every 200 ms) while playing and visible; this does not change audio playback timing.

## Build the Flatpak

### GitHub Actions (x86-64)

Open [Build Plain Music Flatpak](https://github.com/secure-code-jpg/music-rust/actions/workflows/build-flatpak.yml), select **Run workflow**, choose your branch, and start the run. Relevant source pushes also start a build automatically. After the run succeeds, download `PlainMusic-flatpak-x86_64` from its Artifacts section and extract the ZIP to obtain `PlainMusic.flatpak`. GitHub may require you to sign in to download artifacts.

### Local build

Install `flatpak`, `flatpak-builder`, the AppStream compose tool, `dbus-run-session`, and Rust/Cargo 1.100.1 or newer. For example, on Ubuntu 24.04:

```sh
sudo apt-get update
sudo apt-get install -y appstream dbus-daemon desktop-file-utils elfutils flatpak flatpak-builder
```

With a suitable Rust toolchain installed, from the repository root run:

```sh
cargo --version
rustc --version
dbus-run-session -- sh -eu <<'BUILD'
flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo
./packaging/build-flatpak.sh
BUILD
flatpak install --user ./dist/PlainMusic.flatpak
```

This builds against the Flatpak SDK rather than the host's GTK libraries. The GitHub workflow additionally installs the generated bundle and checks both executables for unresolved shared-library dependencies before uploading it.

The manifest targets KDE Platform and SDK 6.11 and bundles a checksummed GLib release. It pins Rust 1.100.1 for x86-64 and AArch64. The build script vendors the locked crates so Cargo can compile offline inside the build sandbox.

## Native build

Install the GLib, Wayland, xkbcommon and PulseAudio development libraries, then build with `cargo build --locked --release --bins`. Run `./target/release/plain-music` in a Wayland session with an XDG desktop file chooser portal. Keep `plain-music-decoder` alongside the player executable. Playback requires PulseAudio or PipeWire's PulseAudio compatibility service.

Run `cargo audit` to check the locked Rust dependencies against RustSec. PulseAudio comes from the KDE runtime in the Flatpak, and the manifest pins the bundled interface libraries.

## Tests

Run the default suite with `cargo test --locked --all-targets`. Two opt-in tests exercise desktop services separately.

Run the player visibility/timer and MPRIS checks on a private D-Bus session.

```sh
dbus-run-session -- cargo test --locked --bin plain-music desktop_tests -- --ignored
```

For the PulseAudio check, choose a local audio clip under two seconds. This test plays it four times at unity gain. Set the decoder path to your own build if you use a custom target directory.

```sh
cargo build --locked --bins
PLAIN_MUSIC_TEST_DECODER="$PWD/target/debug/plain-music-decoder" \
PLAIN_MUSIC_TEST_CLIP=/path/to/short.wav \
cargo test --locked --bin plain-music repeated_playback -- --ignored
```

## License

GNU General Public License, version 3 only. See [LICENSE](LICENSE).
