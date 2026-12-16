"""Live end-to-end tests: real wire-server + several headless wire clients.

Opt-in (slow, needs the full runtime + PipeWire/PulseAudio):
    WIRE_E2E=1 python -m unittest tests.test_e2e_live -v
Extra:
    WIRE_E2E_SUDO=1   network-drop and forced-TURN tests (passwordless sudo nft)
    WIRE_E2E_TURN=turn:127.0.0.1:3478?transport=tcp  WIRE_E2E_TURN_SECRET=<32+ chars>
                      coturn for the forced relay (e.g. podman coturn/coturn
                      --use-auth-secret --allow-loopback-peers --min-port=50000 --max-port=50100)
    WIRE_E2E_BIG=1    1 GB transfer with a mid-transfer drop + resume
Audio is injected from silent null sinks (tones into module-null-sink), and every
client plays into a null sink, so nothing is ever audible.
"""
import hashlib
import json
import os
import re
import shutil
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

from tests import harness

E2E = os.environ.get("WIRE_E2E") == "1"
SUDO = os.environ.get("WIRE_E2E_SUDO") == "1"
TURN = os.environ.get("WIRE_E2E_TURN", "")
TURN_SECRET = os.environ.get("WIRE_E2E_TURN_SECRET", "")


def sha(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        while block := handle.read(1 << 20):
            digest.update(block)
    return digest.hexdigest()


def pactl(*args):
    return subprocess.run(["pactl", *args], capture_output=True, text=True)


class SilentAudio:
    """Per-client tone sources and one null output sink; all inaudible."""

    def __init__(self, names):
        self.modules, self.feeders = [], []
        self.sources = {}
        for sink, _ in [("wire_test_null", None)] + [(f"wire_tone_{n}", None) for n in names]:
            if sink not in pactl("list", "short", "sinks").stdout:
                out = pactl("load-module", "module-null-sink", f"sink_name={sink}")
                if out.returncode == 0:
                    self.modules.append(out.stdout.strip())
        for index, name in enumerate(names):
            freq = 220 + 110 * index  # distinct tones so echo cancellation keeps them apart
            self.feeders.append(subprocess.Popen(
                ["ffmpeg", "-loglevel", "error", "-re", "-f", "lavfi", "-i",
                 f"sine=f={freq}:r=48000,tremolo=f=3:d=0.8,volume=5", "-f", "pulse", "-device", f"wire_tone_{name}", "wire_tone_feed"],
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
            self.sources[name] = f"wire_tone_{name}.monitor"

    def close(self):
        for feeder in self.feeders:
            feeder.terminate()
        for module in self.modules:
            pactl("unload-module", module)


def rx(stats, who):
    found = re.findall(rf"{who}: \w+ recv (\d+) kbps", stats)
    return float(found[-1]) if found else 0.0


@unittest.skipUnless(E2E, "set WIRE_E2E=1 for live multi-client tests")
class LiveWire(unittest.TestCase):
    NAMES = ("alice1", "bob1", "carol1")

    @classmethod
    def setUpClass(cls):
        cls.media = Path(tempfile.mkdtemp(prefix="wire-media-"))
        (cls.media / "small.txt").write_text("small hello\n")
        subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "mandelbrot=size=1600x1200", "-frames:v", "1",
                        str(cls.media / "big.png")], check=True)
        subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=640x480", "-frames:v", "1",
                        str(cls.media / "pic.webp")], check=True)
        subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=1280x720:rate=30", "-t", "3",
                        "-c:v", "libx264", "-pix_fmt", "yuv420p", str(cls.media / "clip.mp4")], check=True)
        env = {"WIRE_TURN_URLS": TURN, "WIRE_TURN_SECRET": TURN_SECRET} if TURN else {}
        cls.server = harness.Server(env=env).start()
        cls.audio = SilentAudio([n[0] for n in cls.NAMES])
        cls.clients = {}
        for name in cls.NAMES:
            client = harness.Client(name, cls.server, env={"PULSE_SINK": "wire_test_null",
                                                           "PULSE_SOURCE": cls.audio.sources[name[0]]}).start()
            cls.clients[name] = client
        time.sleep(2)
        for client in cls.clients.values():
            client.signup()
            client.cmd("/voice input pulse"), client.cmd("/voice output pulse"), client.cmd("/voice open")
        a, b, c = (cls.clients[n] for n in cls.NAMES)
        for one, other in ((a, b), (a, c), (b, c)):
            one.cmd(f"/friend add {other.name}", "friend request sent")
            other.cmd(f"/friend accept {one.name}", "friends with")
        cls.room(a, b)

    @classmethod
    def tearDownClass(cls):
        for client in cls.clients.values():
            client.stop()
        cls.server.stop()
        cls.audio.close()
        shutil.rmtree(cls.media, ignore_errors=True)

    @staticmethod
    def room(caller, callee, timeout=90):
        mark = callee.mark()
        caller.send(f"/open {callee.name}")
        callee.wait("wants to open a room", timeout, mark)
        callee.cmd(f"/accept {caller.name}", "room open", timeout)
        caller.wait("room open", timeout)
        time.sleep(1)

    def offer(self, path, kind="file", extra=""):
        a, b = self.clients["alice1"], self.clients["bob1"]
        mark = b.mark()
        a.send(f"/send {extra}{path}")
        text = b.wait(f"/{kind} accept", 120, mark)
        code = re.findall(rf"/{kind} accept (\w+)", text)[-1]
        mark = b.mark()
        b.send(f"/{kind} accept {code}")
        return mark

    # -- chat and commands
    def test_01_help_lists_every_section(self):
        out = self.clients["carol1"].cmd("/help", "/quit")
        for section in ("CHAT", "FILES & MEDIA", "CALLS & SCREEN SHARE", "GROUPS", "PEOPLE & SECURITY", "ACCOUNT & SETTINGS"):
            self.assertIn(section, out)
        for topic in ("share", "voice", "mute", "sendfile", "group", "settings", "friends"):
            self.assertNotIn("no help for", self.clients["carol1"].cmd(f"/help {topic}"))

    def test_02_direct_chat_history_search_reply_react_edit_delete(self):
        a, b = self.clients["alice1"], self.clients["bob1"]
        mark = b.mark()
        a.send("hello bob e2e")
        b.wait("hello bob e2e", 30, mark)
        out = b.cmd("/history alice1 ids", "end earlier messages")
        code = re.findall(r"hello bob e2e\s+\((\w+)\)", out)[-1]
        self.assertIn("hello bob e2e", b.cmd("/search e2e", "hello bob"))
        mark = a.mark()
        b.send(f"/reply {code} hi alice")
        a.wait("hi alice", 30, mark)
        b.cmd(f"/react {code} 👍")
        out = a.cmd(f"/edit {code} hello bob edited")
        self.assertNotIn("error", out.lower())

    def test_03_safety_identity_presence(self):
        a, b = self.clients["alice1"], self.clients["bob1"]
        number_a = re.findall(r"safety number with bob1: ([\d ]+)", a.cmd("/safety bob1", "safety number"))[-1]
        number_b = re.findall(r"safety number with alice1: ([\d ]+)", b.cmd("/safety alice1", "safety number"))[-1]
        self.assertEqual(number_a.strip(), number_b.strip())
        self.assertRegex(a.cmd("/friends", "carol1"), r"carol1.*online")
        self.assertIn("ping:", a.cmd("/ping", "ping:"))
        self.assertIn("WIRE SERVER STATUS", a.cmd("/server stats", "queued packets"))

    # -- files and media
    def test_10_small_file_and_video(self):
        for name in ("small.txt", "clip.mp4"):
            mark = self.offer(self.media / name)
            text = self.clients["bob1"].wait("received and verified", 60, mark)
            got = re.findall(r"verified: (.*)", text)[-1].strip()
            self.assertEqual(sha(got), sha(self.media / name))
        self.assertIn("/preview", self.clients["bob1"].output())

    def test_11_images_webp_and_original(self):
        b = self.clients["bob1"]
        mark = self.offer(self.media / "pic.webp", "image")
        b.wait("image received: pic", 60, mark)
        mark = self.offer(self.media / "big.png", "image")
        self.assertIn("big.webp", b.wait("image received:", 60, mark))  # large PNG is re-encoded to WebP
        mark = self.offer(self.media / "big.png", "image", "--original ")
        self.assertIn("big", b.wait("image received:", 60, mark))
        originals = list((b.home / "Downloads" / "Wire").rglob("big*.png"))
        self.assertTrue(any(sha(p) == sha(self.media / "big.png") for p in originals))

    @unittest.skipUnless(SUDO, "needs WIRE_E2E_SUDO=1 to drop the link")
    def test_12_drop_resume_and_tamper(self):
        a, b = self.clients["alice1"], self.clients["bob1"]
        size = 1024 ** 3 if os.environ.get("WIRE_E2E_BIG") == "1" else 150 * 1024 ** 2
        for tamper in (False, True):
            blob = self.media / ("tamper.bin" if tamper else "big.bin")
            with open(blob, "wb") as handle:
                for _ in range(size // (1 << 24)):
                    handle.write(os.urandom(1 << 24))
            mark = self.offer(blob)
            b.wait("downloading", 60, mark)
            time.sleep(3)
            mark = b.mark()
            with harness.UdpBlock(harness.udp_ports(b.proc.pid)):
                text = b.wait("file resume", 90, mark)
            code = re.findall(r"/file resume (\w+)", text)[-1]
            time.sleep(3)
            if tamper:
                part = next((b.home / "Downloads/Wire/Files").glob(f".{blob.name}.*.part"))
                with open(part, "r+b") as handle:
                    handle.seek(100)
                    handle.write(b"TAMPERED")
            self.room(a, b)
            mark = b.mark()
            b.send(f"/file resume {code}")
            text = b.wait(lambda t: "verified:" in t or "failed" in t, 600, mark)
            if tamper:
                self.assertIn("failed verification", text)
            else:
                self.assertEqual(sha(re.findall(r"verified: (.*)", text)[-1].strip()), sha(blob))
            blob.unlink()

    # -- groups
    def test_20_group_three_clients_offline_member_kick_leave(self):
        a, b, c = (self.clients[n] for n in self.NAMES)
        a.cmd("/group create crew bob1 carol1", "crew")
        b.wait("/group accept crew", 30)
        c.wait("/group accept crew", 30)
        b.cmd("/group accept crew"), c.cmd("/group accept crew")
        time.sleep(1)
        for client in (a, b, c):
            client.cmd("/group open crew", "group open: crew")
        mb, mc = b.mark(), c.mark()
        a.send("hi crew")
        b.wait("hi crew", 30, mb), c.wait("hi crew", 30, mc)
        c.stop()
        time.sleep(3)
        mb = b.mark()
        a.send("while carol away")
        b.wait("while carol away", 30, mb)
        c2 = harness.Client("carol1", self.server, home=c.home, env=c.env).start()
        self.clients["carol1"] = c2
        time.sleep(2)
        c2.login()
        c2.cmd("/group open crew", "group open: crew", 10)  # no "groups refreshed, run again"
        c2.wait("while carol away", 150, 0)
        a.cmd("/group kick crew carol1")
        time.sleep(1)
        self.assertNotIn("carol1", a.cmd("/group members crew", "MEMBERS").split("MEMBERS")[-1])
        b.cmd("/group leave crew", "left group")
        for client in self.clients.values():
            client.cmd("/exit")
        self.room(a, b)

    # -- voice
    def test_30_voice_one_to_one_and_three_way(self):
        a, b, c = (self.clients[n] for n in self.NAMES)
        mark = b.mark()
        a.send("/room bob1"), a.send("/call")
        b.wait("/acceptcall alice1", 30, mark)
        b.cmd("/acceptcall alice1")
        a.wait("voice call connected with bob1", 30)
        time.sleep(6)
        self.assertGreater(rx(b.cmd("/voice stats", "alice1:"), "alice1"), 5)
        a.cmd("/voice mute"), time.sleep(4)
        self.assertLess(rx(b.cmd("/voice stats", "alice1:"), "alice1"), 3)
        a.cmd("/voice unmute"), time.sleep(4)
        self.assertGreater(rx(b.cmd("/voice stats", "alice1:"), "alice1"), 5)
        b.cmd("/voice deafen")
        self.assertIn("deafened", b.cmd("/voice stats", "voice:"))
        b.cmd("/voice undeafen")
        b.cmd("/voice volume alice1 40")
        self.assertIn("volume 40%", b.cmd("/voice stats", "alice1:"))
        self.assertIn("hold F9", a.cmd("/voice ptt f9", "push-to-talk"))
        time.sleep(4)
        self.assertLess(rx(b.cmd("/voice stats", "alice1:"), "alice1"), 3)
        a.cmd("/voice ptt off"), time.sleep(4)
        self.assertGreater(rx(b.cmd("/voice stats", "alice1:"), "alice1"), 5)
        self.room(b, c)
        self.room(a, c)
        mark = c.mark()
        a.send("/call carol1")
        c.wait("/acceptcall alice1", 60, mark)
        c.cmd("/acceptcall alice1")
        pairs = (("carol1", "alice1"), ("carol1", "bob1"), ("bob1", "carol1"), ("alice1", "carol1"))
        deadline = time.time() + 40
        while True:
            time.sleep(4)
            stats = {x.name: x.cmd("/voice stats", "voice:") for x in (a, b, c)}
            silent = [(l, sp) for l, sp in pairs if rx(stats[l], sp) <= 5]
            if not silent or time.time() > deadline:
                break
        self.assertEqual(silent, [], f"cannot hear: {silent}\n{stats}")
        for client in (a, b, c):
            client.cmd("/hangup")

    # -- resilience
    def test_40_directory_restart_reconnects(self):
        a, b = self.clients["alice1"], self.clients["bob1"]
        ma, mb = a.mark(), b.mark()
        self.server.stop()
        time.sleep(2)
        self.server.start()
        a.wait("directory reconnected", 90, ma)
        b.wait("directory reconnected", 90, mb)

    def test_41_old_protocol_refused(self):
        old = Path(tempfile.mkdtemp(prefix="wire-old-"))
        for source in harness.ROOT.glob("*.py"):
            shutil.copy(source, old)
        text = (old / "wire.py").read_text()
        (old / "wire.py").write_text(re.sub(r'PROTOCOL_VERSION = "[\d.]+"', 'PROTOCOL_VERSION = "1.5.0"', text))
        client = harness.Client("oldie1", self.server, root=old).start()
        try:
            time.sleep(2)
            client.private()
            client.send("signup oldie1"), client.send(client.password), client.send(client.password)
            client.wait("made user", 30)
            client.send("login oldie1"), client.send(client.password)
            self.assertIn("needs Wire", client.wait("directory offline", 30))
        finally:
            client.stop()
            shutil.rmtree(old, ignore_errors=True)

    def test_42_second_device_logout_and_settings(self):
        second = harness.Client("alice1", self.server).start()
        try:
            time.sleep(2)
            second.private()
            second.login()
            self.assertIn("identity restored", second.output())
            pattern = r"([0-9A-F]{4}(?: [0-9A-F]{4}){15})"
            first = re.findall(pattern, self.clients["alice1"].cmd("/identity", lambda t: re.search(pattern, t)))[-1]
            self.assertEqual(first, re.findall(pattern, second.cmd("/identity", lambda t: re.search(pattern, t)))[-1])
            second.cmd("/logout", "signed out of alice1")
            self.assertIn("no peers", second.cmd("/peers"))
        finally:
            second.stop()


if __name__ == "__main__":
    unittest.main()
