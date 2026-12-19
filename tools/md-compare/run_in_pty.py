"""Run a command in a pseudo terminal of a given size and print its raw output.

usage: run_in_pty.py COLS ROWS CELL_W CELL_H CMD...   (cell size in pixels)
"""

import fcntl
import os
import pty
import struct
import sys
import termios

cols, rows, cw, ch = map(int, sys.argv[1:5])
pid, fd = pty.fork()
if pid == 0:
    # wait for the parent to set the window size
    sys.stdin.readline()
    os.execvp(sys.argv[5], sys.argv[5:])
fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, cols * cw, rows * ch))
attrs = termios.tcgetattr(fd)
attrs[1] &= ~termios.OPOST
attrs[3] &= ~termios.ECHO
termios.tcsetattr(fd, termios.TCSANOW, attrs)
os.write(fd, b"\n")
while True:
    try:
        data = os.read(fd, 65536)
    except OSError:
        break
    if not data:
        break
    sys.stdout.buffer.write(data)
_, status = os.waitpid(pid, 0)
sys.exit(os.waitstatus_to_exitcode(status))
