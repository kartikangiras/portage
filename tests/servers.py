"""Servers made of parts of this host, and a virtax machine that lives on them.

A server is a control group here, with some of the host's processors and a limit on its memory, and a network namespace of its
own. A cable (a veth pair) joins each server that lends to the machine's home, and their monitors talk over it by TCP as they
do between hosts. Everything this makes is taken away again at the end; what the programs said stays in .built/last-run/.
"""

import collections
import contextlib
import ctypes
import fcntl
import json
import mmap
import os
import pathlib
import re
import shutil
import signal
import struct
import subprocess
import sys
import time

BUILT = pathlib.Path(__file__).resolve().parent / ".built"
GROUPS = pathlib.Path("/sys/fs/cgroup")
MACHINE, TAP = "10.77.0.2", "10.77.0.1"
# How a server is lost: its lending program killed, its programs frozen, its cable pulled, or switched off, which is a pulled
# cable and a killed program at once.
LOSSES = ("killed", "frozen", "cut off", "switched off")


def ip(*words):
    subprocess.run(["ip", *words], check=True)


def now():
    """The clock that the monitors write down their times by."""
    return time.clock_gettime(time.CLOCK_MONOTONIC_RAW)


def runs_machines():
    """Whether this host's KVM can run the smallest machine there is, which writes to a port and does nothing else. Some of
    GitHub's servers have a KVM that makes machines, and then refuses to run any."""
    make, first, wide, memory_is, run, regs_are, sregs, sregs_are = (
        0xAE01, 0xAE41, 0xAE04, 0x4020AE46, 0xAE80, 0x4090AE82, 0x8138AE83, 0x4138AE84)
    kvm = os.open("/dev/kvm", os.O_RDWR)
    vm = fcntl.ioctl(kvm, make, 0)
    code = mmap.mmap(-1, 4096)
    code[:2] = b"\xe6\x42"
    at = ctypes.addressof(ctypes.c_char.from_buffer(code))
    fcntl.ioctl(vm, memory_is, struct.pack("IIQQQ", 0, 0, 0x1000, 4096, at))
    vcpu = fcntl.ioctl(vm, first, 0)
    seen = mmap.mmap(vcpu, fcntl.ioctl(kvm, wide, 0))
    # It starts where the code lies, not where a computer's firmware would.
    starts = bytearray(fcntl.ioctl(vcpu, sregs, bytes(0x138)))
    starts[:8], starts[12:14] = bytes(8), bytes(2)
    fcntl.ioctl(vcpu, sregs_are, bytes(starts))
    fcntl.ioctl(vcpu, regs_are, struct.pack("18Q", *[0] * 16, 0x1000, 2))
    fcntl.ioctl(vcpu, run, 0)
    stopped, writes_to_a_port = int.from_bytes(seen[8:12], "little"), 2
    return stopped == writes_to_a_port


def ready():
    """Ends the program if this host is not what it takes."""
    if os.geteuid() != 0:
        sys.exit("this makes control groups and network namespaces: start it with sudo")
    if not os.path.exists("/dev/kvm"):
        sys.exit("this host has no /dev/kvm")
    if not runs_machines():
        sys.exit("this host's KVM makes virtual machines, and refuses to run any")
    if not (BUILT / "disk.img").exists():
        sys.exit("run ./get.sh or ./build.sh first")
    if (os.cpu_count() or 1) < 2:
        sys.exit("this host has one processor, and each server needs one")
    (GROUPS / "cgroup.subtree_control").write_text("+memory +cpuset")
    sys.stdout.reconfigure(line_buffering=True)


class Server:
    """A part of this host that stands for a server."""

    def __init__(self, name, processors, memory, logs):
        self.name, self.logs = name, logs
        self.group = GROUPS / name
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

        with open(self.logs / log, "ab") as into:
            return subprocess.Popen(
                ["ip", "netns", "exec", self.name, *map(str, command)],
                stdin=subprocess.DEVNULL,
                stdout=into,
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

    def freeze(self, frozen):
        (self.group / "cgroup.freeze").write_text("1" if frozen else "0")

    def end(self):
        """Kills all that runs here, and takes the server away. Answers whether everything was gone soon."""
        until = time.time() + 20
        if self.group.exists():
            (self.group / "cgroup.kill").write_text("1")
        while self.group.exists() and time.time() < until:
            with contextlib.suppress(OSError):  # as long as something runs here
                self.group.rmdir()
            time.sleep(0.05)
        if (pathlib.Path("/run/netns") / self.name).exists():
            ip("netns", "del", self.name)
        return not self.group.exists()


def plain(line):
    """A line that a program said, without its colours."""
    return re.sub(r"\x1b\[[\d;]*m", "", line).strip()


def waits_for_memory():
    """The kernel's own threads that wait in userfaultfd just now: for each, its name and where it waits. A processor of a
    machine that needs a page waits in its own thread; what the kernel fetches for it meanwhile, so that the machine can do
    something else, waits here. One that waits for long waits for a page that nobody brings."""
    found = []
    for stack in pathlib.Path("/proc").glob("[0-9]*/stack"):
        try:
            calls = [line.split()[-1].split("+")[0] for line in stack.read_text().splitlines()]
            if "handle_userfault" in calls and not (stack.parent / "exe").exists():
                name = (stack.parent / "comm").read_text().strip()
                found.append(f"{name} " + " < ".join(calls[:8]))
        except OSError:
            pass
    return found


def threads(pid):
    """What each thread of a program does just now: how much it runs, where in the kernel it waits, and in which functions of
    the program, if there is gdb to say so."""

    def look():
        seen = {}
        for thread in pathlib.Path(f"/proc/{pid}/task").glob("*"):
            with contextlib.suppress(OSError):  # it may just have ended
                stat = (thread / "stat").read_text().rpartition(")")[2].split()
                waits = [line.split()[-1].partition("+")[0] for line in (thread / "stack").read_text().splitlines()]
                name = (thread / "comm").read_text().strip()
                seen[int(thread.name)] = (name, stat[0], int(stat[11]) + int(stat[12]), waits)
        return seen

    before = look()
    time.sleep(1)
    after = look()
    # One that waits for a page that never comes does not stop for gdb either, and then gdb waits, too.
    asks = ["timeout", "-s", "KILL", "20", "gdb", "-p", pid, "-batch", "-ex", "thread apply all backtrace 12"]
    said = subprocess.run(asks, capture_output=True, text=True).stdout if shutil.which("gdb") else ""
    for thread, (name, state, ticks, waits) in sorted(after.items()):
        runs = (ticks - before.get(thread, (name, state, ticks))[2]) * 100 // os.sysconf("SC_CLK_TCK")
        its = said.partition(f"(LWP {thread})")[2].partition("\nThread ")[0]
        its = re.findall(r"^#\d+ +(?:0x\w+ in )?(.*?) \(", its, re.M)
        its = [re.sub(r"\b\w+::(?=\w)", "", one)[:80] for one in its if "::" in one]
        yield f"{name} {state} {runs}% {' < '.join(waits[:3] + its[:4])}"


def numbers(line):
    """What a line of `check` says, such as {"filled": 1300, "wrong bytes": 0}."""
    return {what.strip(): int(number) for what, number in re.findall(r"([a-z ]+?) (\d+)(?=[ ,]|$)", line)}


class Machine:
    """One virtax machine, on a server of its own or on that and others, `lent` MiB on each of those.

    `memory` is what each server has for it, `home` what its own holds of it at most, `most` how large it may grow. `part`
    tells several of them on one host from each other, each on its share of the host's processors: it is (which, of how
    many). Where there are fewer processors than servers, some of these share one. One that `keeps` nothing has no copy of
    what the others have, and ends with the first of them that is lost."""

    def __init__(self, size, memory, home, lent, cpus=2, part=(0, 1), most=None, keeps=True):
        which, parts = part
        self.size, self.home, self.lent, self.cpus, self.keeps = size, home, lent, cpus, keeps
        self.most = most or size
        self.logs = BUILT / ("last-run" if parts == 1 else f"last-run-{which}")
        shutil.rmtree(self.logs, ignore_errors=True)
        self.logs.mkdir()
        self.heard, self.heard_to = (None, time.time()), 0
        self.servers, self.lends = [], {}
        mine = os.cpu_count() // parts
        each = max(1, mine // max(2, len(lent) + 1))
        for number in range(max(2, len(lent) + 1)):
            first = which * mine + number * each % mine
            name = f"portage-{which}-{number + 1}"
            self.servers.append(Server(name, f"{first}-{first + each - 1}", memory, self.logs))
        home_server = self.servers[0]
        for number, server in enumerate(self.servers[1:], 2):
            cable = f"cable{number}"
            ends = ["netns", home_server.name, "type", "veth", "peer", "name", "cable", "netns", server.name]
            ip("link", "add", cable, *ends)
            for at, name, last in ((home_server, cable, 1), (server, "cable", 2)):
                ip("-n", at.name, "addr", "add", f"10.9.{number}.{last}/24", "dev", name)
                ip("-n", at.name, "link", "set", name, "up")
        ip("-n", home_server.name, "tuntap", "add", "tap0", "mode", "tap", "multi_queue", "vnet_hdr")
        ip("-n", home_server.name, "addr", "add", f"{TAP}/24", "dev", "tap0")
        ip("-n", home_server.name, "link", "set", "tap0", "up")
        self.disk = self.logs / "disk.img"
        subprocess.run(["cp", "--sparse=always", BUILT / "disk.img", self.disk], check=True)

    def lend(self, number):
        """Has the server of that number, 2 or more, lend."""
        command = [BUILT / "virtax-vmm", "--lend", f"10.9.{number}.2:7700", "--lend-mib", self.lent[number - 2]]
        trace = str(self.logs / f"trace-{number}")
        server = self.servers[number - 1]
        self.lends[number] = server.start(command, f"lender-{number}.txt", VIRTAX_PORTAGE_TRACE=trace)

    def crash(self):
        """What the machine's monitor said last of why it crashed, if it did."""
        with open(self.logs / "monitor.txt", "rb") as said:
            said.seek(self.heard_to)
            new = said.read()
        self.heard_to += len(new)
        crash = re.search(r"the machine crashed.*reason=(.*)", plain(new.decode(errors="replace")))
        return crash and f"the machine crashed: {crash[1]}"

    def trouble(self):
        """What ended by itself of what runs the machine, if anything did."""
        if crash := self.crash():
            return crash
        programs = {"the machine's monitor": self.monitor}
        programs |= {f"the program that lends on server {number}": lends for number, lends in self.lends.items()}
        for name, program in programs.items():
            if (code := program.poll()) is not None:
                how = signal.strsignal(-code) if code < 0 else f"code {code}"
                return f"{name} ended by itself: {how}"
        return None if self.runs.poll() is None else f"the machine ended: {self.why()}"

    def tells(self):
        """Prints what is needed to find out why something went wrong: where each thread of each server is just now, and what
        its programs said and wrote down last."""
        for number, server in enumerate(self.servers, 1):
            print(f"\nServer {number}{', where Linux killed a program for its memory' if server.killed() else ''}:")
            for pid in (server.group / "cgroup.procs").read_text().split():
                try:
                    for thread in threads(pid):
                        print(f"  {thread}")
                except OSError as error:
                    print(f"  the program {pid} is just ending: {error}")
            names = ("monitor.txt", "trace-1") if number == 1 else (f"lender-{number}.txt", f"trace-{number}")
            for name in names:
                # What the home says once a second of where the machine lies is long, and the last of it is enough.
                lines = [plain(line) for line in self.lines(name)]
                said = [line for line in lines if "several servers wide=" in line]
                for line in [line for line in lines if "several servers wide=" not in line][-12:]:
                    print(f"  {name}: {line[:260]}")
                for line in said[-1:]:
                    print(f"  {name}: {line[:1200]}")
        if (self.logs / "machine.txt").exists():
            for line in self.lines("machine.txt")[-3:]:
                print(f"  machine.txt: {plain(line)[:200]}")
            print(f"  machine.txt was written to {time.time() - (self.logs / 'machine.txt').stat().st_mtime:.0f} s ago")
        waits = waits_for_memory()
        print(f"\n{len(waits)} of the kernel's own threads wait for memory of a machine that its monitor has to give them"
              + "".join(f"\n  {one}" for one in waits[:4]))

    def cable(self, number, plugged):
        ip("-n", self.servers[number - 1].name, "link", "set", "cable", "up" if plugged else "down")

    def lose(self, number, how):
        """Loses the server of that number, in one of LOSSES' ways."""
        if how == "frozen":
            self.servers[number - 1].freeze(True)
        if how in ("cut off", "switched off"):
            self.cable(number, False)
        if how in ("killed", "switched off"):
            self.lends[number].kill()
            self.lends[number].wait()

    def bring_back(self, number, how):
        """Has it be there again, after it was lost so."""
        if how == "frozen":
            self.servers[number - 1].freeze(False)
        if how in ("cut off", "switched off"):
            self.cable(number, True)
        if how in ("killed", "switched off"):
            self.lend(number)

    def start(self, fill, seconds, *words, **settings):
        """Starts it with a program in it that works on `fill` MiB of its memory, and for so long on everything. `words` are
        for that program, and `settings` for the machine's monitor."""
        for number in range(2, len(self.lent) + 2):
            self.lend(number)
        time.sleep(0.5)
        one, spread = self.servers[0], {}
        if self.lent:
            lends = [f"10.9.{number}.2:7700,{mib}" for number, mib in enumerate(self.lent, 2)]
            spread = {"VIRTAX_PORTAGE": " ".join([str(self.home), *lends])}
            spread |= {"VIRTAX_PORTAGE_KEEP": str(self.logs)} if self.keeps else {}
        self.monitor = one.start(
            [BUILT / "virtax-vmm", "--orders", self.logs / "orders.sock", "--assets", self.logs / "assets"],
            "monitor.txt",
            VIRTAX_PORTAGE_SAID=str(self.logs / "said"),
            VIRTAX_PORTAGE_TRACE=str(self.logs / "trace-1"),
            **settings,
        )
        words = [f"address={MACHINE}", f"fill={fill}", f"seconds={seconds}", *words]
        words += ["grows=yes"] if self.most > self.size else []
        size = f"{self.size}-{self.most}"
        given = [self.logs / "orders.sock", BUILT / "bzImage", self.disk, "tap0", MACHINE, self.cpus, size]
        self.runs = one.start([BUILT / "portage-try", *given, seconds + 60, *words], "machine.txt", **spread)

    def grow(self, mib):
        """Has it have so many MiB while it runs; what the monitor answers."""
        command = [BUILT / "portage-try", "grow", self.logs / "orders.sock", mib]
        self.servers[0].start(command, "grow.txt").wait()
        return (self.last("grow.txt") or "").removeprefix("portage-try: ")

    def ask(self, seconds):
        """Has its server send it requests over one connection, and check the answers."""
        self.asks = self.servers[0].start([BUILT / "check", "ask", MACHINE, 7000, seconds], "ask.txt")

    def finish(self):
        """Has it come to its end before its time is over, with all of its memory read once more; whether it does."""
        self.asks.send_signal(signal.SIGTERM)
        while self.runs.poll() is None:
            if self.stands_still(60):
                return False
            time.sleep(0.2)
        return True

    def lines(self, name):
        path = self.logs / name
        return path.read_text(errors="replace").splitlines() if path.exists() else []

    def last(self, name):
        """The last whole line of a file that is written to."""
        path = self.logs / name
        if not path.exists():
            return None
        with open(path, "rb") as file:
            file.seek(max(0, path.stat().st_size - 4000))
            whole = file.read().split(b"\n")[:-1]
        return whole[-1].decode(errors="replace") if whole else None

    def why(self):
        """What was said last of a machine that did not start."""
        said = [self.last(name) for name in ("machine.txt", "monitor.txt")]
        return next((line.strip() for line in said if line), "nobody said why")

    def said(self):
        """What its monitor said last of where it lies."""
        line = self.last("said")
        return json.loads(line) if line else None

    def goes(self, patience=4):
        """Waits until the machine's processors have just left its home for another server, or for so many seconds."""
        until = time.time() + patience
        with open(self.logs / "trace-1", "rb") as trace:
            trace.seek(0, os.SEEK_END)
            while time.time() < until and b" leave Home " not in trace.read():
                time.sleep(0.0002)

    def stands_still(self, seconds=30):
        """Whether the program in it, which says something every second, has said nothing for so long."""
        heard = self.last("machine.txt")
        if heard != self.heard[0]:
            self.heard = (heard, time.time())
        return time.time() - self.heard[1] >= seconds

    def crossings(self):
        """How long each crossing took, in ms, from the processors' stop on one server to their start on the other. All
        servers have this host's clock, so what each wrote down can be laid side by side."""
        took, left = [], {}
        words = []
        for number in range(1, len(self.lent) + 2):
            for line in self.lines(f"trace-{number}"):
                words.append((float(line.split(maxsplit=1)[0]), number, line))
        for at, number, line in sorted(words):
            what = line.split()[1]
            if what == "leave":
                left[number, int(re.search(r" to=(\d+)", line)[1])] = at
            elif what == "arrive":
                began = left.pop((int(re.search(r" from=(\d+)", line)[1]), number), None)
                parts = {name: float(ms) for name, ms in re.findall(r"(\w+)_ms=([\d.]+)(?= |$)", line)}
                if began and {"pages", "set", "again"} <= parts.keys():
                    took.append((at - began) * 1e3 + parts["pages"] + parts["set"] + parts["again"])
        return sorted(took)

    def results(self):
        """What was checked in it and from outside, once it came to its end; None if it did not."""
        end = [numbers(line) for line in self.lines("machine.txt") if line.startswith("check: the end")]
        told = [numbers(line) for line in self.lines("ask.txt") if line.startswith("ask: the end")]
        if self.runs.returncode or self.monitor.poll() is not None or not end or not told:
            return None
        return end[0], told[0]

    def end(self):
        """Kills everything and takes the servers away. A monitor that outlives that keeps its machine's memory for good, so
        the test has failed then."""
        stay = [str(number) for number, server in enumerate(self.servers, 1) if not server.end()]
        self.disk.unlink(missing_ok=True)
        if stay:
            sys.exit(f"on server {' and '.join(stay)} a program is still there 20 s after it was killed")


def tell(machine, end, told):
    """Prints what was done and checked; whether nothing was wrong."""
    bad = end["wrong bytes"] + told["wrong bytes"]
    print(f"\n  memory     {end['filled']} MiB filled, then read back and written anew: {end['checked']} MiB checked")
    print(f"  disk       {end['disk']} MiB written, dropped from memory and read back")
    broken = told["broken connections"]
    print(f"  network    {told['answers']} answers of {end['network']} KiB in all, {broken} broken connections")
    took = machine.crossings()
    if took:
        print(f"  crossings  {len(took)}, half of them within {took[len(took) // 2]:.1f} ms")
    most = [f"{server.most()} MiB of server {number}" for number, server in enumerate(machine.servers, 1)]
    print(f"  most used  {', '.join(most)}")
    print(f"  wrong      {bad} bytes")
    # Where VIRTAX_PORTAGE_PROVE is set, the servers compared, each time the processors crossed, every page that both had.
    said = [line for number in range(1, len(machine.lent) + 2) for line in machine.lines(f"trace-{number}")]
    compared, unlike = sum(" prove from=" in line for line in said), [line for line in said if " PROVE " in line]
    # A server gives back to its host what that had of the machine there without anybody knowing, and says so.
    for line in [line for line in said if " swept " in line][:4]:
        print(f"  swept      {line.split(' swept ', 1)[1][:1800]}")
    if compared:
        found = "all the same" if not unlike else "NOT all the same, or not all where they belong:"
        print(f"  compared   {compared} times every page that two of its servers both have: {found}")
        kinds = collections.Counter(line.split(maxsplit=1)[1] for line in unlike)
        print("".join(f"    {times} times: {kind[:400]}\n" for kind, times in kinds.most_common(12)), end="")
    return bad == 0 and broken == 0 and not unlike


def runs_whole_machines():
    """Whether this host's KVM runs the machine that these tests are about, for a moment and on two servers. Some of GitHub's
    servers run the smallest machine there is, and one that has a server to itself, and refuse this one as soon as its first
    processor is entered. True where nothing is built yet that could tell."""
    if not (BUILT / "disk.img").exists():
        return True
    machine = Machine(300, 500, 200, [200])
    try:
        machine.start(250, 5)
        began = time.time()
        while time.time() - began < 60 and machine.runs.poll() is None:
            if any(line.startswith("check:") for line in machine.lines("machine.txt")):
                return True
            time.sleep(0.2)
        said = "\n".join([machine.why(), *machine.lines("monitor.txt")])
        return not re.search("FailEntry|entry fail", said, re.IGNORECASE)
    finally:
        machine.end()


if __name__ == "__main__":
    print(f"runs_machines={'yes' if runs_machines() and runs_whole_machines() else 'no'}")
