"""Exercise the README shell assignment in a real terminal. Print only the test hash."""
import errno
import os
import pty
import re
import select
import signal
import subprocess
import sys
import termios
import time


def prompt(binary: str, answers: list[bytes], expected: bytes) -> bytes:
    pid, fd = pty.fork()
    if pid == 0:
        os.execl("/bin/bash", "bash", "-c",
                 'hash="$("$1" hash-password)" && printf "RESULT=%s\\n" "$hash"', "qa", binary)

    deadline = time.monotonic() + 15
    output = b""
    sent = 0
    try:
        while time.monotonic() < deadline:
            # A prompt can be flushed just before the terminal switches off echo.
            if sent < len(answers) and output.count(b"password: ") > sent and not termios.tcgetattr(fd)[3] & termios.ECHO:
                os.write(fd, answers[sent] + b"\n")
                sent += 1
            if not select.select([fd], [], [], 0.05)[0]:
                continue
            try:
                chunk = os.read(fd, 4096)
            except OSError as exc:
                if exc.errno != errno.EIO:
                    raise
                break
            if not chunk:
                break
            output += chunk
        else:
            raise TimeoutError("hash-password did not finish after Enter with echo disabled")
    except BaseException:
        try:
            os.killpg(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        raise
    finally:
        os.close(fd)
        _, status = os.waitpid(pid, 0)
    assert sent == len(answers) and expected in output, "unexpected password prompt or result"
    assert all(not answer or answer not in output for answer in answers), "password echoed"
    assert (status == 0) == (expected == b"RESULT="), "incorrect hash-password exit status"
    return output


if __name__ == "__main__":
    binary = sys.argv[1]
    password = b"synthetic-onboarding"
    prompt(binary, [b""], b"password cannot be empty")
    prompt(binary, [password, b"wrong-answer"], b"passwords do not match")
    result = prompt(binary, [password, password], b"RESULT=")
    hashed = result.split(b"RESULT=", 1)[1].strip()
    piped = subprocess.check_output([binary, "hash-password"], input=password, timeout=15)
    for value in (hashed, piped.strip()):
        assert re.fullmatch(rb"pbkdf2_sha256\$\d+\$[^$\s]+\$[^$\s]+", value)
    print(hashed.decode())
