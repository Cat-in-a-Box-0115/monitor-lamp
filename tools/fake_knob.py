"""A fake knob for testing Detent's link without the hardware.

Needs a virtual COM-port pair (com0com, https://com0com.sourceforge.net) and pyserial (pip install pyserial).
Detent looks for the knob's USB VID/PID, which a com0com port doesn't have, so start Detent with
DETENT_KNOB_PORT=COMx (the other end of the pair) to point it at the port directly.

  python tools/fake_knob.py COM11

Without a COM pair (com0com's driver is refused on Windows 11 with Secure Boot on), use TCP instead:
start Detent with DETENT_KNOB_PORT=tcp:127.0.0.1:5577 and run

  python tools/fake_knob.py tcp:5577

Select the HELLO capabilities with --profile legacy (default), media, or modern.
For example, python tools/fake_knob.py --profile modern tcp:5577.
Use --setup-result failed or --setup-result timeout to exercise setup errors.
In TCP mode the simulator stays listening when Detent reconnects after a timeout.

Prints every message Detent sends, and sends LAMP_STATE with a new brightness every 5 s, the way the
real knob reports a change it made to the lamp. It also answers a firmware update like the real knob
(the received image is saved as fake_knob_fw.bin), and takes keys in its console window:

  m  mute / unmute the mic           [ ]  monitor brightness -10 / +10
  v  first app's volume -10          t T  turn +1 / -1 (scrolls or zooms in an app mode)
"""
import argparse
import socket
import struct, time, zlib


CAP_MEDIA_EXT = 1 << 8
CAP_DIAL_MODE = 1 << 9
CAP_BLE_ART = 1 << 10
CAP_USB_RESUME = 1 << 11
CAP_SURFACE_DIAL = 1 << 12
PROFILES = {
    "legacy": 0,
    "media": CAP_MEDIA_EXT,
    "modern": CAP_MEDIA_EXT | CAP_DIAL_MODE | CAP_BLE_ART | CAP_USB_RESUME | CAP_SURFACE_DIAL,
}
MODES = ["volume", "scroll", "zoom", "sideways", "brush/undo", "Surface Dial"]


def cobs_encode(data: bytes) -> bytes:
    out, block = bytearray(), bytearray()
    for b in data:
        if b == 0:
            out += bytes([len(block) + 1]) + block; block = bytearray()
        else:
            block.append(b)
            if len(block) == 254:
                out += bytes([255]) + block; block = bytearray()
    out += bytes([len(block) + 1]) + block
    return bytes(out)

def cobs_decode(data: bytes) -> bytes:
    out, i = bytearray(), 0
    while i < len(data):
        code = data[i]
        if code == 0 or i + code > len(data):
            raise ValueError("bad cobs")
        out += data[i + 1:i + code]; i += code
        if code < 255 and i < len(data):
            out.append(0)
    return bytes(out)

def frame(ty: int, payload: bytes) -> bytes:
    return cobs_encode(bytes([ty]) + struct.pack("<H", len(payload)) + payload) + b"\0"

def s(text: str) -> bytes:
    b = text.encode()[:255]
    return bytes([len(b)]) + b

def strs(p: bytes, n: int):
    out = []
    for _ in range(n):
        l = p[0]; out.append(p[1:1 + l].decode(errors="replace")); p = p[1 + l:]
    return out, p

def describe(ty: int, p: bytes) -> str:
    if ty == 0x01:
        proto, caps = struct.unpack("<BI", p[:5])
        return f"HELLO proto={proto} caps={caps:#06x} app={strs(p[5:], 1)[0][0]}"
    if ty == 0x10:
        playing, pos, dur = struct.unpack("<BII", p[:9]); (t, a), _ = strs(p[9:], 2)
        return f"NOW_PLAYING {'>' if playing else '||'} {pos/1000:.1f}/{dur/1000:.0f}s  {t} - {a}"
    if ty == 0x11:
        art, w, h, c, n = struct.unpack("<IHHHH", p[:12]); return f"COVER {art:08x} {w}x{h} chunk {c + 1}/{n}"
    if ty == 0x12:
        lid = struct.unpack("<I", p[:4])[0]; (pr, cu, nx), _ = strs(p[4:], 3); return f"LYRICS #{lid}: {cu}"
    if ty == 0x13: return "LYRICS_NONE"
    if ty == 0x14:
        v = ["-" if x == 255 else x for x in p[:5]]; return f"PC_STATS cpu {v[0]}% {v[1]}C  gpu {v[2]}% {v[3]}C  ram {v[4]}%  {strs(p[5:], 1)[0][0]}"
    if ty == 0x20: (ssid, _pw, ip, _tok), _ = strs(p, 4); return f"PROVISION ssid={ssid} lamp={ip} (password and token hidden)"
    if ty == 0x21: u, tz = struct.unpack("<Ih", p); return f"TIME {time.strftime('%Y-%m-%d %H:%M:%S', time.gmtime(u + tz * 60))}"
    if ty == 0x22: return "WEATHER_LOCATION"
    if ty == 0x15: return "AUDIO_APPS " + (", ".join(f"{a['name']} {a['vol']}%{' muted' if a['muted'] else ''}" for a in apps_of(p)) or "(none)")
    if ty == 0x16: return "MIC " + {0: "on", 1: "muted"}.get(p[0], "none")
    if ty == 0x17: return "MONITOR " + ("no ddc" if p[0] == 255 else f"{p[0]}%")
    if ty == 0x18: return f"FOCUS mode {MODES[p[0]] if p[0] < len(MODES) else p[0]}  {strs(p[1:], 1)[0][0]}"
    if ty == 0x40: size, crc = struct.unpack("<II", p[:8]); return f"FW_BEGIN {size} bytes crc {crc:08x} version {strs(p[8:], 1)[0][0]}"
    if ty == 0x42: return "FW_END"
    return f"type {ty:#04x}, {len(p)} bytes"

def apps_of(p: bytes):
    out, n, p = [], p[0], p[1:]
    for _ in range(n):
        i, vol, muted = struct.unpack("<IBB", p[:6]); (name,), p = strs(p[6:], 1)
        out.append({"id": i, "vol": vol, "muted": bool(muted), "name": name})
    return out

def fw_status(state: int, offset: int, text: str = "") -> bytes:
    return frame(0x43, struct.pack("<BI", state, offset) + s(text))

def key():
    """A key pressed in this console, if any (Windows only)"""
    try:
        import msvcrt
    except ImportError:
        return None
    return msvcrt.getwch() if msvcrt.kbhit() else None

class TcpPort:
    """An accepted TCP connection with the read/write interface used by pyserial."""
    def __init__(self, client: socket.socket):
        self.sock = client
        self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.sock.settimeout(0.05)

    def read(self, n: int) -> bytes:
        try:
            data = self.sock.recv(n)
        except socket.timeout:
            return b""
        if not data:
            raise ConnectionAbortedError("Detent closed the connection")
        return data

    def write(self, data: bytes):
        self.sock.sendall(data)

def serve_tcp(tcp_port: int, caps: int, setup_result: str):
    with socket.socket() as server:
        server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        server.bind(("127.0.0.1", tcp_port))
        server.listen(1)
        print(f"waiting for Detent on tcp port {server.getsockname()[1]}...")
        while True:
            client, _ = server.accept()
            with client:
                print("Detent connected")
                try:
                    serve_link(TcpPort(client), caps, setup_result)
                except (ConnectionError, socket.timeout) as error:
                    print(f"Detent disconnected: {error}")


def serve_link(port, caps: int, setup_result: str):
    port.write(frame(0x01, struct.pack("<BI", 2, caps) + s("fake-0.2")))
    buf, bright, next_state = bytearray(), 30, time.time() + 5
    apps, mic, monitor, fw, mode = [], False, 50, None, 0
    focus_id = 0
    while True:
        buf += port.read(4096)
        while 0 in buf:
            i = buf.index(0); raw = bytes(buf[:i]); del buf[:i + 1]
            if not raw: continue
            try:
                d = cobs_decode(raw); ty, n = d[0], struct.unpack("<H", d[1:3])[0]
                if n != len(d) - 3: print("bad length"); continue
                p = d[3:]
                if ty in (0x20, 0x22) and setup_result != "timeout":
                    saved = setup_result == "saved"
                    reply = ("Provisioning saved" if saved else "Provisioning failed") if ty == 0x20 else (
                        "Weather location saved" if saved else "Weather location save failed")
                    port.write(frame(0x31, s(reply)))
                if ty == 0x15: apps = apps_of(p)
                if ty == 0x16: mic = p[0] == 1
                if ty == 0x17 and p[0] != 255: monitor = p[0]
                if ty == 0x18:
                    mode = p[0]
                    focus_id = 0
                if ty == 0x1d and caps & CAP_DIAL_MODE:
                    _, rest = strs(p[1:], 1)
                    focus_id, = struct.unpack("<I", rest)
                if ty == 0x41:  # FW_DATA: print every 64th chunk only
                    off = struct.unpack("<I", p[:4])[0]
                    if fw is not None and off == len(fw["data"]): fw["data"] += p[4:]
                    if off // 1024 % 64 == 0: print(f"FW_DATA at {off}")
                    port.write(fw_status(0, len(fw["data"]) if fw else 0))
                    continue
                if ty == 0x40:
                    size, crc = struct.unpack("<II", p[:8]); fw = {"size": size, "crc": crc, "data": bytearray()}
                    port.write(fw_status(0, 0))
                if ty == 0x42 and fw is not None:
                    good = len(fw["data"]) == fw["size"] and zlib.crc32(fw["data"]) == fw["crc"]
                    open("fake_knob_fw.bin", "wb").write(fw["data"])
                    port.write(fw_status(2 if good else 1, len(fw["data"]), "" if good else "crc mismatch"))
                    print("firmware received:", "ok, saved as fake_knob_fw.bin" if good else "CRC MISMATCH")
                if ty != 0x11 or p[8:10] == b"\0\0":  # print the first chunk of each cover only
                    print(describe(ty, p))
            except (ConnectionError, socket.timeout):
                raise
            except Exception as e:
                print("bad frame:", e)
        if time.time() > next_state:
            bright = 30 if bright >= 90 else bright + 20
            port.write(frame(0x30, struct.pack("<BBBHBI", 0x02, 1, bright, 4000, 0, 0)))  # changed = brightness
            print(f"-> LAMP_STATE bright {bright}%")
            next_state = time.time() + 5
        k = key()
        if k == "m":
            port.write(frame(0x33, bytes([0 if mic else 1]))); print(f"-> SET_MIC {'on' if mic else 'muted'}")
        elif k in ("[", "]"):
            monitor = max(0, min(100, monitor + (10 if k == "]" else -10)))
            port.write(frame(0x34, bytes([monitor]))); print(f"-> SET_MONITOR {monitor}%")
        elif k == "v" and apps:
            a = apps[0]; vol = max(0, a["vol"] - 10)
            port.write(frame(0x32, struct.pack("<IBB", a["id"], vol, 0))); print(f"-> SET_APP_VOLUME {a['name']} {vol}%")
        elif k in ("t", "T"):
            steps = 1 if k == "t" else -1
            if mode == 5:
                print("Surface Dial turns use Windows HID")
            elif focus_id:
                port.write(frame(0x39, struct.pack("<BbI", mode, steps, focus_id)))
                print(f"-> SCOPED_TURN {steps} in mode {mode}, focus {focus_id}")
            else:
                port.write(frame(0x35, struct.pack("<Bb", mode, steps)))
                print(f"-> TURN {steps} in mode {mode}")

def main():
    parser = argparse.ArgumentParser(description="Simulate a Detent knob over serial or TCP.")
    parser.add_argument("port", help="serial port (e.g. COM11) or tcp:PORT")
    parser.add_argument("--profile", choices=PROFILES, default="legacy",
                        help="HELLO capability profile (default: legacy)")
    parser.add_argument("--setup-result", choices=("saved", "failed", "timeout"), default="saved",
                        help="result for Wi-Fi and weather setup")
    args = parser.parse_args()
    caps = PROFILES[args.profile]
    if args.port.startswith("tcp:"):
        serve_tcp(int(args.port[4:]), caps, args.setup_result)
    else:
        import serial  # pyserial
        with serial.Serial(args.port, 115200, timeout=0.05) as port:
            serve_link(port, caps, args.setup_result)


if __name__ == "__main__":
    main()
