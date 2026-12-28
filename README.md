# One virtax machine on two servers

This fork of [virtax](https://github.com/boxd-sh/virtax) lets one virtual machine live on two servers and use the memory of both. Linux, KVM and the system inside the machine stay as they are.

![The same machine of 6,000 MiB is started twice. On one server that has 4,000 MiB for it, it is killed after 35 seconds. On two such servers it grows to 5,732 MiB, runs for seven minutes, crosses 1,146 times between them, checks 660 GiB, and no byte is wrong.](docs/media/grows.gif)

It is for the machine that has outgrown its server on a day when no bigger one is free. What is left over on two servers becomes one machine: a program that needs 6 GB runs on two servers that have 4 GB each to spare.

| Measured on two boxd machines, 28 December 2026 | |
|---|---|
| A 6,000 MiB machine on two servers with 4,000 MiB each for it | ran for 7 minutes, read back 660 GiB, **0 wrong bytes** |
| The same machine with virtax 0.1.24 on one of them | killed after 35 s |
| A language model that fits in neither server | **5.2 tokens a second** on both, 6.3 on one server with room for it, 0.9 on one without |
| One crossing from server to server, median | 4 ms with the language model, 28 ms in the long run |
| virtax's own 317 tests of its machine monitor | all pass with the change |

[virtax's hackathon](https://virtax.dev/hackathon/) judges three things. In short:

1. **[What it does with virtax](#what-it-does-with-virtax).** It changes virtax's own machine monitor, so a machine that `vx` starts can be larger than any server of the cluster. It reuses what virtax already had for moving, pausing and storing machines.
2. **[How hard the problem is](#how-hard-the-problem-is).** The processors, clocks and memory of a running machine change servers up to a few dozen times a second while its disk and network go on. No byte may be wrong, and the machine may not notice.
3. **[How well it is built](#how-well-it-is-built).** It is one module with its own tests, and Linux and KVM need no change. virtax's own tests pass, the runs check every byte that they wrote, and a mistake planted on purpose is found.

Then come the [results](#results), [how to run it](#run-it-yourself), [what is new](#what-is-new-here) and [what it cannot do yet](#what-it-cannot-do-yet).

## How it works

![A drawing. The processors work through memory on server 1. They need memory that lies on server 2, cross to it, and take along only the lines that changed. A packet comes in on server 1, where the network stayed, and they go home.](docs/media/how-it-works.gif)

All of the machine's processors run on one server at a time. Each 2 MiB of its memory belongs to one of the two servers: to the first that the machine touched it on, while that one has room.

When the processors need memory that lies on the other server, the monitor brings those pages to them. If waiting for the pages would take longer than going there, it stops the processors and starts them again on the other side. Pages that both sides need lie on both, and when the processors leave, only the 64-byte lines that changed go along.

Disk and network stay on the server where the machine was started, its home. What the machine asks of them takes the processors home, and so does a packet that comes in. To the machine, a crossing is one instruction that took long. Its kernel is virtax's own guest kernel, unchanged, and does not know of it.

## What it does with virtax

The change is inside `virtax-vmm`, virtax's machine monitor. A machine on two servers is started, watched and stopped by the same orders as any other, and keeps virtax's disks, networks, logs and `exec`. Most of the work is done by parts that virtax already had:

| What virtax has | What it does here |
|---|---|
| The processor state that a live move carries | Goes to the other server at every crossing |
| Pausing and resuming devices | Stops disk and network as the processors leave, and starts them as they come home |
| Copy-on-write volumes from the storage server | Are the machine's disk. The storage server needs no change and never sees the machine's memory |
| Assets, the files that virtax shows to a machine | Are shown on both servers |
| Control plane, worker, storage server and network | Run as they were released. Only the monitor is exchanged |

![A terminal. vx machine create starts a machine of 7.3 GiB on a cluster whose workers have 5.8 GiB each. The monitor's log says that it will live on two servers. The machine writes 6,200 MiB and reads all of it back with nothing wrong.](docs/media/vx.gif)

<sub>A real session on two workers, typed again here with the waits cut. The workers were virtual machines on one server.</sub>

virtax's own command starts such a machine. The two workers of this cluster have 5.8 GiB each, and the machine gets 7.3 GiB. The monitor sees that this is more than its worker has left, and spreads the machine over both. After that `vx machine list`, `exec`, `logs`, `pause`, `resume` and `stop` do what they always do, and the machine runs on while the worker's own program is restarted.

virtax also says no where it has to. Moving, capturing or resizing a machine that is spread is refused with a reason, and the machine runs on.

One part is a stand-in. The released worker reads in `/proc/meminfo` how much memory it has, and has no setting yet for what it may borrow. Here [a small script](tests/told.sh) tells it. The real setting is the next step.

## How hard the problem is

A machine trusts its hardware completely. If one byte of its memory is old, if its clock steps back, or if one interrupt gets lost, its kernel crashes, or its data is wrong and nothing says so. Here the processors change servers a few times a second while the disk and the network keep working. In the long run, each of these could have gone wrong 1,146 times.

![Six seconds of the long run in real time. The processors go to and fro between two lanes, one for each server, 15 times. A word at each stay says why they left: memory, a packet or a device.](docs/media/close-up.gif)

<sub>Six seconds of the long run, as fast as they happened. A block is a stay on one server, a line is a crossing, and the word says what the processors left for.</sub>

**The memory must never disagree.** Keeping two copies of memory the same while both sides write is slow, so here only one side runs. A page that lies on both servers can then change on one side only, and it is enough to send its changes when the processors leave. The monitor compares each such page with what it was at the last crossing and sends the lines that differ. A page that stays the same for 64 crossings is sealed: Linux reports the first write into it, and until then nobody has to look at it. Pages that are missing are noticed through userfaultfd, which hands page faults to an ordinary program, so KVM needs no change. ([`pages.rs`](source/worker/vmm/src/vm/wide/pages.rs))

**The processors must not notice.** Registers, floating point state, timers, pending interrupts and the interrupt controllers go along at every crossing. The time stamp counters of two servers show different values and can run at different speeds, yet the machine's time may never step back. The two monitors keep measuring how far their clocks are apart and set each processor's counter so that it goes on where it was. It was also tried, in emulation, with a second server whose clock ran 1.5% slower. ([`carried.rs`](source/worker/vmm/src/vm/wide/carried.rs), [`link.rs`](source/worker/vmm/src/vm/wide/link.rs))

**The devices have to stand still a good part of the time, and forget nothing.** A packet can come in while the processors are away, and a disk request can be queued at the very moment they leave. The worst bug was here. A busy disk looks at its queue by itself and tells the machine's driver so, and the driver then announces nothing. If the disk was stopped in that state, nobody heard of the next request, and the machine stood still for 2 to 26 seconds until something else came in. Now such a driver is made to announce its requests again before the processors go. With that, reading the language model into memory takes about 10 seconds. Before, it took 87. ([`virtio/mod.rs`](source/worker/vmm/src/vm/virtio/mod.rs))

**Going costs time, and so does waiting.** Bringing one page takes about 0.3 ms and a crossing takes 4 to 28 ms, so a wrong guess is expensive either way. The processors go at once when all of them work through memory that lies over there. Otherwise they go when they have waited for as long as the way there and back takes. When a trip was in vain, the next one has to wait longer. With several processors a trip can help one and stop the others. Weighing that took a language model on four processors from as little as 1 token a second to 12. ([`hunger.rs`](source/worker/vmm/src/vm/wide/hunger.rs))

**A lost server must end it cleanly.** The machine needs both servers, so it ends when either is lost. If the lending program dies, that is reported at once, and if the cable is cut, after ten seconds of silence. virtax then says that the machine's two servers lost each other, and the monitor itself runs on.

## How well it is built

The new code is a module of its own in virtax's monitor, with 3,856 lines and 832 lines of tests. 13 of virtax's own files gain about 500 lines, where the monitor has to ask the module. There is no new dependency. A machine that is not spread runs as before: all 317 of virtax's own tests of the monitor pass, on real KVM.

| File in [`worker/vmm/src/vm/wide`](source/worker/vmm/src/vm/wide) | Lines | What it is for |
|---|---|---|
| [`pages.rs`](source/worker/vmm/src/vm/wide/pages.rs) | 1,441 | Which server holds a page, and what goes along at a crossing |
| [`mod.rs`](source/worker/vmm/src/vm/wide/mod.rs) | 1,315 | The crossing, as each side goes through it |
| [`served.rs`](source/worker/vmm/src/vm/wide/served.rs) | 627 | virtax's volumes as the disk of such a machine |
| [`lend.rs`](source/worker/vmm/src/vm/wide/lend.rs) | 367 | The server that lends |
| [`link.rs`](source/worker/vmm/src/vm/wide/link.rs) | 360 | What the two servers say to each other |
| [`carried.rs`](source/worker/vmm/src/vm/wide/carried.rs) | 353 | Processors, interrupt controllers and clocks |
| [`hunger.rs`](source/worker/vmm/src/vm/wide/hunger.rs) | 225 | When the processors go |

The change came in 11 [commits](https://github.com/kartikangiras/virtax-two-servers/commits/two-servers). Each of them builds without a warning and is formatted.

The most important test runs a whole machine in miniature. It works through its memory, jumps about in it, lets devices write and crosses at random: 1.6 million steps and 22,734 crossings, and at every step it compares the page it reads with what was written there last. A test like this is worth something only if it can fail. So a mistake was planted that leaves the changes of one page in 4,096 behind, and it was found after 567 crossings.

<details>
<summary>Try it: the test, and the mistake that it has to find</summary>

```sh
export PATH=$PWD/two-servers/try/.built/zig:$PATH    # what build.sh fetched, see below
cargo test --release -p virtax-vmm --lib wide::pages

# the mistake: the changes of one page in 4,096 stay behind
sed -i 's/for both in lock(part).iter_mut() {/&\n if both.page % 4096 == 7 { continue; }/' worker/vmm/src/vm/wide/pages.rs
cargo test --release -p virtax-vmm --lib wide::pages
git checkout worker/vmm/src/vm/wide/pages.rs
```

</details>

Real runs are checked the same way. A program inside the machine fills its memory with numbers that follow from each page's place and age, writes files through to its disk and answers over the network, all at once, and checks every byte that it wrote. These were the harder cases:

| Case | What was done | What came of it |
|---|---|---|
| Packets without a pause | 54,099 answers in 40 s, 2.7 GiB both ways, while memory was filled and checked | 0 wrong bytes in 2,486 crossings |
| Little memory at home | Server 1 held only 250 MiB of 1,000, so most work was far from disk and network | 0 wrong bytes in 364 crossings |
| Four processors | With a disk that never rests | 0 wrong bytes in 582 crossings |
| A pause | Paused while it was spread, resumed 3 s later | Paused in 1.3 ms, 0 wrong bytes |
| A restart | The system inside restarted itself and was spread again | 0 wrong bytes before and after |
| A server is killed | The lending program was killed in the middle of the work | Reported at once |
| The cable is cut | Nothing passed between the two any more | Reported after 9 s |
| Another clock, in emulation | Server 2's clock ran 1.5% slower, with a volume of the storage server as the disk | 0 wrong bytes in 322 crossings |

What the programs printed is in [`results`](results).

## Results

![Tokens of a language model appear as squares for ten seconds in real time. One server with room for the model writes 6.3 tokens a second, two servers with 2,000 MiB each write 5.2, and one server with 2,000 MiB that reads the model from its disk writes 0.9.](docs/media/language-model.gif)

A language model is a hard case for a machine that is spread, because it reads all of its memory for every token. This one is Qwen3 with 4 billion parameters, 2.3 GiB, in a machine of 3,000 MiB. On two servers that have 2,000 MiB each for it, it makes one round trip for each token and keeps 83% of its speed.

| Processors | One server with room for all of it | Two servers | Speed kept |
|---|---|---|---|
| 1 | 6.3 tokens a second | 5.2 | 83% |
| 2 | 10.9 | 7.1 | 65% |
| 4, on two halves of one server | 20.6 | 12.0 | 58% |

With only one server of 2,000 MiB, that machine is killed. A smaller machine lives there, but it reads the model from its disk again and again and writes 0.9 tokens a second.

The long run at the top of this page did more than fill memory. Two processors read 5,400 MiB back and wrote it anew in 114 rounds, 568 MiB went to the disk and back, and 784 requests of all lengths came in over the network. Half of the answers were back within 16 ms, and no connection broke.

Server 1 was a [boxd](https://boxd.sh) machine with 16 virtual processors and 32 GB, server 2 one with 2 and 8 GB, 0.5 ms and 10 Gbit/s apart. What each gave to the machine was limited with control groups. boxd's machines are virtual themselves, so all of this ran in virtualization within virtualization. The speeds compare one server with two, and are no benchmark of virtax or boxd.

## Run it yourself

One Linux server is enough to see it. The demo splits it into two, each with half of the processors, a memory limit and a network of its own, and starts the same machine first on one of them and then on both.

It needs x86-64, `/dev/kvm`, 8 GB of memory, Linux 6.17 or later as virtax does, and [Rust](https://rustup.rs). On Ubuntu 24.04:

```sh
sudo apt install build-essential busybox-static curl git iproute2 python3 xz-utils \
    linux-headers-$(uname -r)
git clone -b two-servers https://github.com/kartikangiras/virtax-two-servers
cd virtax-two-servers/two-servers/try
./build.sh       # once, five minutes or so; it installs nothing
sudo ./run.py    # one minute
```

This is what it says, here on a boxd machine with 16 processors:

```text
A machine of 1500 MiB with 2 processors fills 1300 MiB of its memory and checks it,
while it writes to its disk and answers over the network. Each server has 1100 MiB for it.

On one server:
     3 s   up, Linux 6.18.66, 2 processors, 1429 MiB of memory
     5 s   258 MiB filled, 0 checked
    10 s   877 MiB filled, 0 checked
    10 s   killed: server 1 has no memory left for it

On two servers:
     3 s   up, Linux 6.18.66, 2 processors, 1429 MiB of memory
     5 s   261 MiB filled, 0 checked, 338 MiB on server 1 and 0 on server 2, 0 crossings
    10 s   843 MiB filled, 0 checked, 800 MiB on server 1 and 136 on server 2, 27 crossings
    15 s   1300 MiB filled, 2259 checked, 800 MiB on server 1 and 648 on server 2, 170 crossings
    ...
    45 s   1300 MiB filled, 196905 checked, 800 MiB on server 1 and 652 on server 2, 815 crossings

  memory     1300 MiB filled, then read back and written anew: 216335 MiB checked
  disk       88 MiB written, dropped from memory and read back
  network    204 answers of 13241 KiB in all, 0 broken connections
  crossings  860, half of them within 7.8 ms
  most used  1066 MiB of server 1, 917 MiB of server 2
  wrong      0 bytes
```

It can be made as large as the long run, and then takes eight minutes. Two such halves of one server are closer together than two real ones, so the machine crossed 6,104 times here, checked 2.5 TiB, and no byte was wrong:

```sh
sudo ./run.py --machine 6000 --fill 5400 --server 4000 --home 3400 --seconds 420
```

**On two real servers**, one of them lends. Both programs run as root, and the address has to be on a private network, because what goes between the two is neither encrypted nor signed:

```sh
virtax-vmm --lend 10.0.0.2:7700 --lend-mib 3400
```

The other one is the machine's home. `VIRTAX_WIDE` names the lender and says how many MiB of the machine each server holds at most:

```sh
virtax-vmm --orders /tmp/m.sock --assets /tmp/m-assets &
VIRTAX_WIDE=10.0.0.2:7700,3400,3400 wide-try /tmp/m.sock bzImage disk.img tap0 10.77.0.2 \
    2 6000 600 address=10.77.0.2 fill=5400 seconds=420
```

The two programs, the kernel and the disk are in `try/.built` after `build.sh`, and `tap0` is a network device with the address `10.77.0.1/24`, made as in [`run.py`](tests/run.py).

**With `vx`**, exchange the worker's `virtax-vmm` for this one, have another server lend as above, and give the worker's service `VIRTAX_BORROW=10.0.0.2:7700,4600`: the lender, and how much it lends. A machine that is larger than what the worker has left is then spread. Until the worker has a setting of its own for this, [`told.sh`](tests/told.sh) has to tell it of the lent memory.

## What is new here

All of this was made during the hackathon: [the commits on this branch](https://github.com/kartikangiras/virtax-two-servers/compare/main...two-servers) after virtax 0.1.24, and this folder. Apart from virtax itself, no older code is in it.

The idea itself is older. [TidalScale](https://www.nextplatform.com/2017/10/25/dream-software-shared-memory-clusters/) sold it, on a hypervisor of its own that ran on the bare servers. [GiantVM](https://giantvm.github.io) does it with QEMU and [changes to KVM](https://lwn.net/Articles/1076634/). [FragVisor](https://doi.org/10.1145/3552326.3587452) lends processors and memory between servers that run its own Linux. All three need their own hypervisor or their own kernel on every server. This one is an ordinary process on an ordinary Linux, inside a platform that already moves machines, serves their disks and connects them.

## What it cannot do yet

- **Many processors.** All processors of a machine cross together, so it suffers when they work in different places.
- **Losing a server.** The machine lives on both, so it ends when either one dies.
- **Moving, saving and resizing.** A machine that is spread can do none of these. virtax refuses them.
- **An open network.** The two servers need a private link.
- **Other processors.** It runs on x86-64 only. virtax itself also runs on arm64.
- **More than two servers.** There is one home and one lender, and both are chosen as the machine starts.
- **Room for the monitor.** Beside its part of the machine, each server needs memory for the monitor itself: about 200 MiB in the demo and 400 MiB in the long run. On a small server the monitor does not keep that much free by itself yet, so `VIRTAX_BORROW` takes a third number: the most that the machine's own server gives.

## Licence

virtax's licences hold for this fork as they do for virtax: see [LICENSE](../LICENSE). This is an entry to virtax's hackathon, and it is not made or checked by boxd.
