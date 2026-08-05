# SPDX-License-Identifier: Apache-2.0 OR MIT
# SPDX-FileCopyrightText: Copyright the GeoVortex contributors
"""Decode the Extra Bytes VLR (LASF_Spec record 4) into field names and types.

Each descriptor is 192 bytes; the type code maps to the LAS 1.4 Extra Bytes
table. Reports the per-point overhead, which is what the columnar argument turns
on.

The input path is currently hardcoded to the benchmark tile — this is a
throwaway inspection script, not a library.
"""

import struct
DT={0:'undoc',1:'u8',2:'i8',3:'u16',4:'i16',5:'u32',6:'i32',7:'u64',8:'i64',9:'f32',10:'f64'}
f=open('/tank/pointcloud/analysis-omar/work/block003_c5/t13_12.laz','rb')
b=f.read(375); hsize,=struct.unpack_from('<H',b,94); nvlr,=struct.unpack_from('<I',b,100)
f.seek(hsize)
for i in range(nvlr):
    v=f.read(54); uid=v[2:18].decode().rstrip('\x00 '); rid,=struct.unpack_from('<H',v,18); rlen,=struct.unpack_from('<H',v,20)
    p=f.read(rlen)
    if uid=='LASF_Spec' and rid==4:
        n=rlen//192; print(f"Extra Bytes: {n} field(s), {rlen} bytes of descriptors")
        tot=0
        for k in range(n):
            d=p[k*192:(k+1)*192]
            dt=d[2]; opts=d[3]
            name=d[4:36].decode('ascii','replace').rstrip('\x00 ')
            desc=d[160:192].decode('ascii','replace').rstrip('\x00 ')
            scale=struct.unpack_from('<3d',d,112); off=struct.unpack_from('<3d',d,136)
            sz={1:1,2:1,3:2,4:2,5:4,6:4,7:8,8:8,9:4,10:8}.get(dt,0); tot+=sz
            print(f"  [{k}] name='{name}' type={DT.get(dt,dt)}({sz}B) opts={opts:#04b} scale={scale[0]} offset={off[0]} desc='{desc}'")
        print(f"  total extra bytes/point = {tot}")
