import ctypes, fcntl, mmap, os, sys, time
sys.path.insert(0, "/tmp")
exec(open("/tmp/kms_test.py").read().split("fd = os.open")[0])

fd = os.open("/dev/dri/card0", os.O_RDWR)
res = CardRes(); ioctl(fd, 0xA0, res)
conns = (ctypes.c_uint32 * max(res.count_connectors,1))()
crtcs = (ctypes.c_uint32 * max(res.count_crtcs,1))()
res2 = CardRes(connector_id_ptr=ctypes.addressof(conns), crtc_id_ptr=ctypes.addressof(crtcs),
               count_connectors=res.count_connectors, count_crtcs=res.count_crtcs)
ioctl(fd, 0xA0, res2)
gc = GetConnector(connector_id=273); ioctl(fd, 0xA7, gc)
modes = (Modeinfo * max(gc.count_modes,1))()
ioctl(fd, 0xA7, GetConnector(connector_id=273, modes_ptr=ctypes.addressof(modes), count_modes=gc.count_modes))
mode = modes[0]; W, H = mode.hdisplay, mode.vdisplay
ge = GetEncoder(encoder_id=gc.encoder_id); ioctl(fd, 0xA6, ge)
crtc_id = ge.crtc_id
cur = Crtc(crtc_id=crtc_id); ioctl(fd, 0xA1, cur)
console_fb = cur.fb_id
print("console fb:", console_fb)
cd = CreateDumb(width=W, height=H, bpp=32); ioctl(fd, 0xB2, cd)
md = MapDumb(handle=cd.handle); ioctl(fd, 0xB3, md)
buf = mmap.mmap(fd, cd.size, mmap.MAP_SHARED, mmap.PROT_READ|mmap.PROT_WRITE, offset=md.offset)
row = bytes([0x40,0x40,0xC0,0]) * W
for y in range(H): buf[y*cd.pitch:(y+1)*cd.pitch] = row
fb = FbCmd2(width=W, height=H, pixel_format=0x34325258)
fb.handles[0]=cd.handle; fb.pitches[0]=cd.pitch
ioctl(fd, 0xB8, fb)
arr = (ctypes.c_uint32*1)(273)
ioctl(fd, 0xA2, Crtc(crtc_id=crtc_id, fb_id=fb.fb_id, mode_valid=1, mode=mode,
                     count_connectors=1, set_connectors_ptr=ctypes.addressof(arr)))
print("SETCRTC ours =", fb.fb_id)
seen = set()
t0=time.time()
while time.time()-t0 < 8:
    c = Crtc(crtc_id=crtc_id); ioctl(fd, 0xA1, c)
    seen.add(c.fb_id)
    time.sleep(0.05)
print("fb_ids observed on crtc over 8s:", sorted(seen))
print("console stole it back:" , console_fb in seen)
os.close(fd)
