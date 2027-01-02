#!/usr/bin/env python3
"""List a connector's DRM properties (read-only)."""
import ctypes, fcntl, os, sys
exec(open("/tmp/kms_test.py").read().split("fd = os.open")[0])

class GetProperty(ctypes.Structure):
    _fields_ = [("values_ptr", ctypes.c_uint64), ("enum_blob_ptr", ctypes.c_uint64),
                ("prop_id", ctypes.c_uint32), ("flags", ctypes.c_uint32),
                ("name", ctypes.c_char * 32), ("count_values", ctypes.c_uint32),
                ("count_enum_blobs", ctypes.c_uint32)]

class SetProperty(ctypes.Structure):
    _fields_ = [("value", ctypes.c_uint64), ("prop_id", ctypes.c_uint32),
                ("obj_id", ctypes.c_uint32), ("obj_type", ctypes.c_uint32)]

fd = os.open("/dev/dri/card0", os.O_RDWR)
res = CardRes(); ioctl(fd, 0xA0, res)
conns = (ctypes.c_uint32 * max(res.count_connectors,1))()
ioctl(fd, 0xA0, CardRes(connector_id_ptr=ctypes.addressof(conns), count_connectors=res.count_connectors))
for cid in list(conns)[:res.count_connectors]:
    gc = GetConnector(connector_id=cid); ioctl(fd, 0xA7, gc)
    if gc.connection != 1: continue
    props = (ctypes.c_uint32 * gc.count_props)()
    vals = (ctypes.c_uint64 * gc.count_props)()
    ioctl(fd, 0xA7, GetConnector(connector_id=cid, props_ptr=ctypes.addressof(props),
                                 prop_values_ptr=ctypes.addressof(vals), count_props=gc.count_props))
    print(f"connector {cid} type={gc.connector_type}:")
    for pid, val in zip(props, vals):
        gp = GetProperty(prop_id=pid); ioctl(fd, 0xAA, gp)
        gp2 = GetProperty(prop_id=pid, values_ptr=ctypes.addressof((ctypes.c_uint64*64)()), count_values=64)
        ioctl(fd, 0xAA, gp2)
        enum = [v[0] for v in [list((ctypes.c_uint64*64)).__iter__()]] if False else None
        print(f"  {gp.name.decode():24s} flags={gp.flags} value={val}")
        if "-v" in sys.argv and gp.flags & 1:  # DRM_MODE_PROP_ENUM
            n = gp2.count_values
            buf = (ctypes.c_uint64 * n)()
            ioctl(fd, 0xAA, GetProperty(prop_id=pid, values_ptr=ctypes.addressof(buf), count_values=n))
            names = []
            for i in range(n):
                s = ctypes.create_string_buffer(64)
                ioctl(fd, 0xAA, GetProperty(prop_id=pid, enum_blob_ptr=ctypes.addressof(s), count_enum_blobs=n))
                break
            print("     enum values:", [buf[i] for i in range(n)])
os.close(fd)
