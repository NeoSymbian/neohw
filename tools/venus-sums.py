#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""The software decoder's checksums for VENUSD's tests (docs hardware/venus.md VN5).

    venus-sums.py CLIP [FRAMES]

Decodes CLIP with ffmpeg to NV12 and prints, per picture, the FNV-1a sum `venusd --test-decode` and
`--test-client` log (the visible Y rows, then the CbCr rows), for pictures 0-7 and every 30th, then
`--test-decode`'s "checksum of sums" (every picture, from 0) and `--test-client`'s "checksum of sampled sums"
(pictures 0-7 and every 30th, from the FNV basis). H.264 is bit-exact; VP9 should be too.
"""
import json
import subprocess
import sys

BASIS, PRIME = 0x811C9DC5, 0x01000193


def fnv(h, data):
    for b in data:
        h = ((h ^ b) * PRIME) & 0xFFFFFFFF
    return h


def main():
    clip = sys.argv[1]
    frames = int(sys.argv[2]) if len(sys.argv) > 2 else 300
    info = json.loads(subprocess.check_output(
        ["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width,height",
         "-of", "json", clip]))["streams"][0]
    w, h = info["width"], info["height"]
    cw = (w + 1) // 2 * 2
    size = w * h + cw * ((h + 1) // 2)
    dec = subprocess.Popen(["ffmpeg", "-v", "error", "-i", clip, "-frames:v", str(frames), "-f", "rawvideo",
                            "-pix_fmt", "nv12", "-"], stdout=subprocess.PIPE)
    all_sums, sampled, n = 0, BASIS, 0
    while True:
        pic = dec.stdout.read(size)
        if len(pic) < size:
            break
        s = fnv(BASIS, pic)  # the planes are packed: the rows in order are the bytes in order
        all_sums = fnv(all_sums, s.to_bytes(4, "little"))
        if n < 8 or n % 30 == 0:
            sampled = fnv(sampled, s.to_bytes(4, "little"))
            print(f"picture {n} sum {s:08x}")
        n += 1
    dec.wait()
    print(f"{n} pictures {w}x{h}; checksum of sums {all_sums:08x}; checksum of sampled sums {sampled:08x}")


if __name__ == "__main__":
    main()
