#!/usr/bin/env python3
"""Starts the same virtax machine twice on this host: on one server, and then on two.

  sudo ./run.py
  sudo ./run.py --machine 6000 --fill 5400 --server 4000 --home 3400 --seconds 420
  sudo ./run.py --servers 3 --machine 2700 --fill 2500 --server 1300 --home 920

servers.py says what a server is here.
"""

import argparse
import sys
import time

from servers import Machine, numbers, ready, tell


def try_it(asked, lent):
    """Runs the machine on one server, or on more, `lent` MiB on each of the others. Says whether all went well."""
    machine = Machine(asked.machine, asked.server, asked.home, lent, asked.cpus)
    try:
        machine.start(asked.fill, asked.seconds)
        began, said, asking = time.time(), 0, False
        while machine.runs.poll() is None:
            time.sleep(0.2)
            passed = time.time() - began
            if machine.servers[0].killed():
                print(f"  {passed:4.0f} s   killed: server 1 has no memory left for it")
                return not lent
            heard = [line for line in machine.lines("machine.txt") if line.startswith(("machine:", "check:"))]
            if heard and not asking:
                print(f"  {passed:4.0f} s   {heard[0].removeprefix('machine: ')}")
                machine.ask(asked.seconds - 2)
                asking = True
            if passed - said >= 5 and len(heard) > 1:
                said, has, at = passed, numbers(heard[-1]), machine.said()
                parts = ""
                if at:
                    others = [f"{one['mib']} on server {one['server']}" for one in at["lent"]]
                    lies = " and ".join([f"{at['home_mib']} MiB on server 1", *others])
                    parts = f", {lies}, {at['crossings']} crossings"
                print(f"  {passed:4.0f} s   {has.get('filled', 0)} MiB filled, {has.get('checked', 0)} checked{parts}")
        results = machine.results()
        if results is None:
            print(f"  the machine did not come to its end: see {machine.logs}")
            return False
        return tell(machine, *results)
    finally:
        machine.end()


def main():
    asks = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    asks.add_argument("--machine", type=int, default=1500, help="the machine's memory, in MiB")
    asks.add_argument("--fill", type=int, default=1300, help="how much of it is filled and checked")
    asks.add_argument("--server", type=int, default=1100, help="the memory that each server has for the machine")
    asks.add_argument("--home", type=int, default=800, help="how much of the machine each server holds at most")
    asks.add_argument("--servers", type=int, default=2, help="how many servers it lives on in the end")
    asks.add_argument("--cpus", type=int, default=2, help="the machine's processors")
    asks.add_argument("--seconds", type=int, default=45, help="how long its memory, disk and network are worked on")
    asked = asks.parse_args()
    ready()

    print(
        f"A machine of {asked.machine} MiB with {asked.cpus} processors fills {asked.fill} MiB of its memory and checks it,"
    )
    print(f"while it writes to its disk and answers over the network. Each server has {asked.server} MiB for it.\n")
    print("On one server:")
    well = try_it(asked, [])
    print(f"\nOn {'two' if asked.servers == 2 else asked.servers} servers:")
    well = try_it(asked, [asked.home] * (asked.servers - 1)) and well
    sys.exit(0 if well else 1)


if __name__ == "__main__":
    main()
