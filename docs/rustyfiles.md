# RustyFiles preview service

See the [acceptance record](rustyfiles-acceptance.md) for the tested builds,
known limitations, and remaining checks.

RustyFiles starts `gridthumb serve --transport http` on demand. The program reads a single UTF-8 JSON line from a private stdin pipe. The parent keeps the pipe open for the lifetime of the service. A terminal launch without this message will wait for input.

## Protocol 1

The host creates an empty private cache directory. It sends `protocolMajor` set to 1, the absolute `cacheDir`, a fresh `session` identifier and a `token` of 32 random bytes encoded as 64 hex digits. The child writes one JSON line containing the session, protocol major and loopback port.

Send one HTTP/1.1 POST per connection to `http://127.0.0.1:<port>/rpc`. Set `Host` to that address and port, `Authorization` to `Bearer <token>` and `Content-Type` to `application/json`. Supply a content length of at most 65,536 bytes. Use a separate JSON-RPC 2.0 ID for each call.

| Method | Parameters | Result |
| --- | --- | --- |
| `capabilities` | `protocolMajor` | `protocolMajor`, `version`, `formats` |
| `preview.submit` | `pane`, `seq`, `ticket`, absolute local `path`, `mode`, `formats` | `accepted` |
| `preview.wait` | `ticket`, `after`, `waitMs` | `ticket`, `seq`, `rev`, `state`, `final` and optional result fields |
| `preview.cancel` | `pane`, `seq`, `ticket` | `cancelled` |

Use a unique ticket and an increasing JavaScript-safe integer sequence per pane. A retry must keep all submission parameters. Start with `after` set to 0 and carry forward the latest revision. Use one outstanding wait per ticket. The server caps each wait at one second. Ignore repeated revisions.

The service advertises `image/jpeg` and `image/avif-sequence`. Include `image/jpeg` in every submission. A `ready` response includes `cacheHit` and an `artifact` with `relativePath`, `width`, `height`, and `format`. Keep all file access inside the session directory. Check the actual format and dimensions before displaying a grid.

| Request | First successful response | Next response |
| --- | --- | --- |
| `static`, or `auto` with JPEG only | Final JPEG | None |
| `auto` with both formats and a valid animation in the cache | Final AVIF sequence | None |
| `auto` with both formats on a cache miss | JPEG with `final=false` | Final AVIF sequence or a terminal error |

Read the JPEG before calling `preview.wait` with `after` set to its revision. This call requests the upgrade. The worker waits 200 ms before starting a new animation. Other subscribers can join the same job. Each subscriber can still read its own JPEG until it requests the upgrade.

Keep the JPEG if the upgrade fails. If a direct AVIF hit fails to decode, submit one `static` request with a new ticket and higher sequence. Cancel a ticket after reading its final image, or when the pane no longer needs it. Cancelling the last subscriber stops the job.

The service stores JPEG and AVIF grids in separate `assets/<key>` directories as `grid.jpg` and `grid.avif`. Each file has a 16 MiB limit. The AVIF profile uses nine 1.5-second samples and produces 30 frames at 20 fps. FFprobe checks decoded frame dimensions, presentation times, and durations before the service publishes the manifest. The service repeats the check after a restart and verifies the file digest and manifest on each cache hit.

The service exits when stdin closes or after 60 idle seconds. It uses a separate cache and lock from the default DDS transport. The HTTP profile runs one FFmpeg job at a time and admits up to ten jobs across all panes.

## Build a local package

Use the default features and standalone FFmpeg tools for the local ZIP. Animation requires an FFmpeg build with the `libsvtav1` encoder and an FFprobe build that decodes AVIF sequences. Run from this repository in PowerShell 7.2 or later. Use a fresh output directory and the actual license file for your FFmpeg build.

On Windows x64, link the Visual C++ runtime statically. The packager checks direct imports in the staged files so an installed runtime cannot hide a missing DLL. Set the build flag in a dedicated PowerShell session.

```powershell
$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = '-C target-feature=+crt-static'
cargo build --release --locked --target x86_64-pc-windows-msvc --bin gridthumb
./scripts/package-rustyfiles.ps1 -Program target/x86_64-pc-windows-msvc/release/gridthumb.exe -Tools D:/ffmpeg/bin -FFmpegLicense D:/ffmpeg/LICENSE -Output E:/fixtures/addon
cargo test --locked --target x86_64-pc-windows-msvc
cargo test --locked --target x86_64-pc-windows-msvc --test http -- --ignored
```

On Apple Silicon, run `cargo build --release --locked --bin gridthumb`. Use `target/release/gridthumb` and native standalone tools. The script checks their linked libraries. It emits a local `addons.json` with one architecture and a SHA-256 digest. Keep the ZIP at its recorded path.

Use a RustyFiles build with the Gridthumb preview setting. Point `RUSTYFILES_ADDONS_MANIFEST` on Windows or `RF_ADDONS_MANIFEST` on macOS at the absolute path of the local manifest. Install the add-on in Settings and turn on Gridthumb in the preview settings. The local ZIP is for testing. Check signing and third-party distribution terms before sharing a package.
