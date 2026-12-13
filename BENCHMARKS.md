# Plain Music performance validation

Compared the current playback changes with v0.2.6 (commit `8f7bab1`).
Both release binaries used Rust 1.100.1, GTK 4.18.6, a headless Weston
session with software rendering, and a private PulseAudio 17 null sink
with a 48 kHz stereo output. Timing probes lived in separate test builds.

| Measurement | v0.2.6 | Performance changes |
| --- | ---: | ---: |
| Launch to first paint, median of five runs | 1,000 ms | 55.4 ms |
| Idle PSS after first paint, median of five runs | 127.2 MiB | 19.1 MiB |
| Previous stream drained to next track start, median of three runs | 44.7 ms | 5.6 ms |
| Timeline callbacks during a 1.2-second pause | 12 | 0 |
| Paused seek request to UI acknowledgement, one run per build | 84.7 ms | 0.62 ms |

The startup comparison uses software OpenGL (NGL) for the baseline and
Cairo for the new Flatpak default. Both builds used Cairo for the playback
measurements. The transition test queued two short WAV clips. The pause
test used a 30-second stereo WAV and exercised seeking while paused,
resuming, and stopping. The transition and seek values measure UI events.
Speaker latency and installed Flatpak startup on KDE remain to be measured.

## Repeated playback and recovery

Each build played two batches of 16 short tracks in the same window,
cycling through WAV, FLAC, MP3 and Vorbis. The table shows idle process
memory after each batch. PSS counts private memory and a proportional
share of shared pages.

| Build | PSS after 16 | PSS after 32 | Anonymous PSS after 16 | Anonymous PSS after 32 |
| --- | ---: | ---: | ---: | ---: |
| v0.2.6 | 21,685 KiB | 21,689 KiB | 6,352 KiB | 6,356 KiB |
| Performance changes | 21,537 KiB | 21,577 KiB | 6,216 KiB | 6,256 KiB |

All four samples showed 10 open file descriptors, seven threads and zero
remaining decoder processes. PSS rose by 40 KiB over the second batch
on the updated build. Two snapshots cannot rule out a slow memory leak.

In a separate run, both builds reported an error for a text file with a
WAV extension. Selecting Next and pressing Play started the following
FLAC track successfully.

## Build and security review

The locked release build and all Cargo test targets passed. The worker
reports completion after releasing its decoder and audio stream. The
bounded notification channel wakes the UI for changes in duration, seek
results, and track completion. The decoder replies retain their packet
bounds and deadlines. The decoder process, its seccomp policy, the PCM
format, PulseAudio buffering, and Flatpak permission flags match v0.2.6.

Cargo Deny found no RustSec advisory failures in the locked Linux
dependency graph at advisory database revision `9af89d8`. It reported
the existing yank of `pin-project-lite` 0.2.18. The PR uses the registry
versions recorded in v0.2.6.

## Background timeline updates

Compared commit `6a944a7` with the visibility-aware timer. Both instrumented
release builds ran under KWin 6.3.6 on a virtual Wayland output with GTK
4.18.6, Cairo, Rust 1.100.1 and a private PulseAudio 17 null sink. Both used
the same 48 kHz stereo WAV at unity gain. Probes counted timer callbacks
in memory. The table gives medians of three runs per build and state.

| State | Build | Callbacks | CPU ms | Context switches | PSS KiB |
| --- | --- | ---: | ---: | ---: | ---: |
| Visible, 2 s | Before | 20 | 25.69 | 247 | 19,395 |
| Visible, 2 s | After | 20 | 28.30 | 287 | 19,238 |
| Unmapped, 6 s | Before | 60 | 15.60 | 779 | 19,257 |
| Unmapped, 6 s | After | 0 | 11.91 | 705 | 19,114 |
| Minimized, 6 s | Before | 60 | 16.46 | 790 | 19,419 |
| Minimized, 6 s | After | 0 | 14.68 | 746 | 19,287 |

CPU time and voluntary plus involuntary context switches cover the player
threads from Linux procfs, excluding the decoder and compositor. PSS is
the player's end-of-interval reading. The short samples varied. Hardware
power counters were unavailable, so battery savings remain unmeasured.

All unmapped runs stopped the timer. KWin kept the minimized widget mapped.
GTK reported suspension in two of three minimize runs after the change
(0, 0 and 60 callbacks). Repeated KWin-driven minimization confirmed that
GTK sometimes continued reporting an unsuspended window. In that case the
timer stays active so a visible window never freezes merely for losing focus.

After five hide/show cycles, the restored timeline ran 10 times in one second.
Paused, stopped and finished checks saw no timer callbacks. MPRIS seeking
and track changes worked while hidden. In a separate visibility-cycle test,
each build produced 588 consecutive 10 ms blocks of monitor audio without
a silent block. This check cannot exclude shorter glitches or measure speaker
output.
