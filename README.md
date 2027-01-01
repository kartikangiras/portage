# Portage for virtax

**A virtual machine bigger than its server.** Portage lets one [virtax](https://github.com/boxd-sh/virtax) machine live on several servers and use the memory of all of them. It can grow onto another server while it runs, and when that server dies, it goes on. One line in the cluster file turns it on, and `vx` starts such a machine like any other. Linux, KVM and the system inside the machine stay as they are.

**[The website](https://kartikangiras.github.io/portage/)** has this recording to play and to pull back and forth, a thousand lost servers to point at, and the mistakes that the tests find. **[The film](https://kartikangiras.github.io/portage/media/portage.mp4)** of under three minutes shows three terminals of 1 January as they ran: virtax refuses the machine, one line later it makes it, and a language model answers in it while the other server's lending program is killed.

![The memory of two servers as squares, and below them the transactions a second of one PostgreSQL. It fills server 1, is given more memory as it runs, and grows onto server 2 until it holds 191 million accounts. Then server 2 is switched off: what it had shows on the disk of server 1, and the transactions go on. The server comes back and has its part again. At the end it says 6,204,945 transactions, 6 audits balance, 0 failed, 0 restarts.](docs/media/bank.gif)

This is one PostgreSQL that was started once, on two [boxd](https://boxd.sh) machines on 1 January. It opens a bank with 60 million accounts in a machine of 12 GiB, and two clients begin to move money. When no memory is left, `vx machine resize` makes it a machine of 33.5 GiB. Its server has 31.4, so it grows onto a second one while the clients go on, until it holds 191 million accounts. Then boxd switches the second server off, with 4.2 GiB of the database on it. The database goes on, because the first server's disk has every page that was over there, up to the last moment. Two minutes later the server is started again and takes its part back. At the end there are 6,204,945 transactions, two connections that never broke, and six audits of all accounts in which the books balanced. ([More on this run](#a-server-that-is-switched-off))

In a portage, people carry a boat over land to the next water. Here the processors are carried from server to server, to where the memory is that they work on.

It is for the machine that has outgrown its server on a day when no bigger one is free. In the longest run here, PostgreSQL held 197 million accounts in memory, 31.5 GiB of them, and the larger of the two servers has 31.4 GiB in all. It worked on both for an hour. After every three minutes of transactions an audit read all of the accounts, and the books balanced every time.

| Measured on boxd machines, 28 December 2026 to 1 January 2027 | |
|---|---|
| A database of 31.5 GiB on servers of 31.4 and 7.8 GiB | 6,169,068 transactions in an hour, 16 audits of all accounts, **0 wrong** |
| The same machine without that line in the cluster file | refused by virtax: "no worker has room for the machine" |
| Its transactions a second, between the audits | **2,900 to 3,600** on two servers, 2,285 in the hour-long run of 29 December; 5,517 on one server with a smaller database that fits |
| A language model that fits in neither server | **5.2 tokens a second** on both, 6.3 on one server with room for it, 0.9 on one without |
| A language model of 30 GiB on servers of 31.4 and 7.8 GiB | **4.0 to 4.8 tokens a second** once it is warm, 2.8 in its first answer |
| A language model of 59 GiB on three servers of 32 GiB | **1.0 to 1.1 tokens a second** once it is warm, 0.2 to 0.5 on one such server alone, which reads it from its disk |
| A machine that writes all of its memory and checks every byte | 660 GiB read back in 7 minutes, **0 wrong bytes**, before the home kept a copy ([less now](#what-it-cannot-do-yet)) |
| A server that boxd switches off in the middle of that model's answer | the answer goes on after 8.6 seconds from the home's disk and is whole, **every token**; the model's SHA-256 is right |
| A server switched off under a database that grew from 12 to 33.5 GiB as it ran | 6,204,945 transactions of two clients that never lost their connection, 6 audits, one of them begun while the server was off, **0 wrong** |
| A lending server that is lost at a random moment, 1,000 times | **0 wrong bytes**, 0 broken connections |
| The lending program killed in the middle of an answer, [recorded as it ran](results/a-run-recorded-as-it-ran.txt) | the answer goes on from the home's disk; the server lends again by itself after 29 seconds and has its 4,536 MiB back after 25 more; every token, and the model's SHA-256 is right |
| The same in public, on [GitHub's servers](https://github.com/kartikangiras/portage/actions/workflows/proof.yml), with every change | 4,250 servers lost and 696 GiB checked in [one run](https://github.com/kartikangiras/portage/actions/runs/53033703771), **0 wrong bytes**. The run after it has [three red jobs](#what-it-cannot-do-yet), and no wrong byte either |
| Every order in which things can happen to a page, on two servers and on three | 34.1 million states walked through, 23 of 23 planted mistakes found |
| virtax's own tests of its machine monitor | all 326 pass with the change |

[virtax's hackathon](https://virtax.dev/hackathon/) judges three things. In short:

1. **[What it does with virtax](#what-it-does-with-virtax).** It changes virtax's own machine monitor and worker, so a machine that `vx` starts can be larger than any server of the cluster. It reuses what virtax already had for moving, pausing and storing machines.
2. **[How hard the problem is](#how-hard-the-problem-is).** The processors, clocks and memory of a running machine change servers up to a few dozen times a second while its disk and network go on, and any server but the first may vanish at any moment. No byte may be wrong, and the machine may not notice.
3. **[How well it is built](#how-well-it-is-built).** It is one module with its own tests, and Linux and KVM need no change. A program walks through every order of events and finds each mistake that is planted, [GitHub's servers](https://github.com/kartikangiras/portage/actions/workflows/proof.yml) lose servers in public with every change, and virtax's own tests pass.

Then come the [results](#results), [how to run it](#run-it-yourself), [what is new](#what-is-new-here) and [what it cannot do yet](#what-it-cannot-do-yet).

## How it works

![A drawing. The processors work through memory on server 1. They need memory that lies on server 2, cross to it, and take along only the lines that changed. A packet comes in on server 1, where the network stayed, and they go home.](docs/media/how-it-works.gif)

All of the machine's processors run on one server at a time. The machine starts on one of them, its home, and the others lend it memory. Every 4 KiB page belongs to one of the servers. One that is needed at home again and again becomes the home's, and one that nothing used for long goes away in exchange.

When the processors need memory that lies on the other server, the monitor brings those pages to them. If waiting for the pages would take longer than going there, it stops the processors and starts them again on the other side. Pages that both sides need lie on both, and when the processors leave, only the 64-byte lines that changed go along.

![A square for each MiB. 883 black ones are what would have to be fetched for one token, in 0.74 seconds. Beside them are one and a third orange ones: what the processors carry on their way there and back, in 0.007 seconds.](docs/media/why.png)

Going there pays because the memory is so much larger than what the processors carry. A language model reads all of itself for every token, and in the run [below](#a-language-model) at least 883 MiB of it lay on server 2. At 10 Gbit/s it takes 0.74 s to fetch them, so a machine that swapped to the other server's memory could not write even 1.4 tokens a second. The processors take 1.3 MiB there and back, in about 7 ms, and the model writes 5.2.

Disk and network stay on the server where the machine was started, its home. What the machine asks of them takes the processors home, and so does a packet that comes in. To the machine, a crossing is one instruction that took long. Its kernel is virtax's own guest kernel, unchanged, and does not know of it. [How it works, in detail](docs/design.md), goes through every step.

## What it does with virtax

The change is in three of virtax's own programs. The machine monitor, `virtax-vmm`, lets a machine live on several servers. The worker starts one that way when it has to, and the installer takes one new line:

```toml
[[worker]]
name = "worker-1"
ssh = "ubuntu@10.0.0.11"
at = "10.0.0.11"
lend = { to = "worker-0", memory = "24GiB" }
```

`virtax-install up` rolls it out like any other change. From then on virtax counts that memory as worker-0's: here `vx node get` said 35.1 GiB of a server that has 31.4. Several workers may lend to the same one. A machine that fits its server lives there whole, as before. One that does not is spread, and nobody has to ask for it. `vx machine resize` gives a running machine more than its server has.

![A terminal. vx refuses a machine of 33.5 GiB, for server 1 has 31.4. One line is added to the cluster file and rolled out, vx node get says 35.1 GiB, and the same machine runs.](docs/media/vx.gif)

<sub>A real session on the two boxd machines, typed again here. The waits and some lines are cut, and the servers' names and addresses are replaced; [here](results/vx-session.txt) is all of it.</sub>

After that `vx machine list`, `exec`, `logs`, `pause`, `resume` and `stop` do what they always do. Most of the work is done by parts that virtax already had:

| What virtax has | What it does here |
|---|---|
| The processor state that a live move carries | Goes to the other server at every crossing |
| Pausing and resuming devices | Stops disk and network as the processors leave, and starts them as they come home |
| The cluster's node key | Has the two servers prove to each other, as they connect, that they belong together |
| Copy-on-write volumes from the storage server | Are the machine's disk. The storage server needs no change and never sees the machine's memory |
| Assets, the files that virtax shows to a machine | Are shown on both servers |
| Monitors that outlive their worker | The lending one does too, so the worker's own program can be restarted on either server while the machine runs |
| Control plane, storage server and network | Run as they were released |

virtax also says no where it has to. Moving or capturing a machine that is spread is refused with a reason, and the machine runs on. A machine that even all servers together cannot hold is refused before it starts, and so is any other one beside a machine that was given all that was left.

## How hard the problem is

A machine trusts its hardware completely. If one byte of its memory is old, if its clock steps back, or if one interrupt gets lost, its kernel crashes, or its data is wrong and nothing says so. Here the processors change servers a few times a second while the disk and the network keep working. In the hour of the database, each of these could have gone wrong 3,150 times.

![Six seconds of the long run in real time. The processors go to and fro between two lanes, one for each server, 15 times. A word at each stay says why they left: memory, a packet or a device.](docs/media/close-up.gif)

<sub>Six seconds of the long run, as fast as they happened. A block is a stay on one server, a line is a crossing, and the word says what the processors left for.</sub>

**The memory must never disagree.** Keeping two copies of memory the same while both sides write is slow, so here only one side runs. A page that lies on both servers can then change on one side only, and it is enough to send its changes when the processors leave. The monitor compares each such page with what it was at the last crossing and sends the lines that differ. A page that stays the same for 64 crossings is sealed: Linux reports the first write into it, and until then nobody has to look at it. Pages that are missing are noticed through userfaultfd, which hands page faults to an ordinary program, so KVM needs no change. ([`pages.rs`](source/worker/vmm/src/vm/portage/pages.rs))

**The processors must not notice.** Registers, floating point state, timers, pending interrupts and the interrupt controllers go along at every crossing. The time stamp counters of two servers show different values and can run at different speeds, yet the machine's time may never step back. The two monitors keep measuring how far their clocks are apart and set each processor's counter so that it goes on where it was. It was also tried, in emulation, with a second server whose clock ran 1.5% slower. ([`carried.rs`](source/worker/vmm/src/vm/portage/carried.rs), [`link.rs`](source/worker/vmm/src/vm/portage/link.rs))

**The devices have to stand still a good part of the time, and forget nothing.** A packet can come in while the processors are away, and a disk request can be queued at the very moment they leave. The worst bug was here. A busy disk looks at its queue by itself and tells the machine's driver so, and the driver then announces nothing. If the disk was stopped in that state, nobody heard of the next request, and the machine stood still for 2 to 26 seconds until something else came in. Now such a driver is made to announce its requests again before the processors go. With that, reading the language model into memory takes about 10 seconds. Before, it took 87. ([`monitor.patch`](patches/monitor.patch))

**Going costs time, and so does waiting.** Bringing one page takes about 0.2 ms and a crossing takes 4 to 28 ms, so a wrong guess is expensive either way. The processors go at once when all of them work through memory that lies over there. Otherwise they go when they have waited for as long as the way there and back takes. When a trip was in vain, the next one has to wait longer. With several processors a trip can help one and stop the others. Weighing that took a language model on four processors from as little as 1 token a second to 12. The database asked for more. It picks its accounts at random, so its processors wait on either server. The first rule kept them too long on the one that holds less, fetched each block in two halves, and took what an audit had read through for work long after it. Now each server tells the other how much they waited there, they stay where they wait for less, and a trip in vain wipes out what spoke for it. That took the database from 1,270 transactions a second to 2,285. A database asks for single pages all over its memory, and while a machine does that, its processors now stay on the server that has most of it. That took it to about 3,300. ([`hunger.rs`](source/worker/vmm/src/vm/portage/hunger.rs))

**A server can die at any moment.** The home keeps a file with all that the others have, as it was when the processors last came home, which they do every two seconds at least. If a server dies while they are there, they go on from where they left home. Nobody outside saw the time in between, because the disk and the network only ever work at home. So all that a lending server says of a stay is taken in at once or not at all, and no lock may be held while anything waits for a page of a server that is gone. The first version did that, and in the first long run three machines of four came to a stop. A server that is back is taken in again by itself. ([`side.rs`](source/worker/vmm/src/vm/portage/side.rs), [`keeper.rs`](source/worker/vmm/src/vm/portage/keeper.rs))

## How well it is built

The new code is a module of its own in virtax's monitor, with 8,500 lines and 2,600 lines of tests, and a smaller one in the worker, with 340 and 140. 63 of virtax's own files gain about 1,000 lines, where something has to ask the two. A machine that fits its server runs as before: all 326 of virtax's own tests of the monitor pass, on real KVM, and so do the 1,097 of the worker and the 362 of the installer.

| File in [`worker/vmm/src/vm/portage`](source/worker/vmm/src/vm/portage) | Lines | What it is for |
|---|---|---|
| [`pages.rs`](source/worker/vmm/src/vm/portage/pages.rs) | 2,187 | Which server has a page, and what goes along at a crossing |
| [`busy.rs`](source/worker/vmm/src/vm/portage/pages/busy.rs) | 527 | Which pages the machine uses, and which can change places |
| [`side.rs`](source/worker/vmm/src/vm/portage/side.rs) | 1,809 | The crossing, as each side goes through it, and a server that is lost in the middle of it |
| [`home.rs`](source/worker/vmm/src/vm/portage/home.rs) | 754 | What the home does beside: it finds the others, gives one up and takes it back |
| [`lend.rs`](source/worker/vmm/src/vm/portage/lend.rs) | 571 | The server that lends |
| [`link.rs`](source/worker/vmm/src/vm/portage/link.rs) | 562 | What the servers say to each other |
| [`served.rs`](source/worker/vmm/src/vm/portage/served.rs) | 484 | virtax's volumes as the disk of such a machine |
| [`keeper.rs`](source/worker/vmm/src/vm/portage/keeper.rs) | 406 | The copy, on the home's disk, of what the others have |
| [`mod.rs`](source/worker/vmm/src/vm/portage/mod.rs) | 438 | Where the parts come together |
| [`carried.rs`](source/worker/vmm/src/vm/portage/carried.rs) | 369 | Processors, interrupt controllers and clocks |
| [`hunger.rs`](source/worker/vmm/src/vm/portage/hunger.rs) | 366 | When the processors go, and when they stay |
| [`proof.rs`](source/worker/vmm/src/proof.rs), beside it | 126 | How two servers prove that they are of one cluster |
| [`lent.rs`](source/worker/bin/src/lent.rs), in the worker | 339 | What a worker lends and borrows, and how much memory that leaves its machines |

What it adds to virtax is in [`source`](source), and what it changes of virtax's own files in [`patches`](patches). The [commits](https://github.com/kartikangiras/portage/commits/main) go through it step by step, from the first day on.

The most important test runs a whole machine in miniature. It works through its memory, jumps about in it, lets devices write and crosses at random: 1.6 million steps and 22,697 crossings, and at every step it compares the page it reads with what was written there last. A test like this is worth something only if it can fail. So a mistake was planted that leaves the changes of one page in 4,096 behind, and it was found after 180 crossings.

<details>
<summary>Try it: the test, and the mistake that it has to find</summary>

```sh
cd tests && ./build.sh && cd .built/virtax           # virtax with Portage in it, see "Run it yourself"
export PATH=$PWD/../zig:$PATH
cargo test --release -p virtax-vmm --lib portage::pages

# the mistake: the changes of one page in 4,096 stay behind
sed -i 's/for both in lock(part).iter_mut() {/&\n if both.page % 4096 == 7 { continue; }/' worker/vmm/src/vm/portage/pages.rs
cargo test --release -p virtax-vmm --lib portage::pages
rm ../portage        # has build.sh begin anew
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
| A server is lost, again and again | Its program killed, all of it frozen, its cable pulled, or both at once, 1,000 times at random moments, also before it has back all that it had | 0 wrong bytes, 0 broken connections. It went on 0.04 s after a killed program and 1.7 s after a silent server, half of the time |
| Another clock, in emulation | Server 2's clock ran 1.5% slower, with a volume of the storage server as the disk | 0 wrong bytes in 322 crossings |

The first three ran again on the 29th: 0 wrong bytes. The lost servers are of the 30th. What the programs printed is in [`results`](results), and the runs of the 30th come there with the last ones.

**In public, with every change.** GitHub's servers build each commit and run it on machines that are not mine: one machine on three servers that no two of them could hold, on 20 hosts, and a server lost 250 times, on 20 more. [The run of 1 January](https://github.com/kartikangiras/portage/actions/runs/53033703771) checked 696 GiB of memory on the 16 hosts that took part, with 0 wrong bytes, and lost 4,250 servers on 17, with 0 wrong bytes. The hosts that are missing are of the kind that [refuses such a machine](#what-it-cannot-do-yet), and each run says which they were.

These tests found a fault that my own servers never showed. About one run in six read zeros where it had written numbers. GitHub's hosts were the only place where it happened, so the servers were made to compare, at every crossing, each page that two of them both had. That showed it: every server that lends had the machine's first 2,048 pages lying empty in its memory before the machine ever came, and its table said that they lay at home. A server now looks for such pages when the processors first come to it, and gives them back before they run. A test plants 3,000 of them on purpose and has to end without a wrong byte. Who puts them there on GitHub's hosts is [not found yet](#what-it-cannot-do-yet). [The design page](docs/design.md#what-is-checked-and-how) has the details.

## Results

### A database

PostgreSQL 17 runs from its official image in one machine of 33.5 GiB with two processors, and all of its data is in memory. [`postgres.sh`](cluster/postgres.sh) loads 197 million accounts, 31.5 GiB, in 11 minutes, and then runs PostgreSQL's own benchmark, pgbench, for an hour. Each transaction moves money: it changes an account, a teller and a branch, and notes that in a history, which brought the data to 31.8 GiB by the end. The accounts are picked at random from all of the memory, so this is a hard case too.

![The memory of two servers as squares. PostgreSQL loads 197 million accounts: server 1 fills up, and the database grows on into server 2. Then it works for an hour. Below, a strip says on which server the machine's processors were. At the end it says 6,169,068 transactions, 16 audits, nothing wrong.](docs/media/books.gif)

An audit is one query over everything. What all accounts hold has to be what all tellers hold, what all branches hold, and what the history adds up to. One wrong or lost byte in a balance would show, and one in any other place would break the checksum that each page has. After the hour, PostgreSQL's own tools went through every page and through the index once more.

| | Two servers, neither of which can hold it | One server, with a smaller one that fits |
|---|---|---|
| Database in memory | 31.5 GiB | 9.6 GiB |
| Transactions a second, between the audits | 2,285 | 5,517 |
| One transaction, on average | 0.88 ms | 0.36 ms |
| An audit of all accounts | 72 s for 197 million | 5 s for 60 million |
| Crossings | 3,150 | none |
| Audits that found something wrong | 0 of 16 | 0 of 4 |

Against the smaller database on one server, the transactions keep 41% of their speed. About one account in six lies on the other server, and for each of those either its page has to come or the processors have to go.

**Faster since.** That hour is from 29 December. On 1 January the same database, with the same 197 million accounts on the same two servers, ran three rounds of three minutes with the code as it is now. They made 2,868, 3,360 and 3,589 transactions a second, 1,767,491 in all, and the four audits around them balanced. That morning, before the change, six such rounds in three runs had made 2,617, 2,561 and 2,302, then 2,239 and 3,158, then 2,868. What changed is where the processors stay. A database asks for one or two pages at a time from all over its memory, and while a machine does that, they now stay on the server that has most of it: 94, 99 and 99% of the three rounds at home, where it had been as little as 77%. The first round of a run gained nothing. Each server has to see about a thousand such questions before it takes the machine for one of that kind. With a look at only the last 64 the first round made 3,707 in an earlier try. But on the recorded questions of the language model below, so short a look takes it for a database up to 8% of the time, and the long one never does. ([How](docs/design.md#when-the-processors-go))

Being able to spread costs nothing while a machine fits. The same machine of 33.5 GiB with a database of 60 million accounts, all of it at home, made 6,391 and 6,464 transactions a second. Against that, the database that needs both servers keeps 45 to 56% of the speed.

One of that morning's runs met a real fault. The disk of the home's boxd machine stood still for 3.5 seconds, the home took the other server for lost, and the database went on with the copy on the home's disk. The home then took the other server back by itself, which had its 5,238 MiB again after 71 seconds, and all five audits of that run balanced.

### A language model

![Tokens of a language model appear as squares for ten seconds in real time. One server with room for the model writes 6.3 tokens a second, two servers with 2,000 MiB each write 5.2, and one server with 2,000 MiB that reads the model from its disk writes 0.9.](docs/media/language-model.gif)

It reads all of its memory for every token. This one is Qwen3 with 4 billion parameters, 2.3 GiB, in a machine of 3,000 MiB. On two servers that have 2,000 MiB each for it, it makes one round trip for each token and keeps 73 to 83% of its speed.

| Processors | One server with room for all of it | Two servers | Speed kept |
|---|---|---|---|
| 1, on the 28th | 6.3 tokens a second | 5.2 | 83% |
| 1, on the 29th | 7.4 | 5.4 | 73% |
| 2 | 10.9 | 7.1 | 65% |
| 4, on two halves of one server | 20.6 | 12.0 | 58% |

Server 1 was faster on the 29th, and the machine on both gained less from that, for nearly half of its work is on server 2. That day two processors wrote 9.0 tokens a second on the two servers, and four wrote 15.9 on the two halves, without a run beside them to compare.

**A model that no server here can hold.** Qwen3 with 30 billion parameters is 30.3 GiB at 8 bits. It runs in a machine of 33.5 GiB with two processors, on boxd machines of 31.4 and 7.8 GiB, and answers three questions twice with 200 tokens each. On 1 January, with the code as it is now, it wrote 2.8, 3.8 and 3.7 tokens a second, and then 4.0, 4.6 and 4.8. The first answer is slow, because the servers still learn where the processors work and which pages belong where. On 30 December an earlier build wrote 2.4, 4.9 and 6.0, and then 5.7, 6.5 and 6.7. The day after, a setting that saved the monitor some memory cost this model more than half of that speed, and nothing but measuring it again showed that ([what it was](docs/design.md#how-a-page-comes)). With the setting put right it is back at 4.8, and where the rest went is not found yet. No boxd machine is large enough to hold this model alone, so there is no run on one server to compare with. The file's SHA-256 was still right at the end.

**A model twice as large as any server.** gpt-oss-120b is 59.0 GiB. On 31 December it ran in one machine of 64 GiB with two processors, on three boxd machines of 32 GiB that stand on three hosts. One was the home, and the two others lent 26 and 24 GiB. The model was loaded in 35 minutes and answered three questions twice, with 200, 165 and 11 tokens. It wrote 0.6, 0.8 and 0.7 tokens a second, and then 1.0, 1.0 and 1.1. In that hour the network between the hosts stood still three times, for 1 to 3 seconds, and no server was given up. The file's SHA-256 was right at the end.

One of these servers alone can only read the model from its disk, again and again, for only half of it fits into its memory. There llama.cpp ran on the server itself, without a machine around it. With the same two threads it wrote 0.5 tokens a second in its first answer and 0.2 in its second, and with all eight of its processors 0.2 in both. What both printed is in [`results/big-model.txt`](results/big-model.txt).

| gpt-oss-120b, 59.0 GiB | Tokens a second |
|---|---|
| One machine of 64 GiB on three servers of 32 GiB, two processors | 0.6, 0.8, 0.7, then **1.0, 1.0, 1.1** |
| One server of 32 GiB that reads the model from its disk, two threads | 0.5, then 0.2 |
| The same server, eight threads | 0.2, then 0.2 |

Four tries came before that one, and three things changed. That day the network between boxd's hosts paused for one to three seconds about every twenty minutes. A home that waits 1.5 seconds for a silent server then gives up both of the others, so how long it waits can now be set with `VIRTAX_PORTAGE_PATIENCE` in the worker's environment, and here it was 8 seconds. Memory was lent by both servers in turn, a few GiB each, so every layer of the model lay on both of them and the model wrote 0.2 tokens a second. Now one lending server is full before the next one begins. With eight processors the model could not be used. They cross only together and seldom all wait at once, so they stayed at home and fetched the model page by page. Asking ahead for what the processors had needed on a server before was tried as well. It made the model slower and filled the home beyond its share, so it was taken out again.

A token still takes about five crossings, and most of its time goes into the pages of the model's own working memory, which have to come along each time. No boxd machine can hold this model alone, so there is no run on one server with room for it to compare with.

With only one server of 2,000 MiB, that machine is killed. A smaller machine lives there, but it reads the model from its disk again and again and writes 0.9 tokens a second.

### A server that is switched off

Both runs are from 1 January. Server 1 had a third boxd machine beside it, with 2 processors and 8 GB on another host, 0.6 ms away, which lent 5,888 MiB. `boxd machine stop` takes such a machine away within 24 ms, as a power cut would. The home waited four seconds for a silent server here and not 1.5, since boxd's network pauses now and then.

**In the middle of an answer.** The model of 30 GiB was 8 seconds and 21 tokens into its fifth answer when the server went, with 4,439 MiB of the machine on it. No token came for 8.6 seconds: four until the home gave the server up, and the rest until the next token's pages had come from the home's disk. Then the answer went on at 0.3 tokens a second, 32 tokens in 112 seconds. The model reads all of itself for every token, and what had been on the lost server now came from the disk each time. The server was started again 80 seconds after the cut, lent again 36 seconds later, and had 4,261 MiB again after another 26. The rest of the answer came at 1.4 tokens a second and the next answer at 1.8. All 200 tokens of the answer were written, and the model's SHA-256 was right at the end. This pair of servers is slower than the one above: before the cut the answers came at 1.9 to 2.4 tokens a second.

**Under a bank that had outgrown its server.** [`bank.sh`](cluster/bank.sh) opens a bank with 60 million accounts in a machine of 12 GiB, and two clients move money over connections that stay open to the end. At 403 seconds `vx machine resize` made it a machine of 33.5 GiB, which no server there can hold, and new accounts were opened until it was full: 191 million, 31.4 GiB. The clients made about 4,000 transactions a second while the bank fitted into server 1, and 2,700 once it lay on both. Then the other server was switched off with 4,290 MiB of the machine on it. The home gave it up 4.5 seconds later, and the clients went on at about 2,000 a second. An audit of all 191 million accounts began 40 seconds after the cut, ran for most of its 161 seconds without the server, and balanced. Two minutes after the cut the server was started again.

**Recorded as it ran.** On the evening of 1 January terminals on the usual two servers were recorded, every byte with its time; the recordings are in [`results/real-run`](results/real-run), with the scripts that made them, and [the film](https://kartikangiras.github.io/portage/media/portage.mp4) shows them. In the first, `vx machine create --memory 34304M` is refused without the lending line, "no worker has room for the machine", and made with it; `grep MemTotal /proc/meminfo` then says 34,369,364 kB inside the machine and 32,887,732 kB on its server. In the others the model of 30 GiB answers its three questions twice, at 2.7 tokens a second the first time and at 4.0, 4.3, 4.2 and 4.7 after that. 30 tokens into the sixth answer the lending program on the other server is killed with `kill -9`, while the machine's processors are there. The home needed 59 ms to go on without it. Nobody did anything then: virtax's worker on the other server started a new lending program, which lent again 29 seconds after the loss and had 4,536 MiB back 25 seconds later. In between the answer went on from the home's disk, 14 tokens in those 53 seconds. It has all of its 200 tokens, and the model's SHA-256 was right at the end.

While it took its part back, it was silent for more than four seconds once more, which nobody had planned. The home gave it up a second time, took it back a second later, and it had its 4,262 MiB again after 125 seconds. At the end PostgreSQL had made 6,204,945 transactions for two clients that never lost their connection, none had failed, none of six audits was wrong, and its own check of 4,047,881 blocks found no bad checksum.

### A machine that checks every byte

This machine of 6,000 MiB was started twice: with virtax 0.1.24 on one server that had 4,000 MiB for it, and with Portage on two such servers. On the one it was killed after 35 seconds.

![The same machine of 6,000 MiB is started twice. On one server that has 4,000 MiB for it, it is killed after 35 seconds. On two such servers it grows to 5,732 MiB, runs for seven minutes, crosses 1,146 times between them, checks 660 GiB, and no byte is wrong.](docs/media/grows.gif)

This run is from 29 December, before the home kept a copy of what it lends. On the two it did more than fill memory for seven minutes. Two processors read 5,400 MiB back and wrote it anew in 114 rounds, 568 MiB went to the disk and back, and 784 requests of all lengths came in over the network. Half of the answers were back within 16 ms, and no connection broke.

### The two servers

Server 1 was a [boxd](https://boxd.sh) machine with 16 virtual processors and 32 GB, server 2 one with 2 and 8 GB, 0.5 ms and 10 Gbit/s apart. For the database each gave what it had left, and for the two others what a control group allowed. boxd's machines are virtual themselves, so all of this ran in virtualization within virtualization. The speeds compare one server with two, and are no benchmark of virtax or boxd.

## Run it yourself

One Linux server is enough to see it. The demo splits it into two, each with half of the processors, a memory limit and a network of its own, and starts the same machine first on one of them and then on both.

It needs x86-64, `/dev/kvm`, 8 GB of memory, Linux 6.17 or later as virtax does, and [Rust](https://rustup.rs). On Ubuntu 24.04:

```sh
sudo apt install build-essential busybox-static curl git iproute2 python3 xz-utils \
    linux-headers-$(uname -r)
git clone https://github.com/kartikangiras/portage
cd portage/tests
./build.sh       # once, five minutes or so: gets virtax 0.1.24 and adds Portage; it installs nothing
sudo ./run.py    # one minute
```

This is what it says, here on a boxd machine with 16 processors:

```text
A machine of 1500 MiB with 2 processors fills 1300 MiB of its memory and checks it,
while it writes to its disk and answers over the network. Each server has 1100 MiB for it.

On one server:
     3 s   up, Linux 6.18.66, 2 processors, 1429 MiB of memory
     5 s   258 MiB filled, 0 checked
    10 s   865 MiB filled, 0 checked
    10 s   killed: server 1 has no memory left for it

On two servers:
     3 s   up, Linux 6.18.66, 2 processors, 1429 MiB of memory
     5 s   257 MiB filled, 0 checked, 340 MiB on server 1 and 0 on server 2, 0 crossings
    10 s   816 MiB filled, 0 checked, 774 MiB on server 1 and 142 on server 2, 81 crossings
    15 s   1300 MiB filled, 640 checked, 773 MiB on server 1 and 640 on server 2, 255 crossings
    ...
    45 s   1300 MiB filled, 3815 checked, 761 MiB on server 1 and 692 on server 2, 1463 crossings

  memory     1300 MiB filled, then read back and written anew: 5926 MiB checked
  disk       92 MiB written, dropped from memory and read back
  network    201 answers of 13059 KiB in all, 0 broken connections
  crossings  1542, half of them within 2.2 ms
  most used  981 MiB of server 1, 879 MiB of server 2
  wrong      0 bytes
```

It can be made as large as the long run, and then takes eight minutes. Two such halves of one server are closer together than two real ones. Before the home kept a copy of what it lends, the machine crossed 6,104 times in such a run and checked 2.5 TiB, and no byte was wrong. It checks far less in that time now:

```sh
sudo ./run.py --machine 6000 --fill 5400 --server 4000 --home 3400 --seconds 420
```

### On two servers of your own, with `vx`

This is how the database above was run. It takes two servers with x86-64, `/dev/kvm` and Linux 6.17 or later, on a private network. A third one, which can be small, has virtax's control node and the pool for the disks.

```sh
git clone https://github.com/kartikangiras/portage && tests=$PWD/portage/tests
$tests/build.sh                       # virtax 0.1.24 with Portage in it, in tests/.built/virtax
cd $tests/.built/virtax
./setup                               # virtax's own: once, installs what it is built with
cargo build --release -p virtax-worker -p virtax-vmm -p virtax-install
cd $tests/../cluster
bin=$tests/.built/virtax/target/release
./release.sh $bin/virtax-worker $bin/virtax-vmm
python3 -m http.server 8099 &        # the servers fetch the release from here

# on the small server: a file that offers itself as a disk to both workers
truncate -s 200G pool.img
sudo ./pool.sh 10.0.0.1 pool.img nqn.2026-12.example:portage b5256452-81a0-4fcd-bc7f-f9270c952b94
```

The release is virtax's own 0.1.24 with this worker and this monitor in it. Say your addresses in [`cluster.toml`](cluster/cluster.toml), and how much one server lends to the other. `vx` is virtax's own command, unchanged ([how to install it](https://github.com/boxd-sh/virtax#install)). Then:

```sh
$bin/virtax-install up cluster.toml
export VIRTAX_API=10.0.0.1 VIRTAX_API_KEY=$(cat .virtax-state/api-key)

vx disk from-image docker.io/library/postgres:17 --name postgres    # it says the disk's name, dsk_...
vx disk wait <disk>
vx machine create <disk> --name books --cpus 2 --memory 34304M --command bash --wait -- \
    -c "$(cat postgres.sh)" postgres 1970 60       # 197 million accounts, 32 GB; one hour
vx machine logs --follow <machine>
```

A machine is spread when it is larger than what its server has left. Give it no more processors than the lending server has. Beside its part of the machine, each server needs some memory for the monitor, about 0.25 GiB for a machine of 1.5 GiB and 1 GiB for one of 34. virtax keeps that free by itself.

## What is new here

Everything in this repository was made during the hackathon, from 27 December 2026 on. It changes virtax 0.1.24 at commit [`f7e1cdbd3`](https://github.com/boxd-sh/virtax/commit/f7e1cdbd367136525934cd8ce0f84f4637a5a61b), and apart from virtax itself no older code is in it.

| Here | What it is |
|---|---|
| [`source`](source) | The files that Portage adds to virtax |
| [`patches`](patches) | What it changes of virtax's own files |
| [`tests`](tests) | The demo on one server, a machine that grows, one that loses its servers, and the walk through every order of events |
| [`cluster`](cluster) | Servers of your own, with `vx` |
| [`results`](results) | What the runs printed |

The idea itself is older. [TidalScale](https://www.nextplatform.com/2017/10/25/dream-software-shared-memory-clusters/) sold it, on a hypervisor of its own that ran on the bare servers. [GiantVM](https://giantvm.github.io) does it with QEMU and [changes to KVM](https://lwn.net/Articles/1076634/). [FragVisor](https://doi.org/10.1145/3552326.3587452) lends processors and memory between servers that run its own Linux. All three need their own hypervisor or their own kernel on every server. This one is an ordinary process on an ordinary Linux, inside a platform that already moves machines, serves their disks and connects them.

Two other entries of this hackathon, [Cup of Sugar](https://github.com/Marc-Dvci/cup-of-sugar) and [Astride](https://github.com/mohamedwael201193/astride), put the processors of one machine on several servers at once, so it has more processors than its server. Portage is the other half. It gives a machine more memory than its server has, and the processors go to where the memory is. As far as I know, no other entry does that.

## What it cannot do yet

- **Writing all of its memory, again and again.** The home keeps a copy on its disk of every page that another server has, so that a lost server loses nothing. A page that is written on a lending server has to go into that copy, and its first write there after each crossing costs about 47 µs. The check program rewrites everything in a loop and now gets through 6 GiB in 45 seconds, where it got through 190 GiB before the copy. Programs that mostly read, like the database and the language model, pay little of this.
- **Many processors.** All processors of a machine cross together, so it suffers when they work in different places.
- **The model of 30 GiB was faster once.** It writes 4.8 tokens a second now and wrote 6.7 on 30 December. One cause was found and put right on 1 January, and it had taken the model down to 2.3. What else changed between those two days' builds and slowed it is not found.
- **Speed over three servers.** The model of 59 GiB writes one token a second. Every token needs about five crossings, and the pages that the model itself writes for each token have to come along each time. llama.cpp can also spread a model over servers by itself, and a program that does that should be faster than one that is carried. That was not measured here. Portage is for the programs that cannot.
- **A network that pauses.** A server that is silent for longer than the home waits is given up, and all that it had comes from the home's disk then. The wait is 1.5 seconds unless it is set longer, and the longer it is, the later a machine goes on after a server that is truly gone.
- **Losing its home.** The machine ends with the server it was started on, as on any virtax server. It is the others that may die.
- **Moving, saving and shrinking.** A machine that is spread can do none of these, and virtax refuses them. It can grow.
- **An open network.** The servers prove to each other that they belong to one cluster, but what they say after that is not encrypted, as with a machine that virtax moves. So they need a private network.
- **Other processors.** It runs on x86-64 only. virtax itself also runs on arm64.
- **Some virtual servers with Intel's processors.** Some of GitHub's test servers are virtual machines with a Xeon 8573C, 6973P-C or 8370C, 4 of 20 in the last run. Their KVM runs a machine that has a server to itself, and refuses one that is spread as soon as its first processor is entered. Why is not found yet. The public tests find that out first, leave such a server out and say so. All real runs here were on AMD.
- **Three red jobs in the last public run.** Of the 20 jobs that lose a server 250 times on GitHub's hosts, three ended red in the run of 1 January with the faster code. In two of them the one connection that a program outside holds to the machine broke once and was made anew, and in the third Linux on GitHub's host killed a program for its memory. No byte was wrong in any of them. Both had been seen in the runs before that code as well, and never on my servers, where 1,000 losses broke no connection. The cause of neither is found.
- **Pages that nobody put there.** On GitHub's hosts every lending server holds the machine's first 8 MiB as empty pages before the machine arrives. Portage's own record of that memory shows nothing that it did there, and my servers never have them, not even with GitHub's kernel. A server gives such pages back before the processors run. Where they come from is open.
- **Two things seen before that, and not explained.** On GitHub's hosts a machine twice did not come to its end, and once a server that had been lost 15 times was not taken back within a minute. The run since the pages are given back showed neither, and my servers never did. Whether those pages were the cause is not known.
- **Two machines at once.** A worker gives a machine that it spreads all the memory it has left, so it takes no other one beside it.

## Licence

What is in `source` and `patches` changes virtax and stays under virtax's own licence, PolyForm Noncommercial 1.0.0 with the Virtax Small Company Exception. The rest, the demo, the scripts and the texts, is under the MIT licence. [LICENSE](LICENSE) says it in full. This is an entry to virtax's hackathon, and it is not made or checked by boxd.
