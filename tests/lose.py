#!/usr/bin/env python3
"""Loses a server that a virtax machine lives on, again and again, and checks that the machine goes on. Half of the time that
is at a random moment, and half of the time just as the machine's processors are on their way to another server.

  sudo ./lose.py
  sudo ./lose.py --times 1000 --at-once 4
  sudo ./lose.py --no-copy

Each time the server is one of these: its lending program killed, its programs frozen, its cable pulled, or switched off,
which is a pulled cable and a killed program at once. It is back some seconds later, and may be lost again before it has all
that it had. The machine works on its memory, its disk and its network all the while, and checks every byte. With --no-copy its
home keeps no copy of what the others have, and then it has to end with the first server that it loses. servers.py says what a
server is here.
"""

import argparse
import math
import random
import re
import subprocess
import sys
import time

from servers import LOSSES, Machine, now, numbers, ready, tell

# What this program ends with on a host whose KVM refuses to run the machine.
REFUSED = 75


def loses(machine, number, kind, away):
    """Loses the server for `away` seconds; when that was."""
    at = now()
    machine.lose(number, kind)
    time.sleep(away)
    machine.bring_back(number, kind)
    return at


def not_started(machine):
    """Says why the machine did not start. Where the host's KVM refuses to run it at all, that is no fault of the machine's:
    the program ends then, and says so with REFUSED."""
    why = machine.why()
    if re.search("FailEntry|entry fail", "\n".join([why, *machine.lines("monitor.txt")]), re.IGNORECASE):
        print(f"this host's KVM makes the machine, and refuses to run it: {why}")
        sys.exit(REFUSED)
    print(f"the machine does not start: {why}\nmore of it is in {machine.logs}")
    return False


def lends_again(machine, number, patience=60):
    """Waits until the server lends to the machine again; what keeps it from that, if something does."""
    until = time.time() + patience
    while time.time() < until:
        if trouble := machine.trouble():
            return trouble
        said = machine.said()
        if said and any(one["server"] == number and one["there"] for one in said["lent"]):
            return None
        time.sleep(0.05)
    return f"server {number} does not lend again within {patience} s"


def lose(asked):
    """Loses servers `times` times. Says whether the machine was none the worse for it."""
    machine = Machine(asked.machine, asked.server, asked.home, [asked.home] * (asked.servers - 1), asked.cpus, asked.part)
    lot, lost = random.Random(asked.seed), []
    try:
        machine.start(asked.fill, 10**6)
        began = said = time.time()
        while not (heard := [line for line in machine.lines("machine.txt") if line.startswith("check:")]):
            if machine.runs.poll() is not None or time.time() - began > 120:
                return not_started(machine)
            time.sleep(0.2)
        machine.ask(10**6)
        while len(lost) < asked.times:
            number = lot.randrange(2, asked.servers + 1)
            if trouble := lends_again(machine, number):
                return fails(machine, trouble, lost)
            time.sleep(lot.random() * asked.between)
            if lot.random() < 0.5:
                machine.goes()
            kind = lot.choice(LOSSES)
            lost.append((loses(machine, number, kind, lot.random() * 4), number, kind))
            if machine.stands_still():
                return fails(machine, "the machine has stood still for 30 s", lost)
            if time.time() - said >= 10:
                said = time.time()
                has = numbers(([line for line in machine.lines("machine.txt") if line.startswith("check:")])[-1])
                print(f"  {said - began:5.0f} s   lost {len(lost)} times, {has.get('checked', 0)} MiB checked, "
                      f"{has.get('wrong bytes', 0)} bytes wrong", flush=True)
        for number in range(2, asked.servers + 1):
            if trouble := lends_again(machine, number):
                return fails(machine, trouble, lost)
        time.sleep(5)
        results = machine.results() if machine.finish() else None
        if results is None:
            return fails(machine, "the machine did not come to its end", lost)
        well = tell(machine, *results)
        report(machine, lost, results[1])
        return well
    finally:
        machine.end()


def fails(machine, trouble, lost):
    """Says what went wrong, and after what."""
    machine.tells()
    last = f", the last of them server {lost[-1][1]}, {lost[-1][2]}," if lost else ""
    print(f"\nAfter {len(lost)} losses{last} {trouble}. More of it is in {machine.logs}")
    return False


def ends(asked):
    """Loses one server of a machine that keeps no copy of what lies there. Says whether the machine ended with it."""
    machine = Machine(asked.machine, asked.server, asked.home, [asked.home] * (asked.servers - 1), asked.cpus, keeps=False)
    lot = random.Random(asked.seed)
    try:
        machine.start(asked.fill, 10**6)
        began = time.time()
        while not machine.last("said") or not machine.said()["away_mib"]:
            if machine.runs.poll() is not None or time.time() - began > 120:
                return not_started(machine)
            time.sleep(0.2)
        time.sleep(lot.random() * asked.between)
        number, kind = lot.randrange(2, asked.servers + 1), lot.choice(LOSSES)
        machine.lose(number, kind)
        for _ in range(200):
            if crash := machine.crash():
                print(f"\n  Server {number} was {kind}, and the machine ended with it, as it has to: {crash}")
                return True
            time.sleep(0.1)
        print(f"\n  Server {number} was {kind}, and the machine is still there 20 s later: this test sees nothing")
        return False
    finally:
        machine.end()


def went_on(machine, lost):
    """What became of each loss: when it was, which server and how, whether the machine's processors were there, and after how
    long the machine went on without that server. The last two are None where the server was back before it was given up."""
    noticed = []
    for line in machine.lines("trace-1"):
        if words := re.match(r"([\d.]+) lost (\d+) there=(\w+) took_ms=([\d.]+)", line):
            noticed.append((float(words[1]), int(words[2]), words[3] == "true", float(words[4]) / 1e3))
    each = []
    for which, (at, number, kind) in enumerate(lost):
        until = next((loss[0] for loss in lost[which + 1 :] if loss[1] == number), math.inf)
        there, after = next(((there, when + took - at) for when, server, there, took in noticed
                             if server == number and at <= when < until), (None, None))
        each.append((at - lost[0][0], number, kind, there, after))
    return each


def report(machine, lost, told):
    """Prints how often each kind of loss was, and how long the machine stood still when its processors were there. Each loss is
    a line of losses.csv, too."""
    each = went_on(machine, lost)
    with open(machine.logs / "losses.csv", "w") as into:
        print("second,server,how,processors_there,went_on_after_s", file=into)
        for at, number, kind, there, after in each:
            said = ("", "") if there is None else ("yes" if there else "no", f"{after:.3f}")
            print(f"{at:.1f},{number},{kind},{','.join(said)}", file=into)
    kinds = ", ".join(f"{sum(kind == one[2] for one in each)} {kind}" for kind in LOSSES)
    print(f"  losses     {len(each)}: {kinds}")
    print(f"             {sum(one[3] is True for one in each)} of them as the machine's processors were there, "
          f"and {sum(one[3] is None for one in each)} so short that nothing had to be given up")
    for quick, name in ((True, "a killed program"), (False, "a silent server")):
        stood = sorted(after for _, _, kind, there, after in each if there and (kind == "killed") == quick)
        if stood:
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
    asks.add_argument("--no-copy", action="store_true", help="keep no copy of what the others have: it has to end then")
    asks.add_argument("--which", type=int, help=argparse.SUPPRESS)
    asked = asks.parse_args()
    ready()
    if asked.no_copy:
        print(f"A machine of {asked.machine} MiB on {asked.servers} servers, and no copy of what the others have.", flush=True)
        sys.exit(0 if ends(asked) else 1)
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
