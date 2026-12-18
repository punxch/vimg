# RustyFiles preview service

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

The server accepts `static` or `auto` with `image/jpeg` in the requested formats. The only advertised format is `image/jpeg`. A successful `ready` response includes `cacheHit` and an `artifact` with `relativePath`, `width`, `height` and `format`. Check the decoded image against the dimensions and keep file access inside the session directory. On `failed`, `cancelled` or a protocol error, discard the request. Cancel a ticket once its image is in memory. The last subscriber releases the underlying job.

The service exits when stdin closes or after 60 idle seconds. It uses a separate cache and lock from the default DDS transport. The HTTP profile runs one FFmpeg job at a time and admits up to ten jobs across all panes.

## Build a local package

Use the default build and standalone FFmpeg tools for the local ZIP. Run from this repository in PowerShell 7.2 or later. Use a fresh output directory and the actual license file for your FFmpeg build.

```powershell
cargo build --release --locked --bin gridthumb
./scripts/package-rustyfiles.ps1 -Program target/release/gridthumb.exe -Tools D:/ffmpeg/bin -FFmpegLicense D:/ffmpeg/LICENSE -Output E:/fixtures/addon
cargo test --locked
cargo test --locked --test http -- --ignored
```

On Apple Silicon, use `target/release/gridthumb` and native standalone tools. The script checks their linked libraries. It emits a local `addons.json` with one architecture and a SHA-256 digest. Keep the ZIP at its recorded path.

Use a RustyFiles build with the Gridthumb preview setting. Point `RUSTYFILES_ADDONS_MANIFEST` on Windows or `RF_ADDONS_MANIFEST` on macOS at the absolute path of the local manifest. Install the add-on in Settings and turn on Gridthumb in the preview settings. The local ZIP is for testing. Check signing and third-party distribution terms before sharing a package.
