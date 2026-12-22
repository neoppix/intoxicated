"""Run with python3 locked_resize.py /path/to/devctl.sock in a focused,
windowed test client. Leave the mouse still. Requires a window manager
where fullscreen changes the client size. Ends in windowed mode.
"""
import socket
import sys
import time


def command(request):
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(3)
        client.connect(sys.argv[1])
        client.sendall((request + "\n").encode())
        reply = client.makefile().readline().split()
    if not reply or reply[0] != "ok":
        raise RuntimeError(f"{request} failed")
    # Effect stats list per-effect counters first and chain totals last.
    return dict(word.split("=", 1) for word in reversed(reply) if "=" in word)


def wait_for_lock(old_size):
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline:
        size = command("info")["extent"]
        lock = command("pointerlock")
        centre = ",".join(str(int(v) // 2) for v in size.split("x"))
        if size != old_size and lock["confirmed"] == "true" and lock["anchor"] == centre:
            return size
        time.sleep(0.005)
    raise RuntimeError("no locked pointer at the new centre")


def main():
    if command("pointerlock")["focused"] != "true":
        raise RuntimeError("test client must have focus")
    command("fakeenginelock true")
    try:
        size = wait_for_lock(None)
        before = command("pointerlock")
        for mode in ["fullscreen", "windowed"] * 10:
            command(mode)
            size = wait_for_lock(size)
            time.sleep(0.16)
        after = command("pointerlock")
        if after["raw_events"] != before["raw_events"]:
            raise RuntimeError("mouse moved during test")
        moves = int(after["locked_deliveries"]) - int(before["locked_deliveries"])
        if moves:
            raise RuntimeError(f"{moves} unexpected camera movements")
        print("20 locked resizes without camera movement")
    finally:
        command("fakeenginelock clear")
        command("windowed")


if __name__ == "__main__":
    main()
