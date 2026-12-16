"""Run under dbus-run-session with python-dbus and PyGObject. Pass the binary path."""
import contextlib
import json
import os
import queue
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

import dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib

DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
player = "org.mpris.MediaPlayer2.Player"
props = "org.freedesktop.DBus.Properties"
loop = GLib.MainLoop()
frames = queue.Queue()
detections = queue.Queue()
mode = sys.argv[2] if len(sys.argv) > 2 else "bench"
disconnect = threading.Event()
ack = threading.Event()
private_output = threading.Event()


class Player(dbus.service.Object):
    album = "Album"
    identity = "Test"
    title = "Initial"
    status = "Playing"
    position = 0

    @dbus.service.method(props, in_signature="ss", out_signature="v")
    def Get(self, interface, key):
        if key == "Metadata" and self.title is None:
            return dbus.Dictionary({}, signature="sv")
        return {"Identity": self.identity, "PlaybackStatus": self.status,
                "Position": dbus.Int64(self.position * 1000000),
                "Metadata": dbus.Dictionary({
                    "xesam:title": self.title, "xesam:album": self.album,
                    "xesam:artist": ["Artist"], "mpris:length": dbus.Int64(300000000),
                    "mpris:trackid": dbus.ObjectPath("/track"),
                    "xesam:url": "https://user:secret-check@localhost/file",
                    "mpris:artUrl": "https://i.scdn.co/img?token=secret-check",
                }, signature="sv")}[key]

    @dbus.service.signal(props, signature="sa{sv}as")
    def PropertiesChanged(self, interface, values, invalidated):
        pass

    @dbus.service.signal(player, signature="x")
    def Seeked(self, pos):
        pass


def reply(conn, body):
    data = json.dumps(body).encode()
    conn.sendall(struct.pack("<II", 1, len(data)) + data)


def ipc(server):
    while True:
        try:
            conn, _ = server.accept()
        except OSError:
            return
        with contextlib.suppress(ConnectionError), conn, conn.makefile("rb") as stream:
            while header := stream.read(8):
                op, size = struct.unpack("<II", header)
                body = json.loads(stream.read(size))
                if op == 0:
                    reply(conn, {"cmd": "DISPATCH", "evt": "READY",
                                 "data": {"user": "secret-check"}})
                elif op == 1:
                    frames.put((time.monotonic(), body["args"]["activity"]))
                    response = {"cmd": "SET_ACTIVITY", "nonce": body["nonce"],
                                "data": body["args"]["activity"]}
                    if mode in ("malformed", "error", "timeout") and disconnect.is_set():
                        disconnect.clear()
                        if mode == "malformed":
                            conn.sendall(struct.pack("<II", 1, 65537))
                        elif mode == "error":
                            reply(conn, dict(response, evt="ERROR"))
                        continue
                    reply(conn, response)
                    if disconnect.is_set():
                        if mode == "restart":
                            server.close()
                        disconnect.clear()
                        break


def logs(process):
    for line in process.stdout:
        if "secret-check" in line:
            private_output.set()
        if "RPC acknowledgement accepted" in line:
            ack.set()
        if "MPRIS signal" in line:
            detections.put(time.monotonic())


def check_events():
    obj.status = "Paused"
    obj.PropertiesChanged(player, {"PlaybackStatus": obj.status}, [])
    assert frames.get(timeout=2)[1]["assets"]["small_image"] == "paused"
    obj.status = "Playing"
    obj.PropertiesChanged(player, {"PlaybackStatus": obj.status}, [])
    playing = frames.get(timeout=2)[1]
    assert playing["assets"]["small_image"] == "playing"
    for pos in [90, 10]:
        obj.position = pos
        obj.Seeked(pos * 1000000)
        activity = frames.get(timeout=2)[1]
        assert abs(time.time() - activity["timestamps"]["start"] - pos) < 2


def check_lifecycle():
    # A second connection gives the second player its own unique bus owner.
    second = dbus.bus.BusConnection(os.environ["DBUS_SESSION_BUS_ADDRESS"])
    other = Player(second, "/org/mpris/MediaPlayer2")
    other.title = "Other"
    second.request_name("org.mpris.MediaPlayer2.aaa")
    assert frames.get(timeout=2)[1]["details"] == "Other"
    second.close()
    assert frames.get(timeout=2)[1]["details"] == "Initial"
    bus.release_name("org.mpris.MediaPlayer2.bench")
    assert frames.get(timeout=2)[1] is None
    bus.request_name("org.mpris.MediaPlayer2.bench")
    assert frames.get(timeout=2)[1]["details"] == "Initial"


def check_delayed(proxy, url):
    # Never reply to CONNECT. The worker must not hold up either submission.
    obj.album = "Uncached"
    obj.title = "Waiting"
    start = time.monotonic()
    obj.PropertiesChanged(player, {"Metadata": obj.Get(player, "Metadata")}, [])
    end, activity = frames.get(timeout=2)
    assert activity["assets"]["large_image"] == "missing-cover"
    assert activity["details"] == "Waiting"
    print("uncached metadata ms", round((end - start) * 1000, 2))
    proxy.settimeout(2)
    conn, _ = proxy.accept()
    with conn:
        conn.settimeout(2)
        assert conn.recv(256).startswith(b"CONNECT ")
        obj.album = "Album"
        start = time.monotonic()
        for title in ["First", "Second", "Final"]:
            obj.title = title
            obj.PropertiesChanged(player, {"Metadata": obj.Get(player, "Metadata")}, [])
        end, activity = frames.get(timeout=2)
        assert activity["details"] == "Final" and activity["assets"]["large_image"] == url
        print("cached during stalled request ms", round((end - start) * 1000, 2))


def change(title):
    obj.title = title
    obj.PropertiesChanged(player, {"Metadata": obj.Get(player, "Metadata")}, [])


def workload(proc, soak):
    # Fixed emission times keep the workload independent of submission latency.
    process = Path(f"/proc/{proc.pid}")

    def cpu_ns():
        return sum(int(task.read_text().split()[0])
                   for task in process.glob("task/*/schedstat"))

    initial_cpu = cpu_ns()
    start = time.monotonic()
    titles = ["தமிழ்", "Кириллица", "日本語", "Final"]
    period, count = (5, int(sys.argv[3]) if len(sys.argv) > 3 else 36) if soak else (12, 4)
    rss = []
    latency = []
    for i in range(count):
        time.sleep(max(0, start + 0.5 + period * i - time.monotonic()))
        title = titles[i % len(titles)]
        sent = time.monotonic()
        change(title)
        end, activity = frames.get(timeout=11)
        assert activity["details"] == title
        latency.append(round((end - sent) * 1000, 2))
        stat = Path(f"/proc/{proc.pid}/stat").read_text().split()
        rss.append(int((process / "smaps_rollup").read_text().split("Rss:")[1].split()[0]))
    time.sleep(max(0, start + period * count - time.monotonic()))
    assert proc.poll() is None and frames.empty()
    elapsed = time.monotonic() - start
    print("seconds", round(elapsed, 2), "CPU percent",
          round((cpu_ns() - initial_cpu) / 1e7 / elapsed, 5))
    print("latency_ms", latency, "rss_KiB", rss, "threads", stat[19])


def run():
    with tempfile.TemporaryDirectory() as tmp, socket.socket(socket.AF_UNIX) as sock:
        sock.bind(tmp + "/discord-ipc-0")
        sock.listen()
        threading.Thread(target=ipc, args=(sock,), daemon=True).start()
        cache = Path(tmp) / "music-discord-rpc"
        cache.mkdir()
        url = "https://i.scdn.co/image/abcdef"
        entries = {"Artist - Album": json.dumps(url)}
        if mode == "large":
            entries.update({f"Artist - {i}": json.dumps(url) for i in range(19999)})
        (cache / "album_cache.db").write_text(json.dumps([entries, {}]))
        env = dict(os.environ, HOME=tmp, XDG_RUNTIME_DIR=tmp, XDG_CONFIG_HOME=tmp,
                   XDG_CACHE_HOME=tmp, HTTPS_PROXY="http://127.0.0.1:1", NO_PROXY="")
        env.pop("SNAP", None)
        env.pop("https_proxy", None)
        env.pop("no_proxy", None)
        if mode == "delayed":
            proxy = socket.socket()
            proxy.bind(("127.0.0.1", 0))
            proxy.listen()
            env["HTTPS_PROXY"] = f"http://127.0.0.1:{proxy.getsockname()[1]}"
        args = [sys.argv[1]]
        if mode not in ("compare", "soak"):
            args += ["--debug-log"]
        if mode == "allowlist":
            args += ["-a", "Test", "-a", "Other"]
        if mode in ("restart", "reconnect", "malformed", "error", "timeout"):
            disconnect.set()
            args += ["-i", "60"]
        if mode == "privacy":
            args += ["--lastfm-api-key", "secret-check", "-b", "mprisUrl"]
        if mode == "fallback":
            args += ["-i", "1"]
        if mode == "only":
            args += ["--only-when-playing"]
        if mode == "compare":
            args += ["-i", sys.argv[3]]
        start = time.monotonic()
        proc = subprocess.Popen(args, env=env, stderr=subprocess.STDOUT,
                                stdout=subprocess.PIPE, text=True)
        threading.Thread(target=logs, args=(proc,), daemon=True).start()
        try:
            initial, first = frames.get(timeout=15)
            if mode == "large":
                print("initial metadata ms", round((initial - start) * 1000, 2))
                assert first["details"] == "Initial"
                if first["assets"]["large_image"] != url:
                    initial, first = frames.get(timeout=5)
                print("initial cached artwork ms", round((initial - start) * 1000, 2))
                assert first["assets"]["large_image"] == url
                return
            assert first["assets"]["large_image"] == url
            if mode == "privacy":
                assert "secret-check" not in json.dumps(first)
                assert ack.wait(timeout=2)
                assert not private_output.is_set()
                return
            if mode == "restart":
                # Replace the listening socket after the first retry has failed.
                time.sleep(1.3)
                path = tmp + "/discord-ipc-0"
                os.unlink(path)
                with socket.socket(socket.AF_UNIX) as replacement:
                    replacement.bind(path)
                    replacement.listen()
                    threading.Thread(target=ipc, args=(replacement,), daemon=True).start()
                    end, activity = frames.get(timeout=5)
                    assert activity["details"] == "Initial"
                    print("restart recovery seconds", round(end - initial, 3))
                return
            if mode == "allowlist":
                second = dbus.bus.BusConnection(os.environ["DBUS_SESSION_BUS_ADDRESS"])
                other = Player(second, "/org/mpris/MediaPlayer2")
                other.identity = other.title = "Other"
                second.request_name("org.mpris.MediaPlayer2.aaa")
                time.sleep(0.4)
                assert frames.empty()
                obj.status = "Paused"
                obj.PropertiesChanged(player, {"PlaybackStatus": obj.status}, [])
                assert frames.get(timeout=2)[1]["details"] == "Other"
                second.close()
                assert frames.get(timeout=2)[1]["details"] == "Initial"
                return
            if mode == "limit":
                for i in range(4):
                    change(f"Track {i}")
                    assert frames.get(timeout=2)[1]["details"] == f"Track {i}"
                for i in range(3):
                    change(f"Deferred {i}")
                    time.sleep(0.3)
                end, activity = frames.get(timeout=21)
                assert activity["details"] == "Deferred 2"
                assert 19.99 <= end - initial < 21
                print("rate recovery seconds", round(end - initial, 3))
                return
            if mode == "stale-seek":
                obj.Seeked(250_000_000)
                obj.position = 3
                change("New track")
                activity = frames.get(timeout=2)[1]
                assert abs(time.time() - activity["timestamps"]["start"] - 3) < 2
                return
            if mode == "delayed":
                with proxy:
                    return check_delayed(proxy, url)
            if mode == "events":
                return check_events()
            if mode == "lifecycle":
                return check_lifecycle()
            if mode in ("compare", "soak"):
                return workload(proc, mode == "soak")
            if mode == "gaps":
                for gap in (50, 150, 300, 500):
                    change(None)
                    time.sleep(gap / 1000)
                    change(str(gap))
                    assert frames.get(timeout=2)[1]["details"] == str(gap)
                return
            if mode in ("only", "stop"):
                obj.status = "Paused" if mode == "only" else "Stopped"
                obj.PropertiesChanged(player, {"PlaybackStatus": obj.status}, [])
                assert frames.get(timeout=2)[1] is None
                return
            if mode == "empty":
                change(None)
                assert frames.get(timeout=2)[1] is None
                return
            if mode in ("reconnect", "malformed", "error", "timeout"):
                end, activity = frames.get(timeout=7)
                assert activity["details"] == "Initial"
                print("recovery seconds", round(end - initial, 3))
                return
            if mode == "fallback":
                time.sleep(0.4)
                obj.title = "Silent change"
                assert frames.get(timeout=3)[1]["details"] == obj.title
                return
            if mode == "idle":
                stat = Path(f"/proc/{proc.pid}/stat")
                def ticks():
                    return sum(map(int, stat.read_text().split()[13:15]))
                time.sleep(0.5)
                before = ticks()
                time.sleep(12)
                print("CPU seconds over 12s", (ticks()-before)/os.sysconf("SC_CLK_TCK"))
                print("RSS KiB", int(stat.read_text().split()[23])*os.sysconf("SC_PAGE_SIZE")//1024)
                return
            for title in ["தமிழ்", "Español", "日本語", "Track four"]:
                time.sleep(0.5)
                while not detections.empty():
                    detections.get()
                obj.title = title
                start = time.monotonic()
                obj.PropertiesChanged(player, {"Metadata": obj.Get(player, "Metadata")}, [])
                end, activity = frames.get(timeout=13)
                assert activity["details"] == title and activity["assets"]["large_image"] == url
                detected = "poll" if detections.empty() else round((detections.get()-start)*1000, 2)
                print("detect ms", detected, "submit ms", round((end-start)*1000, 2), flush=True)
        finally:
            proc.terminate()
            proc.wait()


if __name__ == "__main__":
    name = dbus.service.BusName("org.mpris.MediaPlayer2.bench", bus)
    obj = Player(bus, "/org/mpris/MediaPlayer2")
    threading.Thread(target=loop.run, daemon=True).start()
    run()
