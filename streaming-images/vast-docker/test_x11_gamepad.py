"""Read a real gamepad frame through the packaged Selkies add-ons, as non-root.

Usage: python3 test_x11_gamepad.py STAGED_SUNSHINE_PREFIX
"""

import ctypes
import fcntl
import os
from pathlib import Path
import select
import socket
import struct
import subprocess
import sys
import tempfile

FRAME = struct.Struct("=I4h2B2x")
EVENT = struct.Struct("@llHHi")


def reader(name):
    udev = ctypes.CDLL("libudev.so.1")
    udev.udev_new.restype = ctypes.c_void_p
    pointer = ctypes.c_void_p
    udev.udev_enumerate_new.argtypes = (pointer,)
    udev.udev_enumerate_new.restype = pointer
    udev.udev_enumerate_add_match_subsystem.argtypes = (pointer, ctypes.c_char_p)
    udev.udev_enumerate_scan_devices.argtypes = (pointer,)
    udev.udev_enumerate_get_list_entry.argtypes = (pointer,)
    udev.udev_enumerate_get_list_entry.restype = pointer
    udev.udev_list_entry_get_name.argtypes = (pointer,)
    udev.udev_list_entry_get_name.restype = ctypes.c_char_p
    udev.udev_list_entry_get_next.argtypes = (pointer,)
    udev.udev_list_entry_get_next.restype = pointer
    udev.udev_enumerate_unref.argtypes = (pointer,)
    udev.udev_device_new_from_syspath.argtypes = (pointer, ctypes.c_char_p)
    udev.udev_device_new_from_syspath.restype = pointer
    udev.udev_device_get_property_value.argtypes = (ctypes.c_void_p, ctypes.c_char_p)
    udev.udev_device_get_property_value.restype = ctypes.c_char_p
    udev.udev_device_unref.argtypes = (ctypes.c_void_p,)
    udev.udev_unref.argtypes = (ctypes.c_void_p,)
    context = udev.udev_new()
    enumeration = udev.udev_enumerate_new(context)
    assert udev.udev_enumerate_add_match_subsystem(enumeration, b"input") == 0
    assert udev.udev_enumerate_scan_devices(enumeration) == 0
    entry = udev.udev_enumerate_get_list_entry(enumeration)
    device = None
    while entry:
        path = udev.udev_list_entry_get_name(entry)
        if path.endswith(b"/" + name.encode()):
            device = udev.udev_device_new_from_syspath(context, path)
            break
        entry = udev.udev_list_entry_get_next(entry)
    assert device and udev.udev_device_get_property_value(device, b"ID_INPUT_JOYSTICK") == b"1"
    udev.udev_device_unref(device)
    udev.udev_enumerate_unref(enumeration)
    udev.udev_unref(context)

    node = "/dev/input/" + name
    # SDL2 uses libc stat() before opening a joystick. The interposer must
    # report the dynamic node even though no kernel device exists.
    stat = ctypes.CDLL(None).stat
    stat.argtypes = (ctypes.c_char_p, pointer)
    assert stat(os.fsencode(node), ctypes.create_string_buffer(512)) == 0
    fd = os.open(node, os.O_RDONLY)
    version = bytearray(4)
    fcntl.ioctl(fd, 0x80044501, version, True)  # EVIOCGVERSION
    assert struct.unpack("=I", version)[0] > 0
    print("ready", flush=True)
    frame = {}
    while True:
        block = os.read(fd, EVENT.size)
        assert len(block) == EVENT.size
        _, _, kind, code, value = EVENT.unpack(block)
        if kind == 0 and code == 0:  # SYN_REPORT
            break
        frame[kind, code] = value
    assert frame[1, 304] == 1  # BTN_SOUTH
    assert frame[3, 0] == 16000  # ABS_X
    assert frame[3, 1] == -12000  # ABS_Y
    assert frame[3, 2] == 128  # ABS_Z
    assert frame[3, 16] == -1  # ABS_HAT0X
    os.close(fd)


def verify(prefix):
    assert os.geteuid() != 0 and not Path("/dev/uinput").exists()
    libraries = prefix / "lib/noland-gamepad"
    helper = prefix / "libexec/noland-x11-gamepad"
    with tempfile.TemporaryDirectory(prefix="noland-pad-") as directory:
        parent, child = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        parent.settimeout(5)
        env = dict(os.environ, SELKIES_JS_SOCKET_PATH=directory)
        env["LD_PRELOAD"] = str(libraries / "selkies_input_interposer.so")
        with parent, child:
            producer = subprocess.Popen([helper], stdin=child, env=env)
            child.close()
            try:
                assert parent.recv(1) == b"\1", "gamepad helper did not create a virtual device"
                endpoint, = Path(directory).glob("selkies_event*.sock")
                name = endpoint.stem.removeprefix("selkies_")
                env["LD_PRELOAD"] += ":" + str(libraries / "libudev.so.1")
                with subprocess.Popen(
                    [sys.executable, __file__, "--reader", name], env=env, stdout=subprocess.PIPE,
                ) as consumer:
                    try:
                        assert select.select([consumer.stdout], [], [], 5)[0], "reader did not open gamepad"
                        assert consumer.stdout.readline() == b"ready\n"
                        parent.sendall(FRAME.pack(0x1004, 16000, 12000, 0, 0, 128, 0))
                        assert consumer.wait(timeout=5) == 0
                    finally:
                        if consumer.poll() is None:
                            consumer.terminate()
            finally:
                parent.close()
                try:
                    assert producer.wait(timeout=5) == 0
                except subprocess.TimeoutExpired:
                    producer.kill()
                    producer.wait()
                    raise
            assert not endpoint.exists(), "gamepad endpoint survived disconnect"
    print("Selkies gamepad: udev discovery, evdev ioctl, analog input, buttons and cleanup passed")


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--reader":
        reader(sys.argv[2])
    else:
        verify(Path(sys.argv[1]).resolve(strict=True))
