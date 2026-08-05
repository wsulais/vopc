# SPDX-License-Identifier: Apache-2.0 OR MIT
# SPDX-FileCopyrightText: Copyright the GeoVortex contributors
"""Dump the LAS 1.4 public header block, the VLR chain, and the COPC info VLR.

Parses the binary layout directly so that inspecting a tile needs no LAS
tooling installed. Cross-check against `pdal info --summary` before trusting a
surprising number.

Usage: python3 tools/las-header.py FILE [FILE ...]
"""

import struct, sys


def hdr(path):
    f=open(path,'rb'); b=f.read(375)
    sig=b[0:4].decode('ascii','replace')
    vmaj,vmin=b[24],b[25]
    sysid=b[26:58].decode('ascii','replace').rstrip('\x00 ')
    gensw=b[58:90].decode('ascii','replace').rstrip('\x00 ')
    hsize,=struct.unpack_from('<H',b,94)
    offpd,=struct.unpack_from('<I',b,96)
    nvlr,=struct.unpack_from('<I',b,100)
    pdrf=b[104]; pdrl,=struct.unpack_from('<H',b,105)
    legacy_n,=struct.unpack_from('<I',b,107)
    sx,sy,sz,ox,oy,oz=struct.unpack_from('<6d',b,131)
    maxx,minx,maxy,miny,maxz,minz=struct.unpack_from('<6d',b,179)
    n=legacy_n
    if (vmaj,vmin)>=(1,4):
        nevlr,=struct.unpack_from('<I',b,243); n14,=struct.unpack_from('<Q',b,247)
        if n14: n=n14
    else: nevlr=0
    comp = bool(pdrf & 0x80)
    print(f"=== {path}")
    print(f"  sig={sig} version={vmaj}.{vmin} header_size={hsize} offset_to_pd={offpd}")
    print(f"  system_id='{sysid}' generating_sw='{gensw}'")
    print(f"  point_format={pdrf & 0x3f} (compressed={comp}) record_len={pdrl}")
    print(f"  n_points={n:,}  n_vlr={nvlr} n_evlr={nevlr}")
    print(f"  scale=({sx},{sy},{sz})  offset=({ox},{oy},{oz})")
    print(f"  extent X[{minx:.3f},{maxx:.3f}] Y[{miny:.3f},{maxy:.3f}] Z[{minz:.3f},{maxz:.3f}]")
    print(f"  span   dX={maxx-minx:.2f} dY={maxy-miny:.2f} dZ={maxz-minz:.2f}")
    # walk VLRs
    f.seek(hsize)
    for i in range(nvlr):
        v=f.read(54)
        if len(v)<54: break
        uid=v[2:18].decode('ascii','replace').rstrip('\x00 '); rid,=struct.unpack_from('<H',v,18)
        rlen,=struct.unpack_from('<H',v,20); desc=v[22:54].decode('ascii','replace').rstrip('\x00 ')
        print(f"    VLR[{i}] user='{uid}' record_id={rid} len={rlen} desc='{desc}'")
        payload=f.read(rlen)
        if uid=='copc' and rid==1:
            (cx,cy,cz,halfsize,spacing,root_off,root_size)=struct.unpack_from('<5d2q',payload,0)
            print(f"       COPC info: center=({cx:.2f},{cy:.2f},{cz:.2f}) halfsize={halfsize:.2f}")
            print(f"       spacing={spacing:.4f} root_hier_offset={root_off} root_hier_size={root_size} ({root_size//32} entries)")
for p in sys.argv[1:]:
    try: hdr(p)
    except Exception as e: print(f"=== {p}\n  ERROR {e}")
