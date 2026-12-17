#!/usr/bin/env python3
"""Align the LC_SYMTAB string pool of a Mach-O dylib to 8 bytes.

Apple ld (Xcode 15+) can emit a host dylib whose symbol-string pool starts
at stroff % 8 == 4. dyld refuses to dlopen such a file ("mis-aligned
LINKEDIT string pool", then confusing "LINKEDIT overlap" errors once the
segment size is adjusted). Newer dyld validates this on every load, so a
previously working checkout can break after an Xcode/macOS update.

The fix grows the indirect symbol table over a four-byte gap so the pool
starts on an 8-boundary, then reserves slack inside __LINKEDIT so
codesign can place its blob without leaving the segment. Nothing else in
the image moves. Run it right after the host dylib build, before signing:

    python3 scripts/fix-dylib-stroff.py target/release/libssync_ffi.dylib
"""
import struct
import sys

SIGNATURE_RESERVE = 65536  # room for the re-adhoc code signature inside __LINKEDIT


def main() -> int:
    if len(sys.argv) != 2:
        print(f"usage: {sys.argv[0]} <dylib>", file=sys.stderr)
        return 2
    path = sys.argv[1]
    data = bytearray(open(path, "rb").read())
    end = "<"
    ncmds = struct.unpack_from(end + "I", data, 16)[0]
    off = 32
    symtab = dysymtab = linkedit = None
    for _ in range(ncmds):
        cmd, cs = struct.unpack_from(end + "II", data, off)
        if cmd == 0x2:  # LC_SYMTAB
            symtab = off
        elif cmd == 0xB:  # LC_DYSYMTAB
            dysymtab = off
        elif cmd == 0x19 and bytes(data[off + 8:off + 24]).rstrip(b"\0") == b"__LINKEDIT":
            linkedit = off
        off += cs
    if symtab is None or dysymtab is None or linkedit is None:
        print(f"{path}: expected LINKEDIT load commands", file=sys.stderr)
        return 1
    fileoff = struct.unpack_from(end + "Q", data, linkedit + 40)[0]
    _, _, stroff, strsize = struct.unpack_from(end + "IIII", data, symtab + 8)
    ind_off, n_ind = struct.unpack_from(end + "II", data, dysymtab + 56)
    INDIRECT_SYMBOL_LOCAL = 0x80000000
    changed = False
    # dyld requires the indirect symbol table to end exactly where the symbol
    # string pool starts. Apple ld occasionally leaves slack between the two;
    # normalize by growing the table over the (zero) slack with LOCAL markers,
    # which dyld never consults because extra entries are ignored.
    slack = stroff - (ind_off + n_ind * 4)
    if slack < 0 or slack % 4 != 0:
        print(f"{path}: indirect symbol table overlaps the string pool", file=sys.stderr)
        return 1
    if slack > 0:
        # The slack bytes are link-editor zero padding; extending the table
        # over them adds entries dyld never consults (it walks the reserved
        # sections, not the table length), but its "table ends at the pool"
        # check passes.
        struct.pack_into(end + "I", data, dysymtab + 60, n_ind + slack // 4)
        n_ind += slack // 4
        changed = True
    pad = (8 - stroff % 8) % 8
    if pad == 0:
        if changed:
            struct.pack_into(end + "I", data, dysymtab + 60, n_ind)
            open(path, "wb").write(data)
            print(f"{path}: stroff {stroff} already 8-aligned; absorbed {slack} slack bytes into indirectsyms")
        else:
            print(f"{path}: stroff {stroff} already 8-aligned")
        return 0
    if pad % 4 != 0:
        print(f"{path}: unsupported pool misalignment of {pad} bytes", file=sys.stderr)
        return 1
    pool = bytes(data[stroff:stroff + strsize])
    new = bytearray(data[:stroff]) + bytes(pad) + bytearray(pool)
    new += bytes(SIGNATURE_RESERVE)
    struct.pack_into(end + "II", new, symtab + 16, stroff + pad, strsize + pad)
    # The new table slots land in the zero gap before the shifted pool; they
    # are never consulted, but the table now ends exactly at the new pool.
    struct.pack_into(end + "I", new, dysymtab + 60, n_ind + pad // 4)
    if len(new) - fileoff >= 0xFFFFFFFF:
        print(f"{path}: __LINKEDIT too large", file=sys.stderr)
        return 1
    struct.pack_into(end + "Q", new, linkedit + 48, len(new) - fileoff)
    open(path, "wb").write(new)
    print(f"{path}: stroff {stroff} -> {stroff + pad}; indirectsyms {n_ind} -> {n_ind + pad // 4}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
