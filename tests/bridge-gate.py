#!/usr/bin/env python3
"""Pause a real bridge after its Hello to exercise destruction during attach."""
import os
from pathlib import Path
import subprocess
import sys
import time


gate = Path.home() / "hold-bridge-hello"
bridge = str(Path(__file__).with_name("x11-bridge-agent.real"))
if "--window" not in sys.argv or not gate.exists():
    os.execv(bridge, [bridge, *sys.argv[1:]])

with subprocess.Popen([bridge, *sys.argv[1:]], stdout=subprocess.PIPE) as agent:
    try:
        hello = agent.stdout.read(36)
        if len(hello) != 36:
            sys.exit("fixture bridge did not send Hello")
        gate.with_suffix(".ready").touch()
        deadline = time.monotonic() + 4
        while gate.exists() and time.monotonic() < deadline:
            time.sleep(0.02)
        sys.stdout.buffer.write(hello)
        sys.stdout.buffer.flush()
    finally:
        agent.terminate()
