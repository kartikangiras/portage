#!/usr/bin/env python3
"""rec.py OUT COLUMNS ROWS COMMAND..: runs COMMAND in a terminal of its own and writes down everything that it shows there, and
when: an asciicast (version 2) that `asciinema play OUT` shows again."""
import codecs, fcntl, json, os, pty, struct, sys, termios, time

out, columns, rows, *command = sys.argv[1:]
began = time.time()
head = {"version": 2, "width": int(columns), "height": int(rows), "timestamp": int(began), "began": round(began, 3),
        "env": {"TERM": "xterm-256color", "SHELL": "/bin/bash"}}
pid, terminal = pty.fork()
if pid == 0:
    os.environ["TERM"] = "xterm-256color"
    os.execvp(command[0], command)
fcntl.ioctl(terminal, termios.TIOCSWINSZ, struct.pack("HHHH", int(rows), int(columns), 0, 0))
text = codecs.getincrementaldecoder("utf-8")("replace")
with open(out, "w") as cast:
    cast.write(json.dumps(head) + "\n")
    while True:
        try:
            shown = os.read(terminal, 65536)
        except OSError:
            break
        if not shown:
            break
        shown = text.decode(shown)
        if shown:
            cast.write(json.dumps([round(time.time() - began, 3), "o", shown]) + "\n")
            cast.flush()
os.waitpid(pid, 0)
