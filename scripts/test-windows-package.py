"""Exercise the shipped Windows ZIP with no FFmpeg installation on PATH."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import zipfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--lua", type=Path, required=True, help="Lua interpreter for the packaged Yazi plugin test")
    args = parser.parse_args()
    lua = args.lua.resolve(strict=True)
    scripts = Path(__file__).resolve().parent
    env = {key: value for key, value in os.environ.items() if not key.startswith("VIMG_")}
    env["PATH"] = str(Path(os.environ["SystemRoot"]) / "System32")

    with tempfile.TemporaryDirectory(prefix="gridthumb release ") as temporary:
        work = Path(temporary)
        package = work / "Installed with spaces"
        with zipfile.ZipFile(args.archive) as archive:
            archive.extractall(package)
        exe = package / "gridthumb.exe"
        ffmpeg = package / "fallback/ffmpeg.exe"
        ffprobe = package / "fallback/ffprobe.exe"

        def run(*argv):
            process = subprocess.run(argv, cwd=work, env=env, capture_output=True, text=True,
                                     encoding="utf-8", errors="replace", timeout=120)
            if process.returncode:
                raise RuntimeError(f"{argv} exited {process.returncode}\n{process.stdout}\n{process.stderr}")
            return process

        video = work / "sample clip.mkv"
        run(ffmpeg, "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=24",
            "-t", "6", "-c:v", "libx264", "-g", "12", video)
        assert json.loads(run(exe, "probe", video).stdout)["native_probe"]
        jpeg = work / "sample preview.jpg"
        static = json.loads(run(exe, "preview", video, "--output", jpeg).stdout)
        assert static["native_preview"] and static["preview_written"], static
        assert run(ffprobe, "-v", "error", "-show_entries", "stream=codec_name",
                   "-of", "csv=p=0", jpeg).stdout.strip() == "mjpeg"

        for name, backend, options in [
            ("default", "libav", []),
            ("forced", "ffmpeg", ["--capture-backend", "ffmpeg"]),
            ("custom-filter", "ffmpeg", ["--vfilter", "hflip"]),
        ]:
            avif = work / f"{name}.avif"
            result = run(exe, "vcs", "-c3", "-H160", "-n9", *options, video, "--output", avif)
            assert f"capture selected backend={backend}" in result.stderr, result.stderr
            streams = json.loads(run(ffprobe, "-v", "error", "-count_frames", "-show_entries",
                                     "stream=codec_name,height,nb_read_frames", "-of", "json", avif).stdout)
            assert any(s.get("nb_read_frames") == "30" and s["codec_name"] == "av1" and s["height"] == 480
                       for s in streams["streams"]), streams

        # extract always invokes both the ffprobe crate and an FFmpeg subprocess.
        captures = work / "captures"
        run(exe, "extract", "-n1", video, "--output-dir", captures)
        assert any(captures.glob("*.bmp"))
        run(lua, scripts / "test-gridthumb-preview.lua", package / "gridthumb.yazi/main.lua", exe)
        run(lua, scripts / "test-gridthumb-startup.lua", package / "gridthumb.yazi/main.lua")
        run(lua, scripts / "test-gridthumb-scroll.lua", package / "gridthumb.yazi/main.lua")
        run(lua, scripts / "test-gridthumb-shared-still.lua", package / "gridthumb.yazi/main.lua")
    print("Extracted ZIP passed native preview, VCS, forced and automatic fallback, extract and Yazi routing.")


if __name__ == "__main__":
    main()
