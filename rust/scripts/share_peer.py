"""The Python client's share engine as the other half of `cargo run -p wire-media --example share`.

    python share_peer.py view <folder>            watch, in the Python client's own viewer window
    python share_peer.py receive <folder>         the same without a window
    python share_peer.py send <folder> <seconds>  share made-up moving pictures with the time in the corner
    python share_peer.py send-with-sound ...      the same, with what the default speaker plays
    python share_peer.py send-vp8 ...             the same in VP8, made by libvpx on the CPU

Offer and answer go through files in the folder. Nothing on the screen is captured, no account is used, and no
STUN server is asked. Needs a Python with Wire's dependencies.
"""
import json
import multiprocessing as mp
import os
import sys
import tempfile
import time
from pathlib import Path

os.environ["XDG_DATA_HOME"] = tempfile.mkdtemp(prefix="wire-share-peer-")
sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import numpy as np  # noqa: E402
import wire  # noqa: E402
import wire_webrtc  # noqa: E402
from aiortc import RTCConfiguration  # noqa: E402

WIDTH, HEIGHT, FPS = 1920, 1080, 60
SQUARE, BITS = 16, 48  # as in wire-media/src/stamp.rs

wire_webrtc.ice_configuration = lambda: RTCConfiguration([])


def stamp_word(value):
    check = 0x5A
    for byte in value.to_bytes(4, "big"):
        check = (check << 1 & 0xFF | check >> 7) ^ byte
    return 0b10110010 << 40 | value << 8 | check


def read_stamp(frame):
    centre = [(bit * SQUARE + SQUARE // 2) * frame.shape[1] // WIDTH for bit in range(BITS)]
    row = frame[(SQUARE // 2) * frame.shape[1] // WIDTH, centre, 1] > 127
    word = int("".join("1" if bit else "0" for bit in row), 2)
    value = word >> 8 & 0xFFFFFFFF
    return value if stamp_word(value) == word else None


class MadeUpCapture(wire_webrtc.LatestFrameCapture):
    def _run(self):
        rows = np.arange(HEIGHT * 2, dtype=np.uint16)[:, None]
        columns = np.arange(WIDTH, dtype=np.uint16)[None, :]
        scenery = np.zeros((HEIGHT * 2, WIDTH, 4), np.uint8)
        noise = np.random.default_rng(1).random((HEIGHT * 2, WIDTH)) > 0.8
        scenery[..., 0] = np.where((rows // 90 + columns // 160) % 3 == 0, 200, 40)
        scenery[..., 1] = columns * 255 // WIDTH
        scenery[..., 2] = np.where(noise & (rows % 18 < 11) & (columns // 400 % 2 == 0), 230, 40)
        count, due = 0, time.monotonic()
        while not self.stop.is_set():
            top = count * 6 % HEIGHT
            picture = scenery[top:top + HEIGHT].copy()
            word = stamp_word(int(time.monotonic() * 1000) & 0xFFFFFFFF)
            for bit in range(BITS):
                on = word >> (BITS - 1 - bit) & 1
                picture[:SQUARE, bit * SQUARE:(bit + 1) * SQUARE] = 255 if on else 0
            self._publish(picture, None, capture_cursor=False)
            count += 1
            due = max(due + 1 / self.fps, time.monotonic() - 0.02)
            time.sleep(max(0, due - time.monotonic()))


def read(path):
    while not path.exists():
        time.sleep(0.02)
    return path.read_text()


def write(path, text):
    part = path.with_suffix(".part")
    part.write_text(text)
    part.rename(path)


def view(folder, window):
    offer = {"sdp": read(folder / "offer"), "type": "offer"}
    frames, stop, arrivals, over = mp.Queue(maxsize=1), mp.Event(), [], []

    def on_frame(frame):
        value = read_stamp(frame)
        if value is not None:
            arrivals.append((value, time.monotonic() * 1000))
        while frames.full():
            try:
                frames.get_nowait()
            except Exception:
                break
        try:
            frames.put_nowait(frame)
        except Exception:
            pass

    share = wire_webrtc.WebRTCShare(lambda _: None, on_frame, over.append, WIDTH, HEIGHT, FPS)
    viewer = mp.Process(target=wire.screen_viewer_process, args=(frames, "Wire screen share - rust", stop), daemon=True)
    if window:
        viewer.start()
    write(folder / "answer", share.call(share.answer(offer)).result(timeout=35)["sdp"])
    while (viewer.is_alive() or not window) and not {"closed", "failed", "stream ended"} & set(over):
        time.sleep(0.1)
    stop.set()
    if window:
        viewer.join(3)
    share.close()
    news = [pair for i, pair in enumerate(arrivals) if i == 0 or pair[0] != arrivals[i - 1][0]]
    news = [pair for pair in news if pair[1] > news[0][1] + 1000]
    gaps = sorted(b[1] - a[1] for a, b in zip(news, news[1:]))
    ages = sorted(at - value for value, at in news)
    print(f"python viewer: states {over}, {len(gaps) / (news[-1][1] - news[0][1]) * 1000:.1f} different pictures "
          f"decoded per second, longest gap {gaps[-1]:.0f} ms, drawn to decoded {ages[len(ages) // 2]:.0f} ms")


def send(folder, seconds, sound=False, codec="auto"):
    wire_webrtc.LatestFrameCapture = MadeUpCapture
    share = wire_webrtc.WebRTCShare(lambda _: None, lambda _: None, lambda _: None, WIDTH, HEIGHT, FPS, bitrate=12_000_000,
                                    system_audio=sound, codec=codec, hardware=codec == "auto")
    offer = share.call(share.offer()).result(timeout=35)
    write(folder / "offer", offer["sdp"])
    answer = {"sdp": read(folder / "answer"), "type": "answer"}
    share.call(share.remote(answer)).result(timeout=35)
    time.sleep(seconds)
    print("python sender:", json.dumps({key: value for key, value in share.snapshot().items()
                                        if isinstance(value, (int, float, str))}))
    share.close()


if __name__ == "__main__":
    folder = Path(sys.argv[2])
    if sys.argv[1] in ("view", "receive"):
        view(folder, sys.argv[1] == "view")
    else:
        send(folder, float(sys.argv[3]), sys.argv[1] == "send-with-sound",
             "VP8" if sys.argv[1] == "send-vp8" else "auto")
    sys.stdout.flush()
    os._exit(0)  # aiortc leaves threads behind
