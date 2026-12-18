# RustyFiles service acceptance

This record covers VIMG `3580f05` on `gridthumb` with
[RustyFiles `bcfeff48`](https://github.com/punxch/rustyfiles/commit/bcfeff486296a34e677a0c2f4ba603e4c83e46f0)
on `dev`. The local add-on version is 0.3.2. The CLI still reports 0.2.0.
The remaining tests are deferred. Public distribution is outside this acceptance run.

## Verified scope

| Area | Result |
| --- | --- |
| Builds | The default and `in-process-decode` builds compiled on Windows x64 and Apple Silicon. The optional Mac build used a temporary, matching x265 4.2 library and generated an AVIF sequence with VideoToolbox. The packaged HTTP service uses bundled FFmpeg tools. |
| Protocol | The service accepted the private stdin handshake and authenticated loopback calls. Tests covered bad credentials, incompatible versions, fragmented input, repeated tickets, stale selections, and session isolation. |
| Routing | MP4, MKV, MOV, AVI, and WebM samples produced grids. The set included 4K HEVC, portrait, short, Unicode, and space-containing paths. The service rejected a Windows Cloud Files placeholder and a Mac WebDAV video in both request modes. |
| Delivery | A cold automatic request returned a JPEG before the 30-frame AVIF sequence. A warm request reused the sequence. The two formats kept separate cache entries. Mixed subscribers could read at different times and cancel independently. |
| Recovery | Replacement, truncation, missing manifests, unavailable cache directories, and process restart were exercised. On a full 32 MiB Mac test volume, the service reported failure and kept an existing JPEG. After space was freed, the same service produced and reused the animation. |
| Yazi | HTTP ran without Yazi. Both client startup orders worked with Yazi 26.9.1. The Unix regression test interrupted the DDS parent alone and verified that the listener exited while HTTP still answered. A real Mac Yazi run also left no listener. |
| Lifecycle | Parent pipe closure, idle exit, and source release during rendering passed. A Mac service run completed 3,554 repeat selections of one clip in ten minutes and exited about 60 seconds after requests stopped. |
| Installation | Local ZIPs for `x64` and `macos-arm64` included FFmpeg and FFprobe. On both platforms the installer rejected a bad digest, upgraded 0.3.1 to 0.3.2, removed the add-on, and reinstalled the previous version. |

The integration suites ran separately from the unit suites. The extra Mac
integration case exercises Unix signals. The counts below refer to VIMG.

| Platform | Build | Unit tests passed | Unit tests skipped | Integration tests passed |
| --- | --- | ---: | ---: | ---: |
| Windows x64 | Default | 99 | 5 | 8 |
| Windows x64 | In-process decode | 157 | 8 | 8 |
| macOS arm64 | Default | 93 | 5 | 9 |
| macOS arm64 | In-process decode | 134 | 8 | 9 |

Three Windows acceleration tests initially lacked permission to create hard
links. They passed on the same code in an environment that allowed those links.

## Deferred checks

- **Storage.** Verify rejection on a mapped Windows network drive and an
  undownloaded Mac cloud item. Exercise a full Windows cache volume, a real
  interruption during publication, and eviction across a larger video library.
- **Clients.** Verify Yazi terminal rendering separately from DDS delivery.
  The Mac window could not finish listing the test share even with Gridthumb
  disabled. The host eligibility check and HTTP rejection were verified directly.
- **Intermittent failures.** A Mac two-pane run reported `InvalidTransition`.
  An earlier reinstall run returned `failed` on the first preview. Later runs
  passed. The causes remain unknown.
- **Distribution.** Verify dependencies on clean systems and review signing,
  notarization, licenses, and corresponding source delivery before distribution.
  The Windows candidate is unsigned. The Mac host uses an ad hoc signature.

See the [protocol and packaging guide](rustyfiles.md), [HTTP integration tests](../tests/http.rs),
and [host acceptance record](https://github.com/punxch/rustyfiles/blob/dev/tests/gridthumb/ACCEPTANCE.md).
