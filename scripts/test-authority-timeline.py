"""Check original PTS and final pixels against ordinary FFmpeg capture, including EOF padding."""
import argparse
from decimal import Decimal
from fractions import Fraction
import hashlib
import json
from pathlib import Path
import struct
import subprocess
import tempfile


def run(*args):
    p = subprocess.run(list(map(str, args)), capture_output=True, timeout=90)
    if p.returncode:
        raise RuntimeError(f'{args}: {p.stderr.decode(errors="replace")[-1200:]}')
    return p


def f32(value):
    return struct.unpack('f', struct.pack('f', value))[0]


def seconds(value):
    # Use the shortest decimal that round-trips to this CaptureWindow's f32.
    return next(text for n in range(1, 12)
                if f32(float(text := format(value, f'.{n}g'))) == value)


# Cross the old duration gate, the EOF-clamping boundary, the new
# coverage gate, and finally the point at which windows separate.
OVERLAP_CASES = {
    'after-limit.mkv': (7, True),
    'clamped.mp4': (9, True),
    'shifted-vfr.mkv': (10, True),
    'longer-hevc.mkv': (11, True),
    'edge.mkv': (12.5, True),
    'weak.mkv': (13, False),
    'touching.mkv': (13.5, False),
    'gaps.mkv': (15, False),
}


def fixtures(root):
    clips = [
        ('zero.mkv', 30, [], []),
        ('offset.mkv', 30, [], ['-output_ts_offset', '0.25']),
        ('offset-hevc.mkv', 24, [], ['-output_ts_offset', '0.375']),
        ('offset-vfr.mkv', 30, [], ['-vf', "select='if(lt(t,2),1,not(mod(n,3)))'",
                                    '-fps_mode', 'vfr', '-output_ts_offset', '0.125']),
        ('delayed-video.mov', 24, ['-f', 'lavfi', '-i', 'sine=duration=5'], ['-c:a', 'pcm_s16le']),
        ('fractional.mp4', '24000/1001', [], ['-video_track_timescale', '90000',
                                              '-output_ts_offset', '0.375']),
        ('negative.mkv', 30, ['-f', 'lavfi', '-i', 'sine=duration=5'],
         ['-c:a', 'pcm_s16le', '-avoid_negative_ts', 'disabled', '-output_ts_offset', '-0.25']),
        ('earlier-audio.mkv', 24, ['-itsoffset', '0.25', '-f', 'lavfi', '-i', 'sine=duration=5'],
         ['-c:a', 'pcm_s16le']),
        ('short-track.mkv', 30, ['-f', 'lavfi', '-i', 'sine=duration=5'], ['-c:a', 'pcm_s16le']),
        ('open-gop.mkv', 24, [], []),
    ]
    for case in OVERLAP_CASES:
        extra = []
        if case == 'shifted-vfr.mkv':
            extra = ['-vf', "select='if(lt(t,5),1,not(mod(n,3)))'", '-fps_mode', 'vfr',
                     '-output_ts_offset', '0.25']
        clips.append((case, 30, [], extra))
    for name, rate, audio, output in clips:
        duration = OVERLAP_CASES[name][0] if name in OVERLAP_CASES else 5
        if name == 'short-track.mkv':
            duration = 4
        lead = ['-itsoffset', '0.45'] if name in ('earlier-audio.mkv', 'delayed-video.mov') else []
        codec = ['-c:v', 'libx264', '-preset', 'fast', '-g', '48']
        if name in ('open-gop.mkv', 'offset-hevc.mkv', 'longer-hevc.mkv'):
            codec = ['-c:v', 'libx265', '-preset', 'ultrafast', '-x265-params',
                     'pools=2:frame-threads=1:log-level=error:keyint=24:min-keyint=24:scenecut=0:bframes=4:open-gop=1']
        path = root / name
        run('ffmpeg', '-v', 'error', '-nostdin', *lead, '-f', 'lavfi', '-i',
            f'testsrc2=s=320x180:r={rate}:d={duration}', *audio, *codec, '-pix_fmt', 'yuv420p',
            *output, path)
        yield path


def selected_pts(path, manifest):
    # Instrument the production seek without -copyts or a setpts filter.
    info = json.loads(run('ffprobe', '-v', 'error', '-select_streams', 'v:0', '-show_entries',
                          'format=start_time,duration:stream=start_time,time_base:frame=pts',
                          '-of', 'json', path).stdout)
    origin = Decimal(info['format']['start_time'])
    stream = info['streams'][0]
    if path.name == 'offset.mkv':
        assert origin == Decimal('0.25')
    if path.name in ('earlier-audio.mkv', 'delayed-video.mov'):
        assert origin < Decimal(stream['start_time'])
    if path.name == 'negative.mkv':
        assert origin < 0
    if path.name == 'fractional.mp4':
        assert origin > 0 and stream['time_base'] == '1/90000'
    # Negative preroll can have no timestamp in the Matroska demuxer.
    # Every selected frame must still have a real, timestamped source.
    real = {f['pts'] for f in info['frames'] if 'pts' in f}
    duration = f32(float(info['format']['duration']))
    interval = f32(duration / 9)
    observed = {(r['capture_index'], r['animation_index']):
                (r['source_pts'], r['source_time_base']) for r in manifest['selected_frames']}
    assert len(observed) == len(manifest['selected_frames']) == 270
    padding = 0
    for slot in range(9):
        start = seconds(min(f32(interval * .5 + f32(interval * slot)), f32(duration - 1.5)))
        result = run('ffmpeg', '-v', 'error', '-threads', 3, '-ss', start, '-t', 1.5, '-i', path,
                     '-r', '20/1', '-fps_mode', 'cfr', '-vf', 'scale=-1:160:flags=bicubic',
                     '-vframes', 30, '-pix_fmt', 'rgb24', '-stats_enc_pre', 'pipe:2',
                     '-stats_enc_pre_fmt', '{ptsi} {tbi}', '-f', 'rawvideo', 'pipe:1')
        frames = []
        for line in result.stderr.decode().splitlines():
            pts, tb = line.split()
            shift = Fraction(int((origin + Decimal(start)) * 1000000), 1000000) / Fraction(tb)
            offset = int(shift + (Fraction(1, 2) if shift >= 0 else -Fraction(1, 2)))
            source = int(pts) + offset
            assert source in real, (path.name, slot, source)
            frames.append((source, tb))
        assert 0 < len(frames) <= 30 and len(result.stdout) == 284 * 160 * 3 * len(frames)
        padding += 30 - len(frames)
        frames.extend([frames[-1]] * (30 - len(frames)))
        for i, frame in enumerate(frames):
            assert observed[slot, i] == frame, (path.name, slot, i, frame, observed[slot, i])
    if path.name in ('offset.mkv', 'short-track.mkv'):
        assert padding > 0
    return str(origin), padding


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--gridthumb', type=Path, required=True)
    parser.add_argument('--baseline', type=Path, help='Pre-change build with independent shifted windows')
    args = parser.parse_args()
    cli = args.gridthumb.resolve()
    options = ['-c3', '-H160', '-n9', '--profile', '--capture-backend', 'ffmpeg']
    with tempfile.TemporaryDirectory(prefix='gridthumb-timing-') as directory:
        root = Path(directory)
        for movie in fixtures(root):
            ref = movie.with_suffix('.avif')
            trace = root / (movie.stem + '-trace.avif')
            evidence = movie.with_suffix('.json')
            normal = run(cli, 'vcs', *options, '-o', ref, movie)
            record = run(cli, 'authority', 'record', *options, '--manifest', evidence, '-o', trace, movie)
            manifest = json.loads(evidence.read_bytes())
            origin, padding = selected_pts(movie, manifest)
            if movie.name in OVERLAP_CASES:
                expected = OVERLAP_CASES[movie.name][1]
                for p in (normal, record):
                    assert (b'shared decode windows' in p.stderr) == expected, (movie.name, p.stderr)
                    assert b'retrying separate windows' not in p.stderr, (movie.name, p.stderr)
            elif movie.stem == 'short-track':
                assert all(b'retrying separate windows' in p.stderr for p in (normal, record))
            else:
                assert all(b'shared decode windows' in p.stderr and b'retrying' not in p.stderr
                           for p in (normal, record)), (movie.name, normal.stderr, record.stderr)
            run(cli, 'authority', 'verify', ref, trace)
            assert ref.read_bytes() == trace.read_bytes(), movie.name
            if args.baseline:
                base = args.baseline.resolve()
                before = root / (movie.stem + '-base.avif')
                old = root / (movie.stem + '-base.json')
                run(base, 'vcs', *options, '-o', before, movie)
                assert ref.read_bytes() == before.read_bytes(), (movie.name, 'ordinary AVIF changed')
                recorded = run(base, 'authority', 'record', *options, '--manifest', old,
                               '-o', before.with_suffix('.record.avif'), movie)
                if movie.name in OVERLAP_CASES:
                    assert b'shared decode windows' not in recorded.stderr
                prior = json.loads(old.read_bytes())
                def sources(m):
                    return [(f['capture_index'], f['animation_index'], f['source_pts'],
                             f['source_time_base']) for f in m['selected_frames']]
                assert sources(prior) == sources(manifest), (movie.name, 'selected PTS changed')
                def grids(m):
                    return [hashlib.sha256((root / p).read_bytes()).digest()
                            for p in m['animation']['pre_encoder_visual_frames']]
                assert len(grids(prior)) == 30 and grids(prior) == grids(manifest), movie.name
                assert before.with_suffix('.record.avif').read_bytes() == trace.read_bytes(), movie.name
            print(json.dumps(dict(name=movie.name, origin=origin, positions=270, padded=padding,
                                  shared=b'shared decode windows' in normal.stderr,
                                  retry=b'retrying separate windows' in normal.stderr,
                                  sha256=hashlib.sha256(ref.read_bytes()).hexdigest())), flush=True)


if __name__ == '__main__':
    main()
