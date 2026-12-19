"""Validate native Matroska cue selection and fallback against the same movie without fast indexing."""
import argparse
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tempfile


def helper(filename):
    spec = importlib.util.spec_from_file_location(filename, Path(__file__).with_name(filename))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


ebml = helper('test-preview-fast.py')
cues = helper('test-preview-cues.py')


def element(tag, payload):
    ident = tag.to_bytes((tag.bit_length() + 7) // 8, 'big')
    width = next(n for n in range(1, 9) if len(payload) < (1 << (7 * n)) - 1)
    return ident + ((1 << (7 * width)) | len(payload)).to_bytes(width, 'big') + payload


def replace(data, start, end, content):
    # Keep all subsequent segment offsets stable.
    remaining = end - start - len(content)
    assert 3 <= remaining < 16386, remaining
    void = b'\xec' + (0x4000 | (remaining - 3)).to_bytes(2, 'big') + bytes(remaining - 3)
    data[start:end] = content + void


def child(data, parent, tag):
    return next(item for item in ebml.children(data, parent) if item[0] == tag)


def segment(data):
    return next(item for item in ebml.elements(data, 0, len(data)) if item[0] == 0x18538067)


def number(data, field):
    return int.from_bytes(data[field[2]:field[3]], 'big')


def location(data, ticks):
    root = segment(data)
    index = child(data, root, 0x1c53bb6b)
    points = [p for p in ebml.children(data, index) if p[0] == 0xbb]
    for i, point in enumerate(points):
        if number(data, child(data, point, 0xb3)) != ticks:
            continue
        for pos in ebml.children(data, point):
            if pos[0] != 0xb7 or number(data, child(data, pos, 0xf7)) != 1:
                continue
            offset = root[2] + number(data, child(data, pos, 0xf1))
            cluster = next(f for f in ebml.children(data, root) if f[1] == offset)
            return index, point, pos, points[i+1][3], cluster
    raise AssertionError(f'no video cue at {ticks}')


def variant(original, kind, replacement):
    data = bytearray(original)
    state = kind == 'codec-state'
    ticks = 10000 if state or kind.startswith('damaged-') else 6000
    index, point, pos, end, cluster = location(data, ticks)
    first = child(data, cluster, 0xa3)
    assert data[first[2]] == 0x81
    rel = first[1] - cluster[2]
    extras = b''
    if kind.startswith('damaged-'):
        data[first[2]+4:first[3]] = bytes(first[3] - first[2] - 4)
    elif state:
        # Change AVC configuration at the last video keyframe. In-band SPS/PPS
        # let the normal decoder recover the new size when seeking directly.
        root = segment(replacement)
        video = child(replacement, child(replacement, root, 0x1654ae6b), 0xae)
        config = child(replacement, video, 0x63a2)
        sample = child(replacement, child(replacement, root, 0x1f43b675), 0xa3)
        block = element(0xa1, bytes([0x81, 0, 0, 0]) + replacement[sample[2]+4:sample[3]])
        change = element(0xa4, replacement[config[2]:config[3]])
        group = element(0xa0, block + change)
        for field in ebml.children(data, cluster):
            if field[0] == 0xa3 and field != first and data[field[2]] == 0x81:
                data[field[1]] = 0xec
        replace(data, first[1], first[3], group)
        address = first[1] + len(group) - len(change) - segment(data)[2]
        extras = element(0xea, address.to_bytes(4, 'big'))
    elif kind in ('wrong-track', 'second-block'):
        # A valid subtitle block precedes the video. Deliberately point one
        # variant at that subtitle, keeping the same cluster and timestamp.
        group = child(data, cluster, 0xa0)
        assert group[1] == first[3]
        sub = child(data, group, 0xa1)
        subtitle = element(0xa3, data[sub[2]:sub[2]+3] + b'\x80' + data[sub[2]+4:sub[3]])
        replace(data, first[1], group[3], subtitle + data[first[1]:first[3]])
        if kind == 'second-block':
            rel += len(subtitle)
            extras = element(0x5378, b'\x02')
    elif kind == 'wrong-number':
        extras = element(0x5378, b'\x02')
    elif kind == 'outside-cluster':
        rel = cluster[3] - cluster[2] + 1
    elif kind == 'wrong-time':
        field = child(data, point, 0xb3)
        data[field[2]:field[3]] = (ticks - 1).to_bytes(field[3] - field[2], 'big')
    elif kind == 'missing-state':
        extras = element(0xea, b'\x01')
    else:
        raise AssertionError(kind)
    ebml.crc(data, cluster)
    cluster_pos = child(data, pos, 0xf1)
    fields = (element(0xf7, b'\x01') + data[cluster_pos[1]:cluster_pos[3]] +
              element(0xf0, rel.to_bytes(4, 'big')) + extras)
    updated = element(0xbb, data[point[2]:pos[1]] + element(0xb7, fields) + data[pos[3]:point[3]])
    # Borrow space from the adjacent subtitle-only cue.
    replace(data, point[1], end, updated)
    ebml.crc(data, index)
    return data


def preview(cli, folder, name, data, skip):
    src, dst = folder / (name + '.mkv'), folder / (name + '.jpg')
    src.write_bytes(data)
    out, err = cues.run([cli, 'preview', '--timings', '--skip', skip, '--output', dst, src])
    meta = json.loads(out)
    stats = next(json.loads(s.split(' ', 1)[1]) for s in err.decode().splitlines()
                 if s.startswith('vimg-preview-timing '))
    assert meta['preview_written'] and dst.is_file(), (name, meta, stats)
    return stats, cues.digest(dst)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--gridthumb', type=Path, required=True, help='native preview executable')
    args = parser.parse_args()
    cli = args.gridthumb.resolve()
    with tempfile.TemporaryDirectory(prefix='gridthumb-matroska-') as directory:
        folder = Path(directory)
        subprocess.run([sys.executable, '-B', str(Path(__file__).with_name('test-preview-cues.py')),
                        '--gridthumb', str(cli), '--fixtures', str(folder / 'clips'),
                        '--output-dir', str(folder / 'existing')], check=True)
        original = (folder / 'clips/many-cues.mkv').read_bytes()
        new = folder / 'changed.mkv'
        cues.run(['ffmpeg', '-v', 'error', '-f', 'lavfi', '-i', 'testsrc2=s=320x180:r=24',
                  '-c:v', 'libx264', '-frames:v', '1', '-x264-params', 'repeat-headers=1', new])
        hevc = folder / 'hevc.mkv'
        cues.run(['ffmpeg', '-v', 'error', '-f', 'lavfi', '-i', 'testsrc2=s=320x180:r=24',
                  '-i', folder / 'clips/dense.srt', '-map', '0:v', *['-map', '1:s'] * 8,
                  '-c:v', 'libx265', '-preset', 'ultrafast', '-x265-params',
                  'pools=2:frame-threads=1:log-level=error:keyint=48:min-keyint=48:scenecut=0:bframes=4:open-gop=1',
                  '-c:s', 'srt', '-t', '12', hevc])
        for kind in ('second-block', 'wrong-track', 'wrong-number', 'outside-cluster', 'wrong-time',
                     'missing-state', 'codec-state', 'damaged-tail', 'damaged-target', 'open-gop'):
            data = (bytearray(hevc.read_bytes()) if kind == 'open-gop'
                    else variant(original, kind, new.read_bytes()))
            skip = {'codec-state': 85, 'damaged-target': 75}.get(kind, 45)
            stats, jpeg = preview(cli, folder, kind, data, skip)
            fast = stats['cue_index_entries'] > 0
            assert fast == (kind in ('second-block', 'damaged-tail', 'damaged-target', 'open-gop')), (kind, stats)
            # Disable only the optional index by hiding its SeekHead reference.
            seek = child(data, segment(data), 0x114d9b74)
            for entry in ebml.children(data, seek):
                if entry[0] == 0x4dbb:
                    key = child(data, entry, 0x53ab)
                    if number(data, key) == 0x1c53bb6b:
                        data[key[3]-1] ^= 1
            ebml.crc(data, seek)
            normal, ref = preview(cli, folder, kind+'-control', data, skip)
            assert normal['cue_index_entries'] == 0 and ref == jpeg, (kind, stats, normal)
            if kind == 'codec-state':
                dimensions, _ = cues.run(['ffprobe', '-v', 'error', '-show_entries',
                                          'stream=width,height', '-of', 'csv=p=0', folder / (kind+'.jpg')])
                assert dimensions.strip() == b'320,180', dimensions
            if kind == 'damaged-tail':
                assert jpeg == cues.digest(folder / 'existing/many-cues-45.jpg')
            if kind == 'damaged-target':
                assert stats['attempts'] == 2 and stats['seek_mode'] == 'backward', stats
                assert stats['selected_pts'] == 8000 < stats['target_pts'], stats
            if kind == 'open-gop':
                assert stats['selected_pts'] == 6000 and stats['drain_kind'] == 'hevc_cra', stats
            print(kind, 'indexed' if fast else 'fallback', stats['selected_pts'], jpeg, flush=True)
        assert not list(folder.glob('.gridthumb-preview-*.tmp'))


if __name__ == '__main__':
    main()
