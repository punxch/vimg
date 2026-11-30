# Gridthumb for Windows x64

Extract the entire `gridthumb-windows-x64.zip` to a permanent directory, for example
`D:/Tools/Gridthumb`. Keep the DLLs next to `gridthumb.exe` and the full FFmpeg
tools in `fallback/`. The CLI and the bundled Yazi plugin can use these tools
without adding anything to the system PATH.

To generate an animated contact sheet from PowerShell, run

```powershell
& 'D:/Tools/Gridthumb/gridthumb.exe' vcs -c3 -H160 -n9 'D:/Videos/example.mkv' --output 'grid.avif'
```

## Yazi setup

1. Copy the included `gridthumb.yazi` folder to `plugins/` in your Yazi configuration
   directory (normally `%APPDATA%/yazi/config` on Windows).
2. Set the executable path in that directory's `init.lua`. The plugin uses the
   `ya` from your Yazi installation for DDS. If it is outside PATH, also set
   `ya` to its absolute path in the same table.

   ```lua
   require("gridthumb"):setup {
       gridthumb = "D:/Tools/Gridthumb/gridthumb.exe",
   }
   ```

3. Add these video rules to the existing `[plugin]` settings in `yazi.toml`.
   Put them ahead of other rules matching the same MIME type.

   ```toml
   [plugin]
   prepend_previewers = [{ mime = "video/*", run = "gridthumb" }]
   prepend_preloaders = [{ mime = "video/*", run = "gridthumb" }]
   ```

4. Restart Yazi and select a video. The plugin shows the static preview first
   and starts `gridthumb serve` when it needs the animated grid.

`manifest.json` lists binary hashes. See `LICENSE` for Gridthumb,
`FFMPEG-SOURCE.txt` for the native filter build, and `fallback/LICENSE` and
`fallback/README.txt` for the bundled FFmpeg distribution.
