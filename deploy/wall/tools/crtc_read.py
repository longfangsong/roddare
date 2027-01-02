import ctypes, fcntl, os, sys
exec(open("/tmp/kms_test.py").read().split("fd = os.open")[0])
fd = os.open("/dev/dri/card0", os.O_RDONLY)
res = CardRes(); ioctl(fd, 0xA0, res)
crtcs = (ctypes.c_uint32 * max(res.count_crtcs,1))()
ioctl(fd, 0xA0, CardRes(crtc_id_ptr=ctypes.addressof(crtcs), count_crtcs=res.count_crtcs))
for cid in list(crtcs)[:res.count_crtcs]:
    c = Crtc(crtc_id=cid); ioctl(fd, 0xA1, c)
    print(f"crtc {cid}: fb={c.fb_id} active={c.mode_valid} {c.mode.hdisplay}x{c.mode.vdisplay}@{c.mode.vrefresh}")
os.close(fd)
