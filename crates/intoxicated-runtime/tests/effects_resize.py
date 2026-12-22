"""Run with python3 effects_resize.py /path/to/devctl.sock in a windowed
game with SSR or RT reflections active. Fullscreen must change the size.
"""
import time

from locked_resize import command


def applied():
    return int(command("ssr stats")["applied"])


def wait_until(check, failure):
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline:
        if check():
            return
        time.sleep(0.05)
    raise RuntimeError(failure)


def check_rendering():
    start = applied()
    wait_until(lambda: applied() >= start + 10, "effects did not resume after resize")


def main():
    if command("effects")["effects"] != "configured" or command("ssr get")["on"] != "1":
        raise RuntimeError("start with reflections enabled")
    check_rendering()
    try:
        for mode in ("fullscreen", "windowed"):
            old = command("info")["extent"]
            command("effects off")
            command(mode)
            wait_until(lambda: command("info")["extent"] != old, "window size unchanged")
            frames = int(command("info")["presents"])
            wait_until(lambda: int(command("info")["presents"]) >= frames + 30, "no frames at new size")
            command("effects on")
            check_rendering()
            print(mode, command("info")["extent"], "effects resumed")
    finally:
        command("effects on")
        command("windowed")


if __name__ == "__main__":
    main()
