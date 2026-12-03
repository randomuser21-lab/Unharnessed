#!/usr/bin/env python3
"""End-to-end check of the sign-in page opening on Windows, from macOS or
Linux: the real Windows build (`unharnessed --mode acp`) runs under Wine,
starts the Anthropic subscription login and is asked to open its page
(`_unharnessed/providers/login_open`, the panel's "Open the sign-in page").
Wine's rundll32 and url.dll then hand the page to a stand-in browser that
writes down what it was given, so no real browser opens.

usage: scripts/unharnessed-windows-browser-e2e.py <out-dir>

How opening the page can fail, which is what the checks are for:
- rundll32 is given its own path as first argument: it loads itself as the
  DLL and says "Missing entry: url.dll,FileProtocolHandler"; no page opens;
- the address reaches the browser cut or changed (a shell cuts it at `&`,
  quotes stay in it), or it is another address than the login's;
- the page opens before it is asked for, or twice;
- `login_open` waits for the browser instead of answering at once.

Needs wine and a Windows build: UNHARNESSED_WIN_BIN (default
target/x86_64-pc-windows-gnu/debug/unharnessed.exe, made by `cargo zigbuild
--target x86_64-pc-windows-gnu --bin unharnessed`). The Wine prefix, agent
dir and kernel venv live in <out-dir>. Wine before 9 lacks
bcryptprimitives.dll, which Rust's standard library needs: a stand-in
(ProcessPrng over RtlGenRandom) is built with `zig cc` beside the copied
binary. Writes <out-dir>/login-open.out: the command, then every frame sent
(>) and received (<) with the seconds since start, the agent's stderr and
what the browser got. Nothing reaches the network. Exits non-zero when a
check fails.
"""
import json
import os
import queue
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BIN = Path(os.environ.get("UNHARNESSED_WIN_BIN",
                          ROOT / "target/x86_64-pc-windows-gnu/debug/unharnessed.exe"))
OUT = Path(sys.argv[1]).resolve()
OUT.mkdir(parents=True, exist_ok=True)
PREFIX = OUT / "wine-prefix"
BROWSER_LOG = OUT / "browser.log"
FAILED = []

LOGIN = "_unharnessed/providers/login"
LOGIN_OPEN = "_unharnessed/providers/login_open"
LOGIN_CANCEL = "_unharnessed/providers/login_cancel"
LOGIN_UPDATE = "_unharnessed/providers/login_update"

PROCESS_PRNG = r"""
#include <windows.h>
BOOLEAN WINAPI SystemFunction036(PVOID buffer, ULONG length);
__declspec(dllexport) BOOL WINAPI ProcessPrng(PBYTE data, SIZE_T length) {
    while (length > 0) {
        ULONG chunk = length > 0x40000000 ? 0x40000000 : (ULONG)length;
        if (!SystemFunction036(data, chunk)) return FALSE;
        data += chunk;
        length -= chunk;
    }
    return TRUE;
}
"""


def check(name, ok, detail=""):
    print(("PASS  " if ok else "FAIL  ") + name + ("" if ok or not detail else f" ({detail})"))
    if not ok:
        FAILED.append(name)


def wine_env(**extra):
    env = {name: value for name, value in os.environ.items()
           if not name.endswith(("_API_KEY", "_TOKEN")) and not name.startswith("UNHARNESSED_")}
    return dict(env, WINEPREFIX=str(PREFIX), WINEDEBUG="err+all,fixme-all", DO_NOT_TRACK="1", **extra)


def windows_path(path):
    return "Z:" + str(path).replace("/", "\\")


def prepare():
    """The Wine prefix, its stand-in browser, and the binary to run."""
    if not (PREFIX / "system.reg").exists():
        subprocess.run(["wineboot", "-i"], env=wine_env(), check=True, capture_output=True)
    browser = OUT / "stand-in-browser.sh"
    browser.write_text(f'#!/bin/sh\nprintf "%s\\n" "$@" >> "{BROWSER_LOG}"\n')
    browser.chmod(0o755)
    # winebrowser, which url.dll's handler reaches, runs this list's first
    # program it finds.
    subprocess.run(["wine", "reg", "add", r"HKCU\Software\Wine\WineBrowser", "/v", "Browsers",
                    "/t", "REG_SZ", "/d", str(browser), "/f"],
                   env=wine_env(), check=True, capture_output=True)
    bin_dir = OUT / "bin"
    bin_dir.mkdir(exist_ok=True)
    exe = bin_dir / "unharnessed.exe"
    shutil.copy(BIN, exe)
    if not (PREFIX / "drive_c/windows/system32/bcryptprimitives.dll").exists():
        source = bin_dir / "bcryptprimitives.c"
        source.write_text(PROCESS_PRNG)
        subprocess.run(["zig", "cc", "-target", "x86_64-windows-gnu", "-shared", "-o",
                        str(bin_dir / "bcryptprimitives.dll"), str(source), "-ladvapi32"],
                       check=True, capture_output=True)
    return exe


class Agent:
    """One `unharnessed.exe --mode acp` under Wine, in a throwaway agent dir."""

    def __init__(self, exe):
        agent_dir = OUT / "agent"
        agent_dir.mkdir(exist_ok=True)
        extra = {"UNHARNESSED_CODING_AGENT_DIR": windows_path(agent_dir),
                 "UNHARNESSED_KERNEL_VENV": windows_path(OUT / "kernel-venv")}
        self.out = open(OUT / "login-open.out", "w")
        command = " ".join(f"{key}={value}" for key, value in extra.items())
        self.out.write(f"$ WINEPREFIX={PREFIX} {command} wine {exe} --mode acp\n")
        self.stderr_path = OUT / "stderr.log"
        self.child = subprocess.Popen(
            ["wine", str(exe), "--mode", "acp"], cwd=OUT, text=True, env=wine_env(**extra),
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(self.stderr_path, "w"))
        self.start = time.time()
        self.inbox = queue.Queue()
        self.next_id = 0
        threading.Thread(target=self._read, daemon=True).start()

    def _log(self, arrow, frame):
        self.out.write(f"{time.time() - self.start:6.2f} {arrow} {json.dumps(frame)}\n")
        self.out.flush()

    def _read(self):
        for line in self.child.stdout:
            if line.strip():
                frame = json.loads(line)
                self._log("<", frame)
                self.inbox.put(frame)
        self.inbox.put(None)

    def send(self, method, params, notify=False):
        frame = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notify:
            self.next_id += 1
            frame["id"] = self.next_id
        self._log(">", frame)
        self.child.stdin.write(json.dumps(frame) + "\n")
        self.child.stdin.flush()
        return frame.get("id")

    def until(self, matches, timeout):
        deadline = time.time() + timeout
        while True:
            frame = self.inbox.get(timeout=max(0.05, deadline - time.time()))
            if frame is None:
                raise EOFError("the agent closed stdout")
            if matches(frame):
                return frame

    def request(self, method, params, timeout=120):
        request_id = self.send(method, params)
        return self.until(lambda frame: frame.get("id") == request_id and "method" not in frame, timeout)

    def close(self):
        self.child.stdin.close()
        try:
            code = self.child.wait(20)
        except subprocess.TimeoutExpired:
            self.child.kill()
            code = "still running"
        self.out.write(f"$ exit {code}\n--- stderr\n{self.stderr_path.read_text()}")
        browser = BROWSER_LOG.read_text() if BROWSER_LOG.exists() else ""
        self.out.write(f"--- the browser got\n{browser}")
        self.out.close()


def browser_got():
    return BROWSER_LOG.read_text().splitlines() if BROWSER_LOG.exists() else []


def main():
    exe = prepare()
    BROWSER_LOG.unlink(missing_ok=True)
    agent = Agent(exe)
    try:
        agent.request("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
        agent.send(LOGIN, {"providerId": "anthropic"})
        update = agent.until(lambda frame: frame.get("method") == LOGIN_UPDATE
                             and frame["params"]["update"]["kind"] == "url", 120)
        url = update["params"]["update"]["url"]
        check("the login's address has several parameters", url.count("&") >= 3, url)
        time.sleep(3)
        check("nothing opens before the page is asked for", browser_got() == [], browser_got())

        asked = time.time()
        answer = agent.request(LOGIN_OPEN, {}, timeout=30)
        took = time.time() - asked
        check("login_open answers", answer.get("result") == {}, answer)
        check("login_open answers without waiting for the browser", took < 10, f"{took:.1f}s")

        deadline = time.time() + 30
        while not browser_got() and time.time() < deadline:
            time.sleep(0.5)
        time.sleep(2)
        check("the browser gets the login's address, whole, once", browser_got() == [url],
              browser_got())
        agent.send(LOGIN_CANCEL, {}, notify=True)
    finally:
        agent.close()
    stderr = agent.stderr_path.read_text()
    check("rundll32 finds url.dll's handler",
          "entry point" not in stderr and "FileProtocolHandler" not in stderr,
          [line for line in stderr.splitlines() if "rundll32" in line])
    print(f"{len(FAILED)} failed" if FAILED else "all passed")
    sys.exit(1 if FAILED else 0)


if __name__ == "__main__":
    main()
