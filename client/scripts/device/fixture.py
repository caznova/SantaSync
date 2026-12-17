"""Deterministic names, sizes and timestamps. Vault keys/token are fresh on each run."""
import os
import struct
import subprocess
from pathlib import Path

PAGES = 'Cedar-pages-730a'
PIN = 'อัลบั้มทะเล-730a'
NEST = 'Cedar-nested-730a'
BODY = 'HiddenMarzipan730a'
DEVICE = 'Cedar-phone-730a'
WRITER = 'Cedar-writer-730a'
PHOTO = 'ภาพทะเล-730a.jpg'
MOVIE = 'Cedar-motion-730a.mp4'
COLD = 'Cedar-cold-730a.jpg'
LABELED = 'Cedar-labeled-730a.mkv'
LABEL_MARKER = 'PrivateTrackLabelCedar730a'
SUB_MARKER = 'PrivateSubtitleCedar730a'
EXIF_MARKER = 'PrivateExifDescriptionCedar730a'
XMP_MARKER = 'PrivateXmpTitleCedar730a'
MEDIA_MARKERS = (LABEL_MARKER, SUB_MARKER, EXIF_MARKER, XMP_MARKER, COLD, LABELED)
LARGE = 'Cedar-large-730a.bin'
DELTA = 'Cedar-interrupt-730a.txt'
PIN_DELTA = 'Cedar-later-730a.txt'


def create_combined(root: Path):
    import hashlib
    import zlib

    root.mkdir(parents=True, exist_ok=False)
    hashes = {}
    for name in ('A/pin.bin', 'B/pin.bin', 'B/export.bin', 'local/upload.bin'):
        path = root / name
        path.parent.mkdir(exist_ok=True)
        data = hashlib.shake_256(name.encode()).digest(4 * 1024 * 1024 + 37)
        path.write_bytes(data)
        hashes[name] = hashlib.sha256(data).hexdigest()

    def chunk(kind, payload):
        return (struct.pack('>I', len(payload)) + kind + payload
                + struct.pack('>I', zlib.crc32(kind + payload)))

    pixels = b''.join(b'\0' + bytes((row,)) * 256 for row in range(256))
    image = (b'\x89PNG\r\n\x1a\n'
             + chunk(b'IHDR', struct.pack('>IIBBBBB', 256, 256, 8, 0, 0, 0, 0))
             + chunk(b'IDAT', zlib.compress(pixels)) + chunk(b'IEND', b''))
    (root / 'B/visible.png').write_bytes(image)
    hashes['B/visible.png'] = hashlib.sha256(image).hexdigest()
    return hashes


def create(root: Path, page_files=2000):
    pages = root / PAGES
    nested = root / PIN / NEST
    pages.mkdir(parents=True)
    nested.mkdir(parents=True)
    for i in range(page_files):
        f = pages / f'Cedar-leaf-{i:04}.txt'
        f.write_text(BODY + ('x' * (1999-i)))
        os.utime(f, (1600000000 + (i+1000) % 2000,) * 2)
    # Cover both a large chunk catalogue and a genuinely seekable, *playable* multi-chunk MP4.
    with (nested / LARGE).open('wb') as f:
        f.truncate(105 * 1024 * 1024)
    def ff(*args):
        subprocess.run(['ffmpeg', '-nostdin', '-loglevel', 'error', *args], check=True)
    for f, size in [(root/COLD, '1024x768'), (root/PIN/PHOTO, '1600x1200'),
                    (nested/'Cedar-garden-730a.jpg', '1280x960')]:
        ff('-f', 'lavfi', '-i', 'testsrc2=size=' + size, '-frames:v', '1', str(f))
    # Two JPEG APP1 segments: TIFF IFD0 ImageDescription (ASCII) and standard XMP dc:title.
    description = EXIF_MARKER.encode() + b'\0'
    exif = b'Exif\0\0II' + struct.pack('<HIHHHIII', 42, 8, 1, 0x010e, 2, len(description), 26, 0) + description
    xmp = (f'http://ns.adobe.com/xap/1.0/\0<x:xmpmeta xmlns:x="adobe:ns:meta/">'
           f'<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">'
           f'<rdf:Description rdf:about="" xmlns:dc="http://purl.org/dc/elements/1.1/">'
           f'<dc:title><rdf:Alt><rdf:li xml:lang="x-default">{XMP_MARKER}</rdf:li></rdf:Alt></dc:title>'
           f'</rdf:Description></rdf:RDF></x:xmpmeta>').encode()
    photo = root/COLD
    jpeg = photo.read_bytes()
    assert jpeg[:2] == b'\xff\xd8'
    segments = b''.join(b'\xff\xe1' + struct.pack('>H', len(s)+2) + s for s in (exif, xmp))
    photo.write_bytes(jpeg[:2] + segments + jpeg[2:])
    ff('-f', 'lavfi', '-i', 'testsrc2=size=640x360:rate=24', '-t', '100', '-c:v', 'libx264',
       '-preset', 'ultrafast', '-pix_fmt', 'yuv420p', '-b:v', '3M', '-maxrate', '3M',
       '-bufsize', '6M', '-g', '24', '-metadata', 'creation_time=2024-08-01T00:00:00Z', '-movflags', '+faststart', str(root/PIN/MOVIE))
    assert (root/PIN/MOVIE).stat().st_size >= 20 * 1024 * 1024
    # The labels live inside the file, not in its name or the test's player configuration.
    sub = root.parent/'captions.srt'
    sub.write_text(f'1\n00:00:00,000 --> 00:00:02,000\n{SUB_MARKER}\n')
    ff('-i', str(root/PIN/MOVIE), '-i', str(sub), '-t', '2', '-map', '0:v:0', '-map', '1:0',
       '-c:v', 'copy', '-c:s', 'ass', '-metadata:s:v:0', f'title={LABEL_MARKER}',
       '-disposition:s:0', 'default', str(root/LABELED))
