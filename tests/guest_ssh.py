"""Disposable two-user SSH/X11 end-to-end checks. Run in the fixture image."""
import concurrent.futures
import json
import selectors
import shlex
import struct
import subprocess
import time
from contextlib import contextmanager
from pathlib import Path


def ssh(user, command):
    return [
        "ssh", "-T", "-p", "2222", "-i", "/tmp/client",
        "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes",
        "-o", "UserKnownHostsFile=/tmp/known_hosts",
        "-o", "StrictHostKeyChecking=yes", f"{user}@127.0.0.1",
        shlex.join(command),
    ]


@contextmanager
def relay(user="launchpad", display=99, version="v1"):
    with subprocess.Popen(
        ssh(user, [
            "env", f"DISPLAY=:{display}", f"XAUTHORITY=/home/{user}/.Xauthority",
            "LAUNCHPAD_IDLE_SECONDS=2", f"/home/{user}/bin/launchpad-server-{version}",
            "connect",
        ]),
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0,
    ) as process:
        try:
            yield process
        finally:
            process.stdin.close()
            try:
                assert process.wait(timeout=6) == 0
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
                raise


def read_bytes(stream, count, timeout=5):
    deadline = time.monotonic() + timeout
    data = bytearray()
    with selectors.DefaultSelector() as selector:
        selector.register(stream, selectors.EVENT_READ)
        while len(data) < count:
            assert selector.select(max(0, deadline - time.monotonic())), "SSH read timed out"
            chunk = stream.read(count - len(data))
            assert chunk, "Unexpected SSH EOF"
            data.extend(chunk)
    return bytes(data)


def request(process, op, **fields):
    process.stdin.write(json.dumps({"op": op, **fields}).encode() + b"\n")
    line = bytearray()
    while not line.endswith(b"\n"):
        line.extend(read_bytes(process.stdout, 1, timeout=27))
    return json.loads(line)


def success(process, op, **fields):
    result = request(process, op, **fields)
    assert "ok" in result, result
    return result["ok"]


def snapshot(process):
    return success(process, "snapshot")["windows"]


def same_user_generation():
    with relay() as process:
        return success(process, "hello", version=1)["generation"]


def main():
    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as workers:
        generations = list(workers.map(lambda _: same_user_generation(), range(4)))
    assert len(set(generations)) == 1, generations

    with relay() as process:
        assert request(process, "snapshot")["error"]["code"] == "handshake_required"
        assert request(process, "hello", version=999)["error"]["code"] == "incompatible_version"
        hello = success(process, "hello", version=1)
        assert hello["generation"] == generations[0]
        assert {"launch", "snapshot", "resolve_attach", "input", "close"} <= set(hello["capabilities"])
        assert "fixture.desktop" in {app["id"] for app in success(process, "list_apps")["apps"]}
        assert request(process, "launch", app="absent.desktop")["error"]["code"] == "unknown_app"
        handle = success(process, "launch", app="fixture.desktop")["handle"]
        windows = snapshot(process)
        assert [window["title"] for window in windows if window["handle"] == handle] == ["Launchpad-Fixture"]
        target = success(process, "resolve_attach", handle=handle, input=True)
        assert target["transport"] == "x11-bridge-stdio"
        assert target["argv"][1:] == ["stream", handle, "--input"]
        with subprocess.Popen(ssh("launchpad", target["argv"]), stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0) as stream:
            check_stream(stream)
            deadline = time.monotonic() + 4
            while True:
                key = subprocess.run(
                    ssh("launchpad", ["cat", "/home/launchpad/received-key"]),
                    stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, check=False,
                ).stdout
                if key == b"a":
                    break
                assert time.monotonic() < deadline, "Bridge key did not reach the fixture"
            stream.stdin.close()
            stream.stdin = None
            stream.communicate(timeout=5)
            assert stream.returncode == 0

        with relay("guesttwo", 98) as other:
            assert success(other, "hello", version=1)["generation"] != hello["generation"]
            assert snapshot(other) == []
            assert request(other, "resolve_attach", handle=handle)["error"]["code"] == "stale_handle"

        with relay() as reconnect:
            assert success(reconnect, "hello", version=1)["generation"] == hello["generation"]
            assert [w["handle"] for w in snapshot(reconnect)].count(handle) == 1

        # The fixture's only listening TCP port belongs to its existing SSH server.
        listeners = {
            int(fields[1].split(":")[1], 16)
            for protocol in ("tcp", "tcp6")
            for line in Path(f"/proc/net/{protocol}").read_text().splitlines()[1:]
            if (fields := line.split())[3] == "0A"
        }
        assert listeners == {2222}, listeners

    assert subprocess.run(
        ssh("guesttwo", ["test", "-r", "/home/launchpad/.local/state/launchpad-server/control.sock"]),
        check=False,
    ).returncode == 1
    socket = "/home/launchpad/.local/state/launchpad-server/control.sock"
    subprocess.run(ssh("launchpad", ["test", "-S", socket]), check=True)
    time.sleep(2.5)
    subprocess.run(ssh("launchpad", ["test", "!", "-S", socket]), check=True)

    with relay(version="v2") as upgraded:
        assert success(upgraded, "hello", version=1)["generation"] != hello["generation"]
        assert request(upgraded, "resolve_attach", handle=handle)["error"]["code"] == "stale_handle"
        surviving = [w for w in snapshot(upgraded) if w["title"] == "Launchpad-Fixture"]
        assert len(surviving) == 1, surviving
        current = surviving[0]["handle"]
        target = success(upgraded, "resolve_attach", handle=current)
        assert target["argv"][0].endswith("-v2")
        check_attach_invalidation(upgraded, current, target["argv"])
        assert request(upgraded, "close", handle=current)["error"]["code"] == "stale_handle"

    print("SSH reconnect, real bridge stream, user isolation, idle exit and close passed")


def check_attach_invalidation(control, handle, argv):
    gate = Path("/home/launchpad/hold-bridge-hello")
    gate.touch()
    with subprocess.Popen(
        ssh("launchpad", argv),
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    ) as pending:
        try:
            deadline = time.monotonic() + 3
            while not gate.with_suffix(".ready").exists():
                assert time.monotonic() < deadline, "bridge did not reach the handshake gate"
                time.sleep(0.02)
            assert success(control, "close", handle=handle) == {"accepted": True}
            while any(w["handle"] == handle for w in snapshot(control)):
                assert time.monotonic() < deadline, "X11 window ignored close"
                time.sleep(0.02)
            gate.unlink()
            out, err = pending.communicate(timeout=5)
            assert pending.returncode == 1 and out == b"" and b"stale_handle" in err, (out, err)
        finally:
            gate.unlink(missing_ok=True)
            if pending.poll() is None:
                pending.kill()


def check_stream(process):
    # The pinned bridge's binary handshake is independent from control JSON.
    header_format = "<4sHHIIQQ"

    def packet():
        magic, version, kind, size, reserved, generation, window = struct.unpack(
            header_format, read_bytes(process.stdout, 32),
        )
        assert (magic, version, reserved) == (b"SEAM", 1, 0)
        assert size <= 32 * 1024 * 1024
        return kind, generation, window, read_bytes(process.stdout, size)

    def send(kind, generation, window, payload):
        process.stdin.write(
            struct.pack(header_format, b"SEAM", 1, kind, len(payload), 0, generation, window)
            + payload,
        )

    kind, generation, window, payload = packet()
    assert (kind, window) == (1, 0)
    assert struct.unpack("<I", payload)[0] & 3 == 3
    send(1, generation, 0, struct.pack("<I", 3))
    kind, _, window, metadata = packet()
    assert kind == 2 and metadata[8:] == b"Launchpad-Fixture"
    kind, _, _, frame = packet()
    assert kind == 4 and len(frame) > 8
    send(5, generation, window, b"\x02\x01" + struct.pack("<I", ord("a")))
    send(5, generation, window, b"\x03")


if __name__ == "__main__":
    main()
