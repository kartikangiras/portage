#!/usr/bin/env python3
"""Shows how the memory that a virtax machine uses comes to the server where it runs.

  sudo ./busy.py
  sudo ./busy.py --stays      leaves every page where it was touched first, for comparison

The machine fills its memory, so that the last part of it lies on the second server. Then it uses its pages at random, some of
them far more often than others: one in a hundred is what more than half of all uses are about. These lie on both servers at
first. servers.py says what a server is here.
"""

import argparse
import sys
import time

from servers import Machine, numbers, ready, tell


def main():
    asks = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    asks.add_argument("--stays", action="store_true", help="no page comes home for good")
    asks.add_argument("--machine", type=int, default=3000, help="the machine's memory, in MiB")
    asks.add_argument("--fill", type=int, default=2700, help="how much of it is filled and used")
    asks.add_argument("--server", type=int, default=2300, help="the memory that each server has for the machine")
    asks.add_argument("--home", type=int, default=1800, help="how much of the machine each server holds at most")
    asks.add_argument("--cpus", type=int, default=4, help="the machine's processors")
    asks.add_argument("--seconds", type=int, default=120, help="how long it runs")
    asked = asks.parse_args()
    ready()

    print(f"A machine of {asked.machine} MiB, of which its own server holds {asked.home} at most.\n")
    machine = Machine(asked.machine, asked.server, asked.home, [asked.home], asked.cpus)
    try:
        settings = {"VIRTAX_PORTAGE_STAYS": "yes"} if asked.stays else {}
        machine.start(asked.fill, asked.seconds, "uneven=yes", **settings)
        began, last, asking = time.time(), None, False
        while machine.runs.poll() is None:
            time.sleep(0.5)
            passed = time.time() - began
            heard = [line for line in machine.lines("machine.txt") if line.startswith("check:")]
            if heard and not asking:
                machine.ask(asked.seconds - 5)
                asking = True
            at, has = machine.said(), numbers(heard[-1]) if heard else {}
            if not at or not has.get("uses"):
                continue
            here = (passed, has["uses"], at["brought"], at["given"], at["crossings"])
            last = last or here
            if passed - last[0] >= 5:
                took, uses, *moved, crossed = (new - old for new, old in zip(here, last))
                print(f"  {passed:4.0f} s   {uses / took / 1e3:7.1f} thousand uses a second, {sum(moved) * 1e3 / max(uses, 1):7.1f} "
                      f"pages brought for a thousand, {crossed} crossings")
                last = here
        results = machine.results()
        if results is None:
            sys.exit(f"the machine did not come to its end: see {machine.logs}")
        sys.exit(0 if tell(machine, *results) else 1)
    finally:
        machine.end()


if __name__ == "__main__":
    main()
