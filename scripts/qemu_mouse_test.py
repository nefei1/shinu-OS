import argparse
import json
import os
import socket
import time

parser = argparse.ArgumentParser()
parser.add_argument("--qmp", default="build/qmp-mouse.sock")
parser.add_argument("--log", default="build/qemu-mouse.log")
args = parser.parse_args()
QMP_PATH = args.qmp
LOG_PATH = args.log


def log_contains(marker: bytes) -> bool:
    try:
        with open(LOG_PATH, "rb") as stream:
            return marker in stream.read()
    except FileNotFoundError:
        return False


deadline = time.monotonic() + 60
while not os.path.exists(QMP_PATH) or not log_contains(b"SHINU_MOUSE_TEST_READY"):
    if time.monotonic() > deadline:
        raise SystemExit("Shinu did not reach the PS/2 mouse self-test prompt.")
    time.sleep(0.05)

with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
    connection.settimeout(5)
    connection.connect(QMP_PATH)
    stream = connection.makefile("rwb", buffering=0)

    greeting = json.loads(stream.readline())
    if "QMP" not in greeting:
        raise SystemExit("QMP greeting was not received.")

    def command(payload, expected_id):
        stream.write((json.dumps(payload) + "\r\n").encode())
        while True:
            response = json.loads(stream.readline())
            if response.get("id") == expected_id:
                if "error" in response:
                    raise SystemExit(f"QMP command failed: {response['error']}")
                return response

    command({"execute": "qmp_capabilities", "id": "capabilities"}, "capabilities")
    mice_response = command({"execute": "query-mice", "id": "query-mice"}, "query-mice")
    mice = mice_response.get("return", [])
    ps2_mice = [mouse for mouse in mice if "PS/2" in mouse.get("name", "")]
    if not ps2_mice:
        raise SystemExit(f"QEMU did not expose a PS/2 mouse: {mice!r}")

    selected_mouse = next((mouse for mouse in ps2_mice if mouse.get("current")), ps2_mice[0])
    command({
        "execute": "human-monitor-command",
        "arguments": {"command-line": f"mouse_set {selected_mouse['index']}"},
        "id": "select-ps2-mouse",
    }, "select-ps2-mouse")

    # Inject relative pointer events through QMP's input API. The HMP
    # mouse_move command is display-oriented and can target an absolute
    # tablet instead of the selected PS/2 device in headless QEMU.
    for command_id, events in [
        (
            "move-mouse",
            [
                {"type": "rel", "data": {"axis": "x", "value": 45}},
                {"type": "rel", "data": {"axis": "y", "value": 25}},
            ],
        ),
        (
            "press-left",
            [{"type": "btn", "data": {"down": True, "button": "left"}}],
        ),
        (
            "release-left",
            [{"type": "btn", "data": {"down": False, "button": "left"}}],
        ),
    ]:
        command({
            "execute": "input-send-event",
            "arguments": {"events": events},
            "id": command_id,
        }, command_id)
        time.sleep(0.1)

deadline = time.monotonic() + 20
while not (log_contains(b"SHINU_MOUSE_MOTION_READY") and log_contains(b"SHINU_MOUSE_BUTTON_READY")):
    if time.monotonic() > deadline:
        try:
            with open(LOG_PATH, "r", encoding="utf-8", errors="replace") as stream:
                print(stream.read())
        except FileNotFoundError:
            pass
        raise SystemExit("PS/2 mouse IRQ path did not publish movement and button events.")
    time.sleep(0.05)
