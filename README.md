# Plain Music

Plain Music is a minimal Wayland music player. It plays local MP3, FLAC, Ogg Vorbis, and PCM WAV files with mono or stereo audio at 8–192 kHz. Press Ctrl+O and select one or more files. Playback advances through the selection in the order returned by the file picker.

Click **Folder…** or press **Ctrl+Shift+O** to play the audio files directly inside a folder in filename order. Plain Music looks for `.mp3`, `.flac`, `.ogg`, `.oga`, and `.wav` files, ignoring case. It skips subfolders and symbolic links. If the folder has no matching files, the current queue stays in place.

In your file manager, select one or more tracks and choose **Open With → Plain Music**. Set Plain Music as the default for each audio type you want to open by double-clicking. A new selection replaces the queue in the running player. Flatpak forwards only the selected files through the document portal.

Choose up to 2,048 files at a time. If a selection exceeds this limit or needs more than 4 MiB for local paths, Plain Music keeps the current queue and playback unchanged.

After the safety checks, Plain Music starts the first track while the remaining paths load in order. Open **Playlists → Queue** to jump to any loaded track. Choosing another playlist replaces the current load. **Stop** cancels loading and keeps the tracks already added.

If a track is missing, inaccessible, unsupported, or damaged, Plain Music moves on to the next track and shows a skip count. Playback stops at the end of the queue or if the audio output or decoder process fails.

Press `{` to slow down or `}` to speed up in 0.1× steps from 0.1× to 5×. **Backspace** resets playback to 1×. The speed carries over between tracks until you close the player. [libsonic](https://github.com/ZirekHQ/libsonic-rs) preserves pitch when changing speed. Playback at 1× bypasses this processing.

The media keys and Media Player widget control play, pause, resume, stop, and track navigation through MPRIS. Use Previous or Ctrl+Left to go back one song, and Next or Ctrl+Right to go forward. Going back keeps the upcoming songs in the queue.

Use the timeline or DE Media Player widget to seek through a track with a known duration. Press Left or Right in Plain Music to move ten seconds at a time.

The application and decoder are written in Rust. [egui](https://github.com/emilk/egui) provides the interface and PulseAudio handles audio output. A separate decoder process reads the selected audio file and streams PCM one packet at a time. Before probing the file, the decoder restricts itself to its file and pipe descriptors with Linux seccomp and caps its address space at 256 MiB. The player validates its replies and stops the track if the decoder exits or exceeds a response deadline.

## Saved playlists

Choose **Playlists**, enter a name and click **Save**. This saves the entire queue, including played tracks and duplicates, in its original order. Enter an existing name to **Replace** it. To reopen a playlist and play it from the beginning, click its name. Plain Music always starts with an empty queue.

Plain Music stores up to 128 playlists in `$XDG_DATA_HOME/io.github.secure_code_jpg.PlainMusic/playlists/` (by default under `~/.local/share` outside Flatpak). Names can be up to 96 UTF-8 bytes. Each file contains local paths, including any paths granted by the Flatpak portal. Skipping a track leaves the saved playlist intact. To restore revoked access, select the files or folder again and replace the playlist.

## Flatpak

With Flathub configured, run the following from the directory containing the bundle. Plasma shows Plain Music under Multimedia.

```sh
flatpak install --user ./PlainMusic.flatpak
flatpak run io.github.secure_code_jpg.PlainMusic
```

The Flatpak requests only the Wayland and PulseAudio sockets. It uses the system file chooser portal for selected files and folders and Flatpak’s built-in MPRIS rule for the media controls. The PulseAudio socket is a shared audio-server permission. Plain Music opens playback streams only.

Plain Music draws its controls on the CPU and presents them through Wayland shared memory. It redraws on input and player events. While playing, the visible timeline refreshes once per second. Audio playback runs independently.

## Build the Flatpak

### GitHub Actions (x86-64)

Download `PlainMusic.flatpak` and `PlainMusic.flatpak.sha256` from the [latest release](https://github.com/secure-code-jpg/music-rust/releases/latest). Save them together and run `sha256sum -c PlainMusic.flatpak.sha256` before installation.

On Mondays, [Weekly Flatpak](.github/workflows/weekly.yml) publishes the verified `main` build and its SHA-256 checksum if the build is new. Tuesday is a retry. Cleanup runs even without a new build and removes published releases older than two calendar months, keeping the latest release and every Git tag.

For a development build, open [Build Flatpak](https://github.com/secure-code-jpg/music-rust/actions/workflows/build-flatpak.yml) and select **Run workflow**. Leave **release_tag** blank. Extract the single `PlainMusic.flatpak` file from the resulting ZIP within one day. Maintainers can publish both release downloads by running the workflow on `main` with a new version tag such as `v2.0`.

### Local build

Install `flatpak`, `flatpak-builder`, the AppStream compose tool, `dbus-run-session`, and the stable Rust toolchain listed in [Cargo.toml](Cargo.toml). For example, on Ubuntu 26.04:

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

The build uses the Flatpak SDK. The GitHub workflow additionally installs the generated bundle and checks both executables for unresolved shared-library dependencies before uploading it.

The manifest targets KDE Platform and SDK 6.12 and uses the runtime’s Wayland, GIO and PulseAudio libraries. Renovate updates the Rust version and all six x86-64 and AArch64 archive checksums together from the stable release manifest. The build script vendors the locked crates so Cargo can compile offline inside the build sandbox.

## Native build

Install the Wayland client, GLib/GIO and PulseAudio development libraries and pkg-config. Build with `cargo build --locked --release --bins`. Run `./target/release/plain-music` in a Wayland session with libxkbcommon, a session bus and a file chooser portal. Keep `plain-music-decoder` beside the player. Playback requires PulseAudio or PipeWire's PulseAudio compatibility service.

Run `cargo audit` to check the locked Rust dependencies against RustSec.

## Tests

Run the default suite with `cargo test --locked --all-targets`. Two opt-in tests exercise desktop services separately.

Run the MPRIS and timeline state checks on a private D-Bus session.

```sh
dbus-run-session -- cargo test --locked --bin plain-music desktop_tests -- --ignored
```

For the PulseAudio check, choose a local audio clip under two seconds. This test plays it at 1×, 1.5×, 5×, then 1× again at unity gain. Set the decoder path to your own build if you use a custom target directory.

```sh
cargo build --locked --bins
PLAIN_MUSIC_TEST_DECODER="$PWD/target/debug/plain-music-decoder" \
PLAIN_MUSIC_TEST_CLIP=/path/to/short.wav \
cargo test --locked --bin plain-music repeated_playback -- --ignored
```

## License

GNU General Public License, version 3 only. See [LICENSE](LICENSE).
