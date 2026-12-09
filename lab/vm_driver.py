#!/usr/bin/env python3
"""Helper to automate serial sessions in QEMU/KVM."""
import os
import pty
import re
import select
import subprocess
import sys
import time


class QemuSession:
    def __init__(self, args, log_path=None):
        self.master_fd, self.slave_fd = pty.openpty()
        self.log_f = open(log_path, "wb") if log_path else None
        self.proc = subprocess.Popen(
            args,
            stdin=self.slave_fd,
            stdout=self.slave_fd,
            stderr=self.slave_fd,
            close_fds=True,
        )
        os.close(self.slave_fd)
        self.buf = b""
        self.prompt_pattern = r"#\s*$"

    def set_unique_prompt(self, marker="__RASA_PROMPT__"):
        self.sendline(f"export PS1='{marker}# '")
        pat = rf"{re.escape(marker)}#\s*$"
        self.read_until(pat, timeout=10)
        self.prompt_pattern = pat

    def read_until(self, pattern, timeout=60):
        regex = re.compile(pattern.encode() if isinstance(pattern, str) else pattern)
        deadline = time.time() + timeout
        while time.time() < deadline:
            m = regex.search(self.buf)
            if m:
                idx = m.end()
                out = self.buf[:idx]
                self.buf = self.buf[idx:]
                return out.decode(errors="replace")
            r, _, _ = select.select([self.master_fd], [], [], max(0.05, min(0.5, deadline - time.time())))
            if r:
                try:
                    data = os.read(self.master_fd, 4096)
                except OSError:
                    break
                if not data:
                    break
                if self.log_f:
                    self.log_f.write(data)
                    self.log_f.flush()
                self.buf += data
            elif self.proc.poll() is not None:
                break
        tail = self.buf.decode(errors="replace")[-1500:]
        raise TimeoutError(f"Timeout ({timeout}s) waiting for {pattern!r}. Last output:\n{tail}")

    def send(self, text):
        os.write(self.master_fd, text.encode() if isinstance(text, str) else text)

    def sendline(self, line=""):
        self.send(line + "\n")

    def run_cmd(self, cmd, prompt=None, timeout=120):
        marker = f"__RASA_RC_{int(time.time()*1000)%100000}__"
        self.sendline(f"{cmd}; echo {marker}:$?")
        out = self.read_until(rf"{marker}:(\d+)", timeout=timeout)
        self.read_until(prompt or self.prompt_pattern, timeout=10)
        m = re.search(rf"{marker}:(\d+)", out)
        rc = int(m.group(1)) if m else -1
        # Strip echoed command and marker
        return rc, out

    def wait_exit(self, timeout=30):
        rc = self.proc.wait(timeout=timeout)
        self.close()
        return rc

    def close(self):
        try:
            os.close(self.master_fd)
        except OSError:
            pass
        if self.log_f:
            self.log_f.close()
            self.log_f = None
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
