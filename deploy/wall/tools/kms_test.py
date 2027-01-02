#!/usr/bin/env python3
"""Minimal KMS test: take over eDP-1 with a dumb buffer, no libdrm, no root."""
import ctypes, fcntl, mmap, os, struct, sys, time

card = sys.argv[1] if len(sys.argv) > 1 else "/dev/dri/card0"

def IOWR(nr, size):
    return (3 << 30) | (size << 16) | (ord('d') << 8) | nr

class Modeinfo(ctypes.Structure):
    _fields_ = [
        ("clock", ctypes.c_uint32),
        ("hdisplay", ctypes.c_uint16), ("hsync_start", ctypes.c_uint16),
        ("hsync_end", ctypes.c_uint16), ("htotal", ctypes.c_uint16),
        ("hskew", ctypes.c_uint16),
        ("vdisplay", ctypes.c_uint16), ("vsync_start", ctypes.c_uint16),
        ("vsync_end", ctypes.c_uint16), ("vtotal", ctypes.c_uint16),
        ("vscan", ctypes.c_uint16),
        ("vrefresh", ctypes.c_uint32), ("flags", ctypes.c_uint32),
        ("type", ctypes.c_uint32), ("name", ctypes.c_char * 32),
    ]

class CardRes(ctypes.Structure):
    _fields_ = [
        ("fb_id_ptr", ctypes.c_uint64), ("crtc_id_ptr", ctypes.c_uint64),
        ("connector_id_ptr", ctypes.c_uint64), ("encoder_id_ptr", ctypes.c_uint64),
        ("count_fbs", ctypes.c_uint32), ("count_crtcs", ctypes.c_uint32),
        ("count_connectors", ctypes.c_uint32), ("count_encoders", ctypes.c_uint32),
        ("min_width", ctypes.c_uint32), ("max_width", ctypes.c_uint32),
        ("min_height", ctypes.c_uint32), ("max_height", ctypes.c_uint32),
    ]

class GetConnector(ctypes.Structure):
    _fields_ = [
        ("encoders_ptr", ctypes.c_uint64), ("modes_ptr", ctypes.c_uint64),
        ("props_ptr", ctypes.c_uint64), ("prop_values_ptr", ctypes.c_uint64),
        ("count_modes", ctypes.c_uint32), ("count_props", ctypes.c_uint32),
        ("count_encoders", ctypes.c_uint32), ("encoder_id", ctypes.c_uint32),
        ("connector_id", ctypes.c_uint32), ("connector_type", ctypes.c_uint32),
        ("connector_type_id", ctypes.c_uint32), ("connection", ctypes.c_uint32),
        ("mm_width", ctypes.c_uint32), ("mm_height", ctypes.c_uint32),
        ("subpixel", ctypes.c_uint32), ("pad", ctypes.c_uint32),
    ]

class GetEncoder(ctypes.Structure):
    _fields_ = [
        ("encoder_id", ctypes.c_uint32), ("encoder_type", ctypes.c_uint32),
        ("crtc_id", ctypes.c_uint32), ("possible_crtcs", ctypes.c_uint32),
        ("possible_clones", ctypes.c_uint32),
    ]

class Crtc(ctypes.Structure):
    _fields_ = [
        ("set_connectors_ptr", ctypes.c_uint64), ("count_connectors", ctypes.c_uint32),
        ("crtc_id", ctypes.c_uint32), ("fb_id", ctypes.c_uint32),
        ("x", ctypes.c_uint32), ("y", ctypes.c_uint32),
        ("gamma_size", ctypes.c_uint32), ("mode_valid", ctypes.c_uint32),
        ("mode", Modeinfo),
    ]

class CreateDumb(ctypes.Structure):
    _fields_ = [
        ("height", ctypes.c_uint32), ("width", ctypes.c_uint32),
        ("bpp", ctypes.c_uint32), ("flags", ctypes.c_uint32),
        ("handle", ctypes.c_uint32), ("pitch", ctypes.c_uint32),
        ("size", ctypes.c_uint64),
    ]

class MapDumb(ctypes.Structure):
    _fields_ = [("handle", ctypes.c_uint32), ("pad", ctypes.c_uint32),
                ("offset", ctypes.c_uint64)]

class FbCmd2(ctypes.Structure):
    _fields_ = [
        ("fb_id", ctypes.c_uint32), ("width", ctypes.c_uint32),
        ("height", ctypes.c_uint32), ("pixel_format", ctypes.c_uint32),
        ("flags", ctypes.c_uint32),
        ("handles", ctypes.c_uint32 * 4), ("pitches", ctypes.c_uint32 * 4),
        ("offsets", ctypes.c_uint32 * 4), ("modifier", ctypes.c_uint64 * 4),
    ]

class PageFlip(ctypes.Structure):
    _fields_ = [
        ("crtc_id", ctypes.c_uint32), ("fb_id", ctypes.c_uint32),
        ("flags", ctypes.c_uint32), ("reserved", ctypes.c_uint32),
        ("user_data", ctypes.c_uint64),
    ]

def ioctl(fd, nr, st):
    fcntl.ioctl(fd, IOWR(nr, ctypes.sizeof(st)), st, True)
    return st

fd = os.open(card, os.O_RDWR)
print("opened", card, "fd", fd)

# --- resources
res = CardRes()
ioctl(fd, 0xA0, res)
fbs = (ctypes.c_uint32 * max(res.count_fbs, 1))()
crtcs = (ctypes.c_uint32 * max(res.count_crtcs, 1))()
conns = (ctypes.c_uint32 * max(res.count_connectors, 1))()
encs = (ctypes.c_uint32 * max(res.count_encoders, 1))()
res2 = CardRes(fb_id_ptr=ctypes.addressof(fbs), crtc_id_ptr=ctypes.addressof(crtcs),
               connector_id_ptr=ctypes.addressof(conns), encoder_id_ptr=ctypes.addressof(encs),
               count_fbs=res.count_fbs, count_crtcs=res.count_crtcs,
               count_connectors=res.count_connectors, count_encoders=res.count_encoders)
ioctl(fd, 0xA0, res2)
print("crtcs", list(crtcs)[:res2.count_crtcs], "connectors", list(conns)[:res2.count_connectors])
print("size limits", res2.min_width, res2.max_width, res2.min_height, res2.max_height)

# --- find connected eDP connector
target = None
for cid in list(conns)[:res2.count_connectors]:
    gc = GetConnector(connector_id=cid)
    ioctl(fd, 0xA7, gc)
    if gc.connection == 1:  # DRM_MODE_CONNECTED
        modes = (Modeinfo * max(gc.count_modes, 1))()
        gc2 = GetConnector(connector_id=cid, modes_ptr=ctypes.addressof(modes),
                           count_modes=gc.count_modes)
        ioctl(fd, 0xA7, gc2)
        print(f"connector {cid} type={gc.connector_type} conn_id={gc.connector_type_id} "
              f"encoder={gc.encoder_id} modes={gc2.count_modes}")
        for i in range(gc2.count_modes):
            m = modes[i]
            print(f"   mode {m.name.decode()!r} {m.hdisplay}x{m.vdisplay}@{m.vrefresh}")
        if gc.connector_type == 14:  # DRM_MODE_CONNECTOR_eDP
            target = (gc, gc2, modes)
if not target:
    sys.exit("no connected eDP connector")
gc, gc2, modes = target
mode = modes[0]

# --- encoder -> crtc
ge = GetEncoder(encoder_id=gc.encoder_id)
ioctl(fd, 0xA6, ge)
print(f"encoder {ge.encoder_id} type={ge.encoder_type} crtc={ge.crtc_id} "
      f"possible_crtcs=0b{ge.possible_crtcs:b}")
crtc_id = ge.crtc_id or list(crtcs)[0]

# --- current crtc state
cur = Crtc(crtc_id=crtc_id)
ioctl(fd, 0xA1, cur)
print(f"crtc {crtc_id} current fb={cur.fb_id} mode_valid={cur.mode_valid} "
      f"{cur.mode.hdisplay}x{cur.mode.vdisplay}@{cur.mode.vrefresh}")

W, H = mode.hdisplay, mode.vdisplay

# --- dumb buffer
cd = CreateDumb(width=W, height=H, bpp=32)
ioctl(fd, 0xB2, cd)
print(f"dumb handle={cd.handle} pitch={cd.pitch} size={cd.size}")

md = MapDumb(handle=cd.handle)
ioctl(fd, 0xB3, md)
buf = mmap.mmap(fd, cd.size, mmap.MAP_SHARED, mmap.PROT_READ | mmap.PROT_WRITE,
                offset=md.offset)
print("mapped dumb at offset", hex(md.offset))

# --- framebuffer object (XRGB8888)
fb = FbCmd2(width=W, height=H, pixel_format=0x34325258)  # DRM_FORMAT_XRGB8888
fb.handles[0] = cd.handle
fb.pitches[0] = cd.pitch
fb.offsets[0] = 0
ioctl(fd, 0xB8, fb)
print("addfb2 -> fb_id", fb.fb_id)

# --- paint color bars (BGRA byte order)
colors = [(0x00, 0x00, 0xFF), (0x00, 0xFF, 0x00), (0xFF, 0x00, 0x00),
          (0x00, 0xFF, 0xFF), (0xFF, 0xFF, 0x00), (0xFF, 0x00, 0xFF),
          (0xFF, 0xFF, 0xFF), (0x00, 0x00, 0x00)]
bars = []
for b, g, r in colors:
    bars.append(bytes([b, g, r, 0]) * (W // len(colors)))
row = b"".join(bars)
row = row + bytes([0x80, 0x80, 0x80, 0]) * (W - len(row) // 4)
for y in range(H):
    buf[y * cd.pitch:(y + 1) * cd.pitch] = row

# --- set crtc
conns_arr = (ctypes.c_uint32 * 1)(gc.connector_id)
setc = Crtc(crtc_id=crtc_id, fb_id=fb.fb_id, x=0, y=0, gamma_size=0, mode_valid=1,
            mode=mode, count_connectors=1,
            set_connectors_ptr=ctypes.addressof(conns_arr))
ioctl(fd, 0xA2, setc)
print("SETCRTC ok")

# --- read back
back = Crtc(crtc_id=crtc_id)
ioctl(fd, 0xA1, back)
print(f"after SETCRTC: crtc fb={back.fb_id} (ours={fb.fb_id}) "
      f"mode_valid={back.mode_valid} {back.mode.hdisplay}x{back.mode.vdisplay}")

# --- page flip test: second buffer, different solid color
cd2 = CreateDumb(width=W, height=H, bpp=32)
ioctl(fd, 0xB2, cd2)
md2 = MapDumb(handle=cd2.handle)
ioctl(fd, 0xB3, md2)
buf2 = mmap.mmap(fd, cd2.size, mmap.MAP_SHARED, mmap.PROT_READ | mmap.PROT_WRITE,
                 offset=md2.offset)
solid = bytes([0x30, 0x90, 0x30, 0]) * W
for y in range(H):
    buf2[y * cd2.pitch:(y + 1) * cd2.pitch] = solid
fb2 = FbCmd2(width=W, height=H, pixel_format=0x34325258)
fb2.handles[0] = cd2.handle
fb2.pitches[0] = cd2.pitch
ioctl(fd, 0xB8, fb2)
print("addfb2 #2 -> fb_id", fb2.fb_id)

pf = PageFlip(crtc_id=crtc_id, fb_id=fb2.fb_id, flags=0)
t0 = time.time()
ioctl(fd, 0xB0, pf)
print(f"PAGE_FLIP ok in {(time.time()-t0)*1000:.1f} ms")
back2 = Crtc(crtc_id=crtc_id)
ioctl(fd, 0xA1, back2)
print(f"after flip: crtc fb={back2.fb_id} (expect {fb2.fb_id})")

# hold the screen for a moment, then flip back
time.sleep(1)
pf2 = PageFlip(crtc_id=crtc_id, fb_id=fb.fb_id, flags=0)
ioctl(fd, 0xB0, pf2)
print("flipped back to bars")
time.sleep(2)

# --- cleanup: close fd -> drm_lastclose -> fbdev/fbcon mode restored
del buf, buf2
os.close(fd)
print("closed, console should be restored")
