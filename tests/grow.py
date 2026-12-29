#!/usr/bin/env python3
"""Starts a virtax machine on one server, and has it grow onto a second one while it works.

  sudo ./grow.py

The machine's program fills whatever memory the machine has, waits when there is none left, and goes on when there is more.
It is never started again. servers.py says what a server is here.
"""

import argparse
import sys
import time

from servers import Machine, numbers, ready, tell


def main():
    asks = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    asks.add_argument("--machine", type=int, default=700, help="the memory that the machine starts with, in MiB")
    asks.add_argument("--most", type=int, default=1468, help="what it grows to")
    asks.add_argument("--fill", type=int, default=1200, help="how much of it is filled and checked")
    asks.add_argument("--server", type=int, default=1100, help="the memory that each server has for the machine")
    asks.add_argument("--home", type=int, default=800, help="how much of the machine each server holds at most")
    asks.add_argument("--cpus", type=int, default=2, help="the machine's processors")
    asks.add_argument("--seconds", type=int, default=60, help="how long its memory, disk and network are worked on")
    asked = asks.parse_args()
    ready()

    print(f"A machine of {asked.machine} MiB starts on server 1. Its program wants to fill {asked.fill} MiB.\n")
    machine = Machine(asked.machine, asked.server, asked.home, [asked.home], asked.cpus, most=asked.most)
    try:
        machine.start(asked.fill, asked.seconds)
        began, said, filled, asking, grown = time.time(), 0, -1, False, False
        while machine.runs.poll() is None:
            time.sleep(0.5)
            passed = time.time() - began
            heard = [line for line in machine.lines("machine.txt") if line.startswith(("machine:", "check:"))]
            if heard and not asking:
                print(f"  {passed:4.0f} s   {heard[0].removeprefix('machine: ')}")
                machine.ask(asked.seconds - 2)
                asking = True
            if len(heard) < 2:
                continue
            has, at = numbers(heard[-1]), machine.said()
            stuck, filled = has.get("filled", 0) == filled, has.get("filled", 0)
            if stuck and filled > asked.machine // 3 and not grown and passed - said >= 3:
                print(f"  {passed:4.0f} s   {filled} MiB filled, and no memory left")
                print(f"  {time.time() - began:4.0f} s   {machine.grow(asked.most)}")
                grown, said = True, passed
            if at and passed - said >= 5:
                said = passed
                lies = f"{at['home_mib']} MiB on server 1 and {at['away_mib']} on server 2, {at['crossings']} crossings"
                print(f"  {passed:4.0f} s   {filled} MiB filled, {has.get('checked', 0)} checked, {lies}")
        results = machine.results()
        if results is None:
            sys.exit(f"the machine did not come to its end: see {machine.logs}")
        well = tell(machine, *results) and results[0]["filled"] == asked.fill
        sys.exit(0 if well else 1)
    finally:
        machine.end()


if __name__ == "__main__":
    main()
