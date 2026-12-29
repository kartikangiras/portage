#!/usr/bin/env python3
"""Loses a server that a virtax machine lives on, again and again, at random moments, and checks that the machine goes on.

  sudo ./lose.py
  sudo ./lose.py --times 1000 --at-once 4

Each time the server is one of these: its lending program killed, its programs frozen, its cable pulled, or switched off,
which is a pulled cable and a killed program at once. It is back some seconds later, and may be lost again before it has all
that it had. The machine works on its memory, its disk and its network all the while, and checks every byte. servers.py says
what a server is here.
"""

import argparse
import random
import re
import subprocess
import sys
import time

from servers import Machine, now, numbers, ready, tell

KINDS = ("killed", "frozen", "cut off", "switched off")


def loses(machine, number, kind, away):
    """Loses the server for `away` seconds; when that was."""
    server, lends = machine.servers[number - 1], machine.lends[number]
    at = now()
    if kind == "frozen":
        server.freeze(True)
    if kind in ("cut off", "switched off"):
        machine.cable(number, False)
    if kind in ("killed", "switched off"):
        lends.kill()
        lends.wait()
    time.sleep(away)
    if kind == "frozen":
        server.freeze(False)
    if kind in ("cut off", "switched off"):
        machine.cable(number, True)
    if kind in ("killed", "switched off"):
        machine.lend(number)
    return at


def lends_again(machine, number, patience=60):
    """Waits until the server lends to the machine again; whether it does."""
    until = time.time() + patience
    while time.time() < until and machine.runs.poll() is None:
        said = machine.said()
        if said and any(one["server"] == number and one["there"] for one in said["lent"]):
            return True
        time.sleep(0.05)
    return False


def lose(asked):
    """Loses servers `times` times. Says whether the machine was none the worse for it."""
    machine = Machine(asked.machine, asked.server, asked.home, [asked.home] * (asked.servers - 1), asked.cpus, asked.part)
    lot, lost = random.Random(asked.seed), []
    try:
        machine.start(asked.fill, 10**6)
        began = said = time.time()
        while not (heard := [line for line in machine.lines("machine.txt") if line.startswith("check:")]):
            if machine.runs.poll() is not None or time.time() - began > 120:
                print(f"the machine does not start: see {machine.logs}")
                return False
            time.sleep(0.2)
        machine.ask(10**6)
        while len(lost) < asked.times:
            number = lot.randrange(2, asked.servers + 1)
            if not lends_again(machine, number):
                print(f"server {number} does not lend again, or the machine is gone: see {machine.logs}")
                return False
            time.sleep(lot.random() * asked.between)
            kind = lot.choice(KINDS)
            lost.append((loses(machine, number, kind, lot.random() * 4), number, kind))
            if time.time() - said >= 10:
                said = time.time()
                has = numbers(machine.last("machine.txt") or "")
                print(f"  {said - began:5.0f} s   lost {len(lost)} times, {has.get('checked', 0)} MiB checked, "
                      f"{has.get('wrong bytes', 0)} bytes wrong", flush=True)
        for number in range(2, asked.servers + 1):
            lends_again(machine, number)
        time.sleep(5)
        machine.finish()
        machine.runs.wait(timeout=600)
        results = machine.results()
        if results is None:
            print(f"the machine did not come to its end: see {machine.logs}")
            return False
        well = tell(machine, *results)
        report(machine, lost, results[1])
        return well
    finally:
        machine.end()


def report(machine, lost, told):
    """Prints how often each kind of loss was, and how long the machine stood still when its processors were there."""
    kinds = ", ".join(f"{sum(kind == one for _, _, one in lost)} {kind}" for kind in KINDS)
    print(f"  losses     {len(lost)}: {kinds}")
    noticed = []
    for line in machine.lines("trace-1"):
        if words := re.match(r"([\d.]+) lost (\d+) there=(\w+) took_ms=([\d.]+)", line):
            noticed.append((float(words[1]), int(words[2]), words[3] == "true", float(words[4]) / 1e3))
    print(f"             {sum(there for *_, there, _ in noticed)} of them as the machine's processors were there")
    for quick, name in ((True, "a killed program"), (False, "a silent server")):
        stood = []
        for at, number, there, took in noticed:
            before = [loss for loss in lost if loss[0] <= at and loss[1] == number]
            if there and before and (before[-1][2] == "killed") == quick:
                stood.append(at + took - before[-1][0])
        if stood:
            stood.sort()
            print(f"  went on    {stood[len(stood) // 2]:.2f} s after {name} at most half of the time, "
                  f"{stood[-1]:.2f} s at the latest")
    print(f"  outside    the slowest answer took {told['slowest'] / 1e3:.1f} s")


def main():
    asks = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    asks.add_argument("--times", type=int, default=20, help="how often a server is lost")
    asks.add_argument("--at-once", type=int, default=1, help="how many machines share these, each with servers of its own")
    asks.add_argument("--machine", type=int, default=700, help="the machine's memory, in MiB")
    asks.add_argument("--fill", type=int, default=480, help="how much of it is filled and checked")
    asks.add_argument("--server", type=int, default=800, help="the memory that each server has for the machine")
    asks.add_argument("--home", type=int, default=360, help="how much of the machine each server holds at most")
    asks.add_argument("--servers", type=int, default=2, help="how many servers it lives on")
    asks.add_argument("--cpus", type=int, default=2, help="the machine's processors")
    asks.add_argument("--between", type=float, default=4, help="the most seconds from a server's return to the next loss")
    asks.add_argument("--seed", type=int, default=1, help="where the random numbers start")
    asks.add_argument("--which", type=int, help=argparse.SUPPRESS)
    asked = asks.parse_args()
    ready()
    if asked.which is None and asked.at_once > 1:
        each = [asked.times // asked.at_once + (which < asked.times % asked.at_once) for which in range(asked.at_once)]
        same = [word for word in sys.argv[1:]]
        runs = [
            subprocess.Popen(
                [sys.executable, __file__, *same, "--which", str(which), "--times", str(times), "--seed", str(which + 1)],
                stdout=subprocess.PIPE,
                text=True,
            )
            for which, times in enumerate(each)
        ]
        well = True
        for which, run in enumerate(runs):
            print(f"Machine {which + 1}:")
            for line in run.stdout:
                print(line, end="", flush=True)
            well = run.wait() == 0 and well
        sys.exit(0 if well else 1)
    asked.part = (asked.which or 0, asked.at_once)
    print(
        f"A machine of {asked.machine} MiB on {asked.servers} servers, of which one at a time is lost {asked.times} times.",
        flush=True,
    )
    sys.exit(0 if lose(asked) else 1)


if __name__ == "__main__":
    main()
