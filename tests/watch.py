#!/usr/bin/env python3
"""Shows a virtax machine that lives on several servers while it works, and lets you grow it, and kill its servers.

  sudo ./watch.py
  sudo ./watch.py --servers 3 --machine 1200 --most 2736 --fill 2500

Each square is a part of the machine's memory, in the colour of the server that it lies on. The machine starts on server 1
alone. Its program fills all the memory that it finds, checks every byte of it again and again, writes files and answers
over the network, and is never started again. servers.py says what a server is here.
"""

import argparse
import os
import select
import shutil
import sys
import termios
import time
import tty

from servers import Machine, numbers, ready, tell

COLOURS = {"1": (59, 130, 246), "2": (249, 115, 22), "3": (168, 85, 247), "4": (20, 184, 166), "d": (148, 163, 184)}
FAINT, STRONG, PLAIN = "\x1b[2m", "\x1b[1m", "\x1b[0m"
WIDE = 48


def colour(which, text):
    red, green, blue = COLOURS.get(which, (110, 110, 110))
    return f"\x1b[38;2;{red};{green};{blue}m{text}{PLAIN}"


class View:
    """What is on the screen: the machine as its monitor and its program last told of it, and what was done to it."""

    def __init__(self, machine, asked):
        self.machine, self.asked = machine, asked
        self.began, self.told = time.time(), []
        # What was done to each server, whether it lends as far as the machine knows, and the one that the keys are for.
        self.lost, self.lends = {}, {}
        self.chosen = 2
        self.at = self.has = self.asks = None
        self.before = (0.0, 0, 0)
        self.rates = (0.0, 0.0)

    def tell(self, what):
        passed = int(time.time() - self.began)
        self.told = [*self.told[-3:], f"{passed // 60:02}:{passed % 60:02}  {what}"]

    def hear(self):
        """Reads what is new. Tells of a server that is gone or back for the machine, once it says so."""
        at = self.machine.said()
        heard = [line for line in self.machine.lines("machine.txt") if line.startswith("check:")]
        self.has = numbers(heard[-1]) if heard else {}
        self.asks = numbers(self.machine.last("ask.txt") or "")
        if not at:
            return
        for one in at["lent"]:
            number, there = one["server"], one["there"]
            if there and self.lends.get(number) is None:
                self.tell(f"server {number} lends to it")
            elif there and not self.lends[number]:
                self.tell(f"server {number} lends to it again, and gets back what the disk has")
            elif self.lends.get(number) and not there:
                self.tell(f"it goes on without server {number}: {at['disk_mib']} MiB of it are on server 1's disk")
            if there or number in self.lends:
                self.lends[number] = there
        if at["s"] - self.before[0] >= 1:
            took = at["s"] - self.before[0]
            self.rates = ((at["crossings"] - self.before[1]) / took, (at["brought"] + at["given"] - self.before[2]) / took)
            self.before = (at["s"], at["crossings"], at["brought"] + at["given"])
        self.at = at

    def draw(self):
        passed, at, has, asks = int(time.time() - self.began), self.at, self.has or {}, self.asks or {}
        lines = [f"{STRONG}  Portage{PLAIN}   one virtax machine on several servers{passed // 60:>46}:{passed % 60:02}", ""]
        if not at:
            return [*lines, "  the machine starts"]
        size, most = at["machine_mib"], at["most_mib"]
        cells = at["map"]
        for row in range(0, len(cells), WIDE):
            squares = " ".join(colour(one, "■") if one != "." else f"{FAINT}·{PLAIN}" for one in cells[row : row + WIDE])
            lines.append(f"  {squares}")
        grown = f", and may grow to {most}" if most > size else ""
        lines += ["", f"  {STRONG}{size} MiB{PLAIN} of memory{grown}. Each server has {self.asked.server} MiB for it.", ""]
        lines.append(self.server("1", "its home", at["home_mib"], at["of_the_time_home"], True))
        away = 1 - at["of_the_time_home"]
        lent = {one["server"]: one for one in at["lent"]}
        for number in range(2, len(self.machine.lent) + 2):
            one = lent.get(number, {"mib": 0, "there": False})
            state = self.lost.get(number) or ("lends" if one["there"] else "not needed yet" if size == self.machine.size
                                              and most > size else "gone")
            lines.append(self.server(str(number), state, one["mib"], away if one["there"] else 0, one["there"]))
        lines.append(self.server("d", "of server 1", at["disk_mib"], None, True))
        lines += ["", f"  {at['crossings']:>7} crossings, {self.rates[0]:.0f} a second        "
                      f"{self.rates[1]:>7.0f} pages a second go to where they are needed"]
        lines.append(f"  {has.get('checked', 0):>7} MiB checked, {STRONG}{has.get('wrong bytes', 0)} bytes wrong{PLAIN}"
                     f"        {asks.get('answers', 0):>5} answers over the network, "
                     f"{STRONG}{asks.get('broken connections', 0)} connections broken{PLAIN}")
        lines += ["", *(f"  {FAINT}{line}{PLAIN}" for line in self.told), *[""] * (4 - len(self.told)), "", self.keys()]
        return lines

    def server(self, which, state, mib, share, there):
        name = "disk    " if which == "d" else f"server {which}"
        full = "" if share is None else f"processors {'▰' * round(share * 20):▱<20} {share * 100:3.0f} %"
        mark = colour(which, "■") if there else f"{FAINT}■{PLAIN}"
        return f"  {mark} {STRONG}{name}{PLAIN}  {state:<16}{mib:>6} MiB   {full}"

    def keys(self):
        words = {"g": f"grow to {self.asked.most} MiB", "k": f"kill server {self.chosen}", "f": "freeze it",
                 "c": "cut it off", "b": "bring it back", "q": "end"}
        if self.asked.servers > 2:
            words = {f"2-{self.asked.servers}": "server", **words}
        return "  " + "  ".join(f"\x1b[7m{key}{PLAIN} {does}" for key, does in words.items())


def press(view, key):
    """Does what the key stands for; False to end, as where no more keys come."""
    machine, asked = view.machine, view.asked
    number = view.chosen
    if not key:
        return False
    if key.isdigit() and 2 <= int(key) <= asked.servers:
        view.chosen = int(key)
    elif key == "g" and view.at and view.at["machine_mib"] < asked.most:
        view.tell(f"asked to grow to {asked.most} MiB")
        view.draw()
        view.tell(machine.grow(asked.most))
    elif key in "kfc" and number not in view.lost:
        how = {"k": "killed", "f": "frozen", "c": "cut off"}[key]
        machine.lose(number, how)
        view.lost[number] = how
        view.tell(f"server {number} is {how}")
    elif key == "b" and number in view.lost:
        machine.bring_back(number, view.lost.pop(number))
        view.tell(f"server {number} is there again")
    return key not in ("q", "\x03", "\x04")


def main():
    asks = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    asks.add_argument("--machine", type=int, default=800, help="the memory that the machine starts with, in MiB")
    asks.add_argument("--most", type=int, default=1568, help="what it grows to")
    asks.add_argument("--fill", type=int, default=1350, help="how much of it is filled and checked")
    asks.add_argument("--server", type=int, default=1200, help="the memory that each server has for the machine")
    asks.add_argument("--home", type=int, default=850, help="how much of the machine each server holds at most")
    asks.add_argument("--servers", type=int, default=2, help="how many servers it may live on")
    asks.add_argument("--cpus", type=int, default=2, help="the machine's processors")
    asked = asks.parse_args()
    ready()
    if not sys.stdin.isatty() or not sys.stdout.isatty():
        sys.exit("this draws on a terminal, and listens to its keys")
    if shutil.get_terminal_size().columns < 2 * WIDE + 4:
        sys.exit(f"this needs a window that is {2 * WIDE + 4} columns wide")

    lent = [asked.home] * (asked.servers - 1)
    machine = Machine(asked.machine, asked.server, asked.home, lent, asked.cpus, most=asked.most)
    view, before = View(machine, asked), termios.tcgetattr(sys.stdin)
    try:
        machine.start(asked.fill, 10**6, VIRTAX_PORTAGE_MAP=str(12 * WIDE))
        tty.setcbreak(sys.stdin)
        sys.stdout.write("\x1b[?1049h\x1b[?25l")
        goes_on = asking = True
        while goes_on and machine.runs.poll() is None:
            if asking and any(line.startswith("check:") for line in machine.lines("machine.txt")):
                machine.ask(10**6)
                asking = False
            view.hear()
            sys.stdout.write("\x1b[H" + "".join(f"{line}\x1b[K\n" for line in view.draw()) + "\x1b[J")
            sys.stdout.flush()
            if select.select([sys.stdin], [], [], 0.2)[0]:
                goes_on = press(view, os.read(sys.stdin.fileno(), 1).decode(errors="replace"))
    finally:
        sys.stdout.write("\x1b[?25h\x1b[?1049l")
        termios.tcsetattr(sys.stdin, termios.TCSADRAIN, before)
        well = ends(machine)
        machine.end()
    sys.exit(0 if well else 1)


def ends(machine):
    """Has the machine come to its end, and prints what was checked; whether nothing was wrong."""
    if machine.runs.poll() is None and hasattr(machine, "asks"):
        print("the machine comes to its end, and all of its memory is read once more")
        machine.finish()
    results = machine.results()
    if results is None:
        print(f"the machine did not come to its end: see {machine.logs}")
        return False
    return tell(machine, *results)


if __name__ == "__main__":
    main()
