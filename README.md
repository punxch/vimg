# gridthumb
CLI for video images. Generate animated video contact sheets fast.
Uses _ffmpeg_.

The optional [Gridthumb desktop panel](desktop/README.md) manages the Yazi DDS
queue from a window or the system tray on Windows and macOS.

![](bbb.540p.avif)

### Command: vcs
Create a new contact sheet for a video.

Extracts capture frames and joins into sheet(s) then encodes into an animated, or static, vcs avif.

```
gridthumb vcs [OPTIONS] -c <COLUMNS> -H <CAPTURE_HEIGHT> -n <NUMBER> <VIDEO>
```

See [examples](examples.md).

### Command: extract
Extract capture bmp images from a video using ffmpeg.

```
gridthumb extract [OPTIONS] -n <NUMBER> <VIDEO>
```

### Command: join
Join same-sized capture images into a single grid image.

```
gridthumb join [OPTIONS] --columns <COLUMNS> --output <OUTPUT> <CAPTURE_IMAGES>...
```

### Command: serve

The default transport is Yazi DDS. RustyFiles launches a separate
[`serve --transport http` session](docs/rustyfiles.md) for JPEG contact
sheets and optional animated AVIF previews. It needs no Yazi process or CLI.

`gridthumb.yazi` starts the long-lived preview service automatically when an
animated preview is first needed. The first DDS handshake discovers a running
service or starts one. When the service advertises a delivery session, subsequent
previews go directly into its queue. Acceptance is acknowledged asynchronously.
If the process exits while a file is still selected, the plugin reconnects and
resubmits that selection, even if the previous process had already accepted it.
Changing files withdraws the outstanding request.

To start the service manually:

```sh
gridthumb serve --capture-backend auto
```

The service is single-instance by default. Starting it again exits successfully
before starting workers or subscribing to DDS. The OS releases the instance lock
when the process exits, including after a crash. Other commands such as `preview`
and `vcs` can still run while the service is active.

On a cache miss, the plugin first shows a static keyframe, then requests the
animated grid. All seek positions for one video version share the position-zero
AVIF and its manifest. A manual seek shows the keyframe for that position for
at least 300 ms before switching back to the grid. Selecting a file with a
published grid goes straight to the animation. Existing position-zero caches
can be reused after upgrading. Static extraction uses one software decoding
thread to avoid hardware-device startup for a single frame. The service uses
its selected backend.
On an empty static cache, builds with `in-process-decode` use `gridthumb preview` to
probe, seek, scale and encode JPEG in one process, with one input open and full
stream discovery. The native path covers a single progressive 8-bit YUV420
H.264/HEVC stream in Matroska or MP4/MOV without autorotation. Cover art, ambiguous
stream selection, discontinuous timestamps and unsupported formats retain the
FFmpeg path and reuse the already-probed metadata.

The native path first seeks to an indexed keyframe at or after the requested
position. It still sends earlier packets to the decoder for parameter processing,
while suppressing picture reconstruction when their PTS is known. If that attempt
fails, it creates a fresh decoder and tries the preceding indexed keyframe once.
Static previews may therefore select a different frame, including an earlier frame
near EOF; preview bounds, JPEG quality and autorotation behavior are preserved.

For large, subtitle-rich Matroska indexes, a bounded Cues reader installs the
complete video index after full stream discovery. This avoids allocating the
subtitle indexes for a single image. Unsupported layouts or inconsistent indexes
retain FFmpeg's normal parser and seek behavior.

Confirmed H.264 IDR and single-layer HEVC IDR/BLA/CRA access units can drain the
decoder immediately, avoiding extra GOP reads to release the preview frame.
NAL boundaries, picture structure and decoded output are checked. Unknown framing,
configuration changes and recovery-point H.264 pictures keep normal draining;
invalid or unsupported output retains the metadata-based FFmpeg fallback.

HEVC source frames with at least 2,073,600 pixels (1080p area) use four slice
threads and skip loop filtering (deblocking and SAO) when every hvcC PPS enables
WPP without tiles. Pixels can differ while size and JPEG quality settings stay
the same. H.264, smaller frames, streams without WPP and unknown configurations
retain filtering and one decoder thread: those cases did not show stable latency
gains from the experimental options. These settings apply only to static
previews; VCS decoding retains its own policy.

`gridthumb preview --output <cache> --skip 0 --max-width 600 --max-height 900 --quality 75 <video>`
prints metadata plus `native_preview` and `preview_written` flags. A successful
JSON response with `preview_written: false` requires fallback, or an upper-bound
seek refresh when `preview_upper_bound` is present. Images are encoded in memory
and published by renaming a completed file in the cache directory.

Add `--timings` to diagnose native preview latency. One `vimg-preview-timing`
JSON line on stderr reports milliseconds for opening, stream discovery, seeking,
reading/decoding, scaling, JPEG encoding and publishing; stdout keeps the same
metadata protocol. `total_ms` covers native preparation and input cleanup, not
process startup or response serialization. Failed or unsupported inputs may
report only the stages reached. Timings are disabled by default and are only
available in builds with `in-process-decode`.
The counters include `packets`, `key_packets`, `pre_target_packets` and
`early_drain`. `target_pts` and `selected_pts` use the video stream's time base;
`seek_mode` and `attempts` describe the final seek path and total attempts.
`cue_index_entries` and `cue_index_points` report installed video entries and
inspected CuePoints when the large-index fast path is used.
`drain_kind` identifies early H.264 IDR or HEVC IDR/BLA/CRA draining, otherwise null.
`decoder_threads` and `skip_loop_filter` report the last opened decoder's policy.
Stage names can repeat after a retry; sum repeated stages when aggregating timings.

Existing static images skip extraction. Their metadata, and installations too old
for `preview`, use `gridthumb probe <video>` or ffprobe. Standard builds report the
missing native capability without starting ffprobe inside `preview`. The plugin
caches unavailable capabilities for the Yazi session; per-file failures do not
disable other files. Update both the executable and plugin, then restart Yazi to
use the combined path.

The plugin publishes `vimg-gridthumb-deliver` messages through Yazi DDS after
negotiation. Older services and manually managed clients use `vimg-gridthumb-request`. The
service receives them with `ya sub`, runs the equivalent of
`gridthumb vcs -c3 -H160 -n9 <video> --output <file-cache>.avif` in-process, and
publishes `gridthumb-avif-ready` back to the requesting Yazi instance with
`ya pub-to`. Duplicate cache requests share one job. By default, one preview
runs while up to nine wait; the newest queued preview runs next. At capacity,
a new request replaces the oldest queued job, preserving jobs already running.
Use `gridthumb serve --jobs 4` (or `-j4`) to increase concurrent previews when batch
throughput matters more than first-preview latency and memory use. `--jobs`
accepts 1 through 10; running and queued jobs together remain capped at ten.
If all ten are already running, a new distinct request receives `busy`.

The plugin marks requests with `latest: true`. Each Yazi instance then keeps
one current preview interest: switching previews removes its previous interest,
and a queued job with no remaining requester is removed. Hovering another file
or switching tabs also sends `vimg-gridthumb-cancel` with the previous `cache`,
including when the new file already has a cache or needs no video preview.
When the last requester leaves, a running job stops at a capture or encoding
checkpoint. On Windows with one service worker, a cancelled native preview
that has submitted all frames can finish SVT-AV1 cleanup in the background.
The next preview can start one libav sampling window while the old encoder
drains. Selecting the same cache again during cleanup schedules a fresh run
after the old temporary file has been removed. A Windows sharing conflict
delays cleanup. If deletion fails permanently, the failure notification and
replayed `failed` receipt both include the absolute temporary path in `error`,
even when the submitted cache key is relative. Removing that path lets the
service resume rendering on the next request. A job that has already
started publishing finishes installing its AVIF and manifest. Shared requests from other
instances and ordinary requests without `latest` remain intact; `gridthumb send`
keeps its batch behavior. Interactive interest and cancellation use the DDS
sender ID, and cancellation only matches that sender's current cache.
When a result is ready, the plugin forces a preview refresh for the hovered
file while preserving its current preview position.

With the native backend on Windows hybrid CPUs, `serve --cpu-policy auto`
(the default) selects the performance cores to keep idle-service preview
latency stable. Core types come from Windows; existing process affinity or
process-default CPU Sets are preserved. Homogeneous CPUs, multiple processor
groups, other platforms and explicit `--capture-backend ffmpeg` keep OS scheduling. Use
`gridthumb serve --cpu-policy all` to keep all allowed cores available, for example
when comparing throughput for batches. This policy only affects the service;
standalone `gridthumb vcs` commands keep OS scheduling.

Copy [`gridthumb.yazi`](gridthumb.yazi) into Yazi's plugin directory and call
`require("gridthumb"):setup()` from `init.lua`. `gridthumb send` remains available
as a command-line DDS publisher for diagnostics and compatibility.

Use an absolute `gridthumb` path if the executable on PATH is an older version:

```lua
require("gridthumb"):setup {
    gridthumb = "D:/tools/gridthumb/target/gridthumb-dev-runtime/gridthumb.exe",
    -- Optional: use the ya executable shipped with the Yazi you are running.
    ya = "D:/Repo/Rust/yazi/target/release-windows/ya.exe",
    -- Optional service settings; defaults to one worker with automatic decoding.
    service_args = { "--jobs", "1", "--capture-backend", "auto" },
}
```

The plugin uses this path for service startup, probing and static previews.
Existing configurations using the `vimg` option can switch to `gridthumb`
and point it at the renamed executable. Set
`auto_start = false` to manage the service manually. Automatic startup requires
an updated `gridthumb` with the `vimg-gridthumb-ping`/`gridthumb-service-ready` DDS
handshake. A service that only supports the original handshake is probed for
each request. With both sides updated, one watcher tracks the current preview.
It checks for a missing acceptance after half a second and queries an unfinished
request after two seconds. Retries reuse the request number, including F5.
The `ya` option passes `--ya <path>` to the service for both DDS
subscription and notifications; without it, the service uses `ya` from PATH.
The CLI must match the running Yazi version, particularly when a custom build
and a package-manager installation coexist.

Bind a cache refresh key in Yazi's `keymap.toml`:

```toml
[[mgr.prepend_keymap]]
on = "<F5>"
run = "plugin gridthumb refresh"
desc = "Regenerate current video preview"
```

F5 regenerates the current position's JPEG and the video's shared AVIF and
manifest. Other positions keep their JPEGs. Windows using the same cache directory
and waiting for that grid receive its completion. A window already displaying
the grid picks up the replacement on its next preview. If generation is already
running, the service schedules a fresh capture after it finishes.
Startup and cache refresh use Yazi's existing plugin, shell and `peek --force`
interfaces; no Yazi source changes or recompilation are needed. Keep the F5
binding in `keymap.toml` so it does not override other plugins' key bindings.

For local Windows plugin development, copy the edited plugin before testing:

```powershell
Copy-Item -LiteralPath gridthumb.yazi/main.lua -Destination "$env:APPDATA/yazi/config/plugins/gridthumb.yazi/main.lua" -Force
```

Use `$env:YAZI_CONFIG_HOME/plugins/gridthumb.yazi` instead when the configuration
directory is overridden. Restart Yazi after copying to reload the plugin.

### Measure resident previews on Windows

Build release tests with `cargo test --release --features in-process-decode --no-run`,
then pass the resulting test executable to the benchmark:

```powershell
python scripts/bench-service.py --test-exe target/release/deps/gridthumb-<hash>.exe --dll-dir D:/ffmpeg-dev/libav-deploy --output-dir .scratch/service-budget --jobs-per-process 50 --max-p95-seconds 1.3 --max-peak-mb 512
```

Use your libav DLL directory and a new output directory for each run. The script
compares immediate jobs with jobs started after ten seconds of process idle time,
records phase timings and CPU/memory observations, and verifies repeated output
and cache reuse. Each process must meet the requested warm P95 and observed peak
working-set budgets; MB means 1,000,000 bytes. Exit 2 reports a budget violation
or relative slowdown. Results exclude DDS transport and do not measure a cold
disk cache. Omitting the absolute budgets checks only relative slowdown.
The summary groups warm jobs by observed other-process CPU use (below 30%,
30% to below 45%, and 45% or higher), with sample counts and phase timings.
These groups help interpret noisy runs; all jobs still count toward acceptance,
and a small group's P95 is not a reliable latency guarantee.

## Install

### Windows x64 release

Download `gridthumb-windows-x64.zip` from a release that includes it. Extract
the whole archive and use its `gridthumb.exe` for both the CLI and Yazi. The
ZIP includes the native DLLs, full FFmpeg fallback tools, and the matching
`gridthumb.yazi` plugin. The plugin needs one absolute Gridthumb path and
the `ya` matching the running Yazi. The standalone `gridthumb.exe` release
asset uses FFmpeg and ffprobe from your installation.
[ZIP installation and Yazi configuration](docs/windows-zip.md)

### Minimal native Windows runtime

Build the executable with FFmpeg 8.1.2 development libraries, then build and
package a small `avfilter` alongside the existing codec/container libraries:

```powershell
$env:PKG_CONFIG_PATH='D:/ffmpeg-dev/ffmpeg-8.1.2-full_build-shared/lib/pkgconfig'
cargo build --profile preview --features in-process-decode
python -B -X utf8 scripts/build-preview-runtime.py --exe target/preview/gridthumb.exe --runtime-dir D:/ffmpeg-dev/libav-deploy --output-dir target/preview-runtime
```

The Cargo `preview` profile inherits release settings and optimizes Rust code
for a smaller executable and fresh-process startup. All subcommands remain
available. The standard `cargo build --release` profile is also supported.

This Windows x64 script requires Python 3.12+, Git Bash, MinGW GCC/make and NASM;
use `--bash`, `--mingw-bin` and `--nasm` to override the tool paths. It verifies the
pinned source SHA-256 and runtime library versions, disables linker timestamps,
records build inputs and file hashes in `manifest.json`, and keeps the source/build cache in
`target/preview-ffmpeg`. The output directory must be new. To package a previously
built minimal DLL independently, add `--filter-dll <path/to/avfilter-11.dll>`;
the same library-version and filter-set checks still apply. An `INCOMPLETE` marker
indicates a failed package check. Nothing is installed globally.

Only `avfilter` is replaced. It retains `buffer`, `buffersink`, `scale`, `format`
and the always-built audio buffer endpoints; all supplied codec, container and
other runtime DLLs are copied unchanged, including the SVT-AV1 capability.
Run `target/preview-runtime/gridthumb.exe` to use the adjacent DLLs. Build provenance
and performance measurements are recorded in [report.md](report.md).

To reproduce the release package, set `FFMPEG_DIR` to the extracted Gyan
8.1.2 full shared SDK before building. Pass its original `bin` directory so
the packager can copy the two command-line tools, their full DLLs and notices.
Run the verification from the repo with your Lua executable.

```powershell
$env:FFMPEG_DIR = 'D:/SDK/ffmpeg-8.1.2-full_build-shared'
$env:PATH = "$env:FFMPEG_DIR/bin;$env:PATH"
cargo build --release --locked --features in-process-decode
python scripts/build-preview-runtime.py --exe target/release/gridthumb.exe --runtime-dir "$env:FFMPEG_DIR/bin" --output-dir target/native-package --release-zip target/gridthumb-windows-x64.zip
python scripts/test-windows-package.py target/gridthumb-windows-x64.zip --lua (Get-Command lua).Source
```

For faster static previews, build the optional `gridthumb-preview` helper. It compiles
the same preview/probe implementation with fewer Rust dependencies. Its private
runtime contains H.264/HEVC/MJPEG decoders, a JPEG encoder, Matroska/MOV demuxers,
and the preview filters. Keep this runtime in its own directory: VCS and the
service need the full `gridthumb` package and its original codec/container libraries.

```powershell
cargo build --locked --profile preview -p gridthumb-preview
python -B -X utf8 scripts/build-static-preview-runtime.py --exe target/preview/gridthumb-preview.exe --source-archive target/preview-ffmpeg/ffmpeg-8.1.2.tar.xz --output-dir target/static-preview-runtime
```

The source archive is cached by the full runtime build above. The helper script
verifies its checksum, builds in `target/static-preview-ffmpeg`, validates the
library versions and component sets, and records toolchain and artifact hashes.
It uses the same Windows build tools and a new output directory. No global
installation is changed. To compare only the EXE change, place the helper in a
separate directory alongside copies of the full runtime's DLLs.

Select the helper explicitly in Yazi's `init.lua` using its absolute path:

```lua
require("gridthumb"):setup({
    preview_helper = "D:/tools/gridthumb/target/static-preview-runtime/gridthumb-preview.exe",
})
```

The plugin calls the helper directly for Matroska/MOV-family extensions; other
extensions use `gridthumb preview`. Missing, old or feature-disabled helpers fall
back to the full command and are skipped for the rest of the session. Per-file
failures retain the existing metadata and FFmpeg fallback path. `gridthumb` and
FFmpeg remain on PATH for these fallbacks and animated previews. Without this
option, the plugin continues to use `gridthumb` for every preview.

Validate preview behavior and compare warm, fresh-process release latency with:

```powershell
python -B -X utf8 scripts/test-preview-fast.py --gridthumb target/preview-runtime/gridthumb.exe --fixtures .scratch/startup/preview-fixtures --output-dir .scratch/startup/preview-check
python -B -X utf8 scripts/test-preview-cues.py --gridthumb target/preview-runtime/gridthumb.exe --fixtures .scratch/startup/cue-fixtures --output-dir .scratch/startup/cue-check
python -B -X utf8 scripts/bench-static-preview.py --baseline <old-gridthumb.exe> --candidate target/preview-runtime/gridthumb.exe --video sample/input.mkv --output-dir .scratch/startup/preview-bench
python -B -X utf8 scripts/test-preview-decode.py --baseline <old-gridthumb.exe> --candidate target/preview-runtime/gridthumb.exe --fixtures .scratch/startup/decode-fixtures --output-dir .scratch/startup/decode-check sample/input.mkv
```

Put FFmpeg/ffprobe on PATH for image checks and full runtime DLLs on PATH for the
baseline. Each benchmark arm receives two warmups and twelve measured calls in
ABBA/BAAB order, with new output files. Add `--timings` for a separate diagnostic
run. This benchmark does not purge the Windows file cache; the RAMMap/ETW cold
measurement procedure and evidence are described in the report. Static tests
record JPEG/RGB differences and require complete decoding, dimensions, metadata
and fallback behavior; `test-static-preview.py --exact` optionally checks the old
image for diagnostics. VCS frame/timeline checks remain unchanged.
The decoder comparison checks selected timestamps, actual thread counts, dimensions
and complete JPEG decoding, and records RGB error/PSNR for visual inspection.
Its optional fixtures cover WPP, disabled WPP, multiple slices and small frames;
fixture hashes are checked before reuse.

On Windows, add `--max-system-cpu 12 --idle-system-cpu 8` to the warm benchmark
to wait for one second of low CPU load before each measured call. A busy call
causes its entire four-call ABBA/BAAB block to be retained and repeated. The JSON
contains both the accepted-block `summary` and `all_samples_summary`; `rows.json`
keeps every measurement and its acceptance status. `--max-blocks` and
`--idle-timeout` bound retries and idle waits. Set these limits before a run;
compare each complete group of measurements separately.

With `--timings`, both summaries also include `stage_distributions_ms` (median,
P95, minimum and maximum per stage), `native_total_ms`, and `outside_native_ms`.
The existing `stages_ms` medians remain available. The outside-native remainder
is wall time minus the reported native span; it includes process creation,
loading, CLI work, output and exit, so it must not be labeled DLL loading time.

### Using Cargo

Install the Rust CLI from this checkout:

```sh
cargo install --locked --path .
```

Or install the branch directly:

```sh
cargo install --locked --git https://github.com/punxch/vimg --branch gridthumb gridthumb
```

### Requirements
**ffmpeg** that's not too old should be in `$PATH`.

### Optional: in-process decoding

The default build requires only the `ffmpeg` executable. An optional build
capability enables faster in-process decoding through ffmpeg's libav
libraries:

```sh
cargo install --locked --path . --features in-process-decode
```

This adds **libav development libraries** as a build-time dependency
(`libavcodec-dev`, `libavformat-dev`, `libavfilter-dev`, `libavutil-dev`,
`libswscale-dev` on Debian/Ubuntu; installed automatically with `brew install
ffmpeg` on macOS). The runtime still requires the `ffmpeg` executable as a
fallback.

## Capture Backends

Gridthumb supports multiple capture backends for frame extraction. The backend is
selected with `--capture-backend`:

| Policy | Behavior |
|--------|----------|
| `ffmpeg` *(default)* | The current production path. Starts one ffmpeg subprocess per sampling point. Always available. |
| `libav` | In-process software decoding through ffmpeg's libavcodec. **Requires `--features in-process-decode` at build time.** |
| `videotoolbox` | Apple VideoToolbox hardware decoding. **macOS only. Requires `--features in-process-decode`.** |
| `auto` | Tries VideoToolbox, then software libav, then FFmpeg. The first successful backend is used; failures cascade automatically. |

```sh
# Use the automatic fallback chain
gridthumb vcs -c3 -H160 -n9 --capture-backend auto video.mkv

# Force the current production backend (compatibility / rollback)
gridthumb vcs -c3 -H160 -n9 --capture-backend ffmpeg video.mkv
```

Named backends (`ffmpeg`, `libav`, `videotoolbox`) are **fail-fast**: if the
selected backend cannot complete the job the command fails immediately. Only
`auto` permits fallback.

### Capture Concurrency

The `-T` flag controls how many sampling points are captured concurrently:

```sh
# Auto (default: all sampling points run in parallel)
gridthumb vcs -c3 -H160 -n9 -T0 video.mkv

# Limit to 4 concurrent ffmpeg processes
gridthumb vcs -c3 -H160 -n9 -T4 video.mkv
```

`-T 0` (the default) means unbounded concurrency — all capture points run
simultaneously. An explicit `-T <N>` caps the number of concurrent decoders
without changing the output.

## Minimum supported rust compiler
Maintained with [latest stable rust](https://gist.github.com/alexheretic/d1e98d8433b602e57f5d0a9637927e0c).
