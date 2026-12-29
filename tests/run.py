#!/usr/bin/env python3
"""Starts the same virtax machine twice on this host: on one server, and then on two.

A server is a control group here, with half of the host's processors and a limit on its memory, and a network namespace
of its own. A cable (a veth pair) joins the two, and their monitors talk over it by TCP as they do between two hosts.
Everything this makes is taken away again at the end; what the programs said stays in .built/last-run/.

  sudo ./run.py
  sudo ./run.py --machine 6000 --fill 5400 --server 4000 --home 3400 --seconds 420
"""

import argparse
import json
import os
import pathlib
import re
import shutil
import statistics
import subprocess
import sys
import time

BUILT = pathlib.Path(__file__).resolve().parent / ".built"
LOGS = BUILT / "last-run"
GROUPS = pathlib.Path("/sys/fs/cgroup")
HOME, LENDER, MACHINE, TAP = "10.9.0.1", "10.9.0.2", "10.77.0.2", "10.77.0.1"


def ip(*words):
    subprocess.run(["ip", *words], check=True)


class Server:
    """A part of this host that stands for a server."""

    def __init__(self, number, processors, memory):
        self.name = f"two-servers-{number}"
        self.group = GROUPS / self.name
        self.end()
        self.group.mkdir()
        (self.group / "cpuset.cpus").write_text(processors)
        (self.group / "memory.max").write_text(f"{memory}M")
        if (self.group / "memory.swap.max").exists():
            (self.group / "memory.swap.max").write_text("0")
        ip("netns", "add", self.name)
        ip("-n", self.name, "link", "set", "lo", "up")

    def start(self, command, log, **environment):
        def enter():
            (self.group / "cgroup.procs").write_text(str(os.getpid()))

        return subprocess.Popen(
            ["ip", "netns", "exec", self.name, *map(str, command)],
            stdin=subprocess.DEVNULL,
            stdout=open(LOGS / log, "wb"),
            stderr=subprocess.STDOUT,
            env={**os.environ, "VIRTAX_LOG": "info", **environment},
            preexec_fn=enter,
        )

    def killed(self):
        """Whether Linux killed something here because the server's memory was used up."""
        return int(re.search(r"^oom_kill (\d+)", (self.group / "memory.events").read_text(), re.M)[1]) > 0

    def most(self):
        """The most memory that was used here, in MiB."""
        return int((self.group / "memory.peak").read_text()) >> 20

    def end(self):
        if self.group.exists():
            (self.group / "cgroup.kill").write_text("1")
            for _ in range(100):
                try:
                    self.group.rmdir()
                    break
                except OSError:
                    time.sleep(0.05)
        if (pathlib.Path("/run/netns") / self.name).exists():
            ip("netns", "del", self.name)


def join(one, two):
    ip("link", "add", "cable", "netns", one.name, "type", "veth", "peer", "name", "cable", "netns", two.name)
    for server, address in ((one, HOME), (two, LENDER)):
        ip("-n", server.name, "addr", "add", f"{address}/24", "dev", "cable")
        ip("-n", server.name, "link", "set", "cable", "up")


def lines(name):
    path = LOGS / name
    return path.read_text(errors="replace").splitlines() if path.exists() else []


def numbers(line):
    """What a line of `check` says, such as {"filled": 1300, "wrong bytes": 0}."""
    return {what.strip(): int(number) for what, number in re.findall(r"([a-z ]+?) (\d+)(?=[ ,]|$)", line)}


def crossings():
    """How long each crossing took, in ms, from the processors' stop on one server to their start on the other. Both
    servers have this host's clock, so what each wrote down can be laid side by side."""
    left, came = {}, {}
    for server, name in (("Home", "trace-home"), ("Away", "trace-lender")):
        for line in lines(name):
            words = line.split()
            took = {what: float(ms) for what, ms in re.findall(r"(\w+)_ms=([\d.]+)", line)}
            if words[1] == "leave":
                left.setdefault(server, []).append(float(words[0]))
            elif words[1] == "arrive":
                came.setdefault(server, []).append(
                    float(words[0]) + (took["pages"] + took["set"] + took["again"]) / 1e3
                )
    ways = [zip(left.get("Home", []), came.get("Away", [])), zip(left.get("Away", []), came.get("Home", []))]
    return [(end - start) * 1e3 for way in ways for start, end in way]


def try_it(asked, lent):
    """Runs the machine on one server, or on two when the second has `lent` MiB for it. Says whether all went well."""
    shutil.rmtree(LOGS, ignore_errors=True)
    LOGS.mkdir()
    half = os.cpu_count() // 2
    servers = []
    try:
        for number, processors in ((1, f"0-{half - 1}"), (2, f"{half}-{2 * half - 1}")):
            servers.append(Server(number, processors, asked.server))
        one, two = servers
        join(one, two)
        ip("-n", one.name, "tuntap", "add", "tap0", "mode", "tap", "multi_queue", "vnet_hdr")
        ip("-n", one.name, "addr", "add", f"{TAP}/24", "dev", "tap0")
        ip("-n", one.name, "link", "set", "tap0", "up")
        subprocess.run(["cp", "--sparse=always", BUILT / "disk.img", LOGS / "disk.img"], check=True)

        spread = {}
        if lent:
            lend = [BUILT / "virtax-vmm", "--lend", f"{LENDER}:7700", "--lend-mib", lent]
            two.start(lend, "lender.txt", VIRTAX_PORTAGE_TRACE=str(LOGS / "trace-lender"))
            time.sleep(0.5)
            spread = {"VIRTAX_PORTAGE": f"{LENDER}:7700,{asked.home},{lent}"}
        monitor = one.start(
            [BUILT / "virtax-vmm", "--orders", LOGS / "orders.sock", "--assets", LOGS / "assets"],
            "monitor.txt",
            VIRTAX_PORTAGE_SAID=str(LOGS / "said"),
            VIRTAX_PORTAGE_TRACE=str(LOGS / "trace-home"),
        )
        words = [f"address={MACHINE}", f"fill={asked.fill}", f"seconds={asked.seconds}"]
        machine = one.start(
            [BUILT / "portage-try", LOGS / "orders.sock", BUILT / "bzImage", LOGS / "disk.img", "tap0", MACHINE]
            + [asked.cpus, asked.machine, asked.seconds + 60, *words],
            "machine.txt",
            **spread,
        )
        began, said, asking = time.time(), 0, None
        while machine.poll() is None:
            time.sleep(0.2)
            passed = time.time() - began
            if one.killed():
                print(f"  {passed:4.0f} s   killed: server 1 has no memory left for it")
                return not lent
            heard = [line for line in lines("machine.txt") if line.startswith(("machine:", "check:"))]
            if heard and asking is None:
                print(f"  {passed:4.0f} s   {heard[0].removeprefix('machine: ')}")
                ask = [BUILT / "check", "ask", MACHINE, 7000, asked.seconds - 2]
                asking = one.start(ask, "ask.txt")
            if passed - said >= 5 and len(heard) > 1:
                said = passed
                has = numbers(heard[-1])
                where = [json.loads(line) for line in lines("said")[-1:]]
                parts = "".join(
                    f", {at['home_mib']} MiB on server 1 and {at['away_mib']} on server 2, {at['crossings']} crossings"
                    for at in where
                )
                print(f"  {passed:4.0f} s   {has.get('filled', 0)} MiB filled, {has.get('checked', 0)} checked{parts}")

        end = [numbers(line) for line in lines("machine.txt") if line.startswith("check: the end")]
        told = [numbers(line) for line in lines("ask.txt") if line.startswith("ask: the end")]
        if machine.returncode or monitor.poll() is not None or not end or not told:
            print(f"  the machine did not come to its end: see {LOGS}")
            return False
        (end,), (told,) = end, told
        took = sorted(crossings())
        bad = end["wrong bytes"] + told["wrong bytes"]
        print(
            f"\n  memory     {end['filled']} MiB filled, then read back and written anew: {end['checked']} MiB checked"
        )
        print(f"  disk       {end['disk']} MiB written, dropped from memory and read back")
        print(
            f"  network    {told['answers']} answers of {end['network']} KiB in all, {told['broken connections']} broken connections"
        )
        if took:
            print(f"  crossings  {len(took)}, half of them within {statistics.median(took):.1f} ms")
        print(f"  most used  {one.most()} MiB of server 1, {two.most()} MiB of server 2")
        print(f"  wrong      {bad} bytes")
        return bad == 0
    finally:
        for server in servers:
            server.end()
        (LOGS / "disk.img").unlink(missing_ok=True)


def main():
    asks = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    asks.add_argument("--machine", type=int, default=1500, help="the machine's memory, in MiB")
    asks.add_argument("--fill", type=int, default=1300, help="how much of it is filled and checked")
    asks.add_argument("--server", type=int, default=1100, help="the memory that each server has for the machine")
    asks.add_argument(
        "--home", type=int, default=800, help="how much of the machine server 1 holds at most, and server 2"
    )
    asks.add_argument("--cpus", type=int, default=2, help="the machine's processors")
    asks.add_argument("--seconds", type=int, default=45, help="how long its memory, disk and network are worked on")
    asked = asks.parse_args()

    if os.geteuid() != 0:
        sys.exit("run.py makes control groups and network namespaces: start it with sudo")
    if not os.path.exists("/dev/kvm"):
        sys.exit("this host has no /dev/kvm")
    if not (BUILT / "disk.img").exists():
        sys.exit("run ./build.sh first")
    if (os.cpu_count() or 1) < 2:
        sys.exit("this host has one processor, and each server needs one")
    (GROUPS / "cgroup.subtree_control").write_text("+memory +cpuset")

    print(
        f"A machine of {asked.machine} MiB with {asked.cpus} processors fills {asked.fill} MiB of its memory and checks it,"
    )
    print(f"while it writes to its disk and answers over the network. Each server has {asked.server} MiB for it.\n")
    print("On one server:")
    well = try_it(asked, None)
    print("\nOn two servers:")
    well = try_it(asked, asked.home) and well
    sys.exit(0 if well else 1)


if __name__ == "__main__":
    main()
