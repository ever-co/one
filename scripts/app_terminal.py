"""Exercise interactive App commands on a disposable POSIX terminal."""
import os
import pty
import select
import subprocess
import time


def deploy(command, app, env, replies, expected, timeout=50):
    return interact(command + ["deploy"], app, env, replies, expected, timeout)


def interact(command, app, env, replies, expected, timeout=50):
    master, terminal = pty.openpty()
    try:
        # Keep the slave open while collecting the output. Do not copy raw
        # terminal or platform text into test logs, even on failure.
        with subprocess.Popen(command, cwd=app, env=env, stdin=terminal,
                              stdout=terminal, stderr=terminal) as child:
            try:
                output = bytearray()
                deadline = time.monotonic() + timeout
                answers = iter(replies)
                question = next(answers, None)
                cursor = 0
                while time.monotonic() < deadline:
                    if select.select([master], [], [], 0.1)[0]:
                        output.extend(os.read(master, 8192))
                        assert len(output) <= 64 * 1024
                        if question and question[0].encode() in output[cursor:]:
                            cursor = len(output)
                            os.write(master, (question[1] + "\n").encode())
                            question = next(answers, None)
                    elif child.poll() is not None:
                        break
                assert child.poll() == expected, (child.poll(), expected, len(output))
                assert question is None
                text = output.decode()
                if "ONE_API_KEY" in env:
                    assert env["ONE_API_KEY"] not in text
                return text
            finally:
                if child.poll() is None:
                    child.kill()
    finally:
        os.close(terminal)
        os.close(master)
