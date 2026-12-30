#!/usr/bin/env python3
"""Stops a virtax machine that lives on two servers by force, again and again, and checks that nothing of it stays behind.

  sudo ./stop.py
  sudo ./stop.py --times 100

Its monitor is killed at a random moment while the machine works on its memory and its network. Linux keeps a killed program,
and all of its memory, until its last thread has ended. One of them may be waiting just then for a page that lies on the other
server, and nobody brings that any more. servers.py says what a server is here.
"""

import argparse
import random
import sys
import time

from servers import Machine, ready


def main():
    asks = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    asks.add_argument("--times", type=int, default=20, help="how often a machine is started and stopped")
    asks.add_argument("--seed", type=int, default=1, help="where the random numbers start")
    asks.add_argument("--which", type=int, default=0, help=argparse.SUPPRESS)
    asks.add_argument("--at-once", type=int, default=1, help=argparse.SUPPRESS)
    asked = asks.parse_args()
    ready()
    lot, crossings = random.Random(asked.seed), 0
    print(f"A machine of 320 MiB on 2 servers, stopped by force {asked.times} times.")
    for number in range(1, asked.times + 1):
        machine = Machine(320, 420, 190, [190], 2, (asked.which, asked.at_once))
        try:
            machine.start(230, 600)
            began = time.time()
            while (machine.said() or {}).get("crossings", 0) < 3:
                if machine.runs.poll() is not None or time.time() - began > 120:
                    sys.exit(f"machine {number} does not start: {machine.why()}\nmore of it is in {machine.logs}")
                time.sleep(0.05)
            machine.ask(600)
            time.sleep(lot.random() * 3)
            crossings += machine.said()["crossings"]
        finally:
            machine.end()
        print(f"  {number:4} times, after {crossings} crossings in all, and nothing stayed")


if __name__ == "__main__":
    main()
