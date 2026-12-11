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


deadline = time.monotonic() + 25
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
    command({
        "execute": "input-send-event",
        "arguments": {
            "events": [
                {"type": "rel", "data": {"axis": "x", "value": 45}},
                {"type": "rel", "data": {"axis": "y", "value": -25}},
                {"type": "btn", "data": {"button": "left", "down": True}},
                {"type": "btn", "data": {"button": "left", "down": False}},
            ]
        },
        "id": "send-mouse",
    }, "send-mouse")

deadline = time.monotonic() + 8
while not (log_contains(b"SHINU_MOUSE_MOTION_READY") and log_contains(b"SHINU_MOUSE_BUTTON_READY")):
    if time.monotonic() > deadline:
        raise SystemExit("PS/2 mouse IRQ path did not publish movement and button events.")
    time.sleep(0.05)
