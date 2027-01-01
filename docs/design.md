# How Portage works, in detail

This page is for whoever wants to check the design, or to change it. The [README](../README.md) says what Portage is and what it measured. All files named here lie in [`source/worker/vmm/src/vm/portage`](../source/worker/vmm/src/vm/portage).

- [What it is made of](#what-it-is-made-of)
- [Where a page is](#where-a-page-is)
- [How a page comes](#how-a-page-comes)
- [A crossing](#a-crossing)
- [When the processors go](#when-the-processors-go)
- [Losing a server](#losing-a-server)
- [Pages that change places while the machine runs](#pages-that-change-places-while-the-machine-runs)
- [Growing](#growing)
- [Threads and locks](#threads-and-locks)
- [What is checked, and how](#what-is-checked-and-how)

## What it is made of

A machine has a **home**, the server that it was started on, and other servers that **lend**. The home has the machine's devices, and a line to each of the others. Those know of the home alone. What one of them needs of another, the home brings it.

All of the machine's processors run on one server at a time. This is the choice that everything else follows from. When several servers write at once, each write has to be agreed on over the network, and for that others changed the kernel, or wrote a hypervisor. When only one runs, no two copies of a page ever change at the same time. What changed has to travel at one moment only, when the processors do. So an ordinary process on an ordinary Linux can do it, with what KVM and userfaultfd offer.

The price is that the processors cannot work in several places at once. The README says [what else it cannot do](../README.md#what-it-cannot-do-yet).

## Where a page is

Each server has the machine's whole memory laid out, and most of it is empty. The table in `pages.rs` says of every 4 KiB page which place it belongs to: the home, a server that lends, the disk, or nobody yet. A page can lie at a second place too, and then the server that brought it keeps a copy of what it was when both had the same.

The memory is a file in RAM that is mapped twice. The machine and its devices reach it by the first mapping, which is registered with userfaultfd: whoever touches a page that is not there waits in the host's kernel, and the monitor is told. The monitor itself uses the second mapping, which never waits.

For that, every page has to be the host's by itself. Linux may lay such a file in huge pages of 2 MiB. A page that is not there then arrives with its neighbours, empty, and nobody is told; and a page that is given back stays, emptied. So Portage tells the kernel to lay this memory in single pages, by both mappings (`MADV_NOHUGEPAGE`). My own servers lay no huge pages for such memory, so no test had met them. When I switched them on, a machine on three servers failed within a minute, and with this in place it does not.

Three things about a page can be asked at any time, and have to agree: what the table says, what lies in memory, and what the other place believes. Most of the hard mistakes were moments in which two of them did not.

**Which server gets a page that the home has no room for.** With one lender there is nothing to choose. With two, the first version gave each stretch to the lender with the most room left, so they took turns every few GiB. A model of 59 GiB then lay on both in slices, every layer of it on both, and a token needed pages from both: it wrote 0.2 tokens a second. Now a stretch goes to the lender that has its neighbour, and otherwise to the one that already has the most of the machine. One lender is full before the next begins, what is near in the machine is near on a server, and the same model writes 1.0.

**The monitor's own memory.** Pages on their way pass through the monitor, hundreds at a time and on many threads. The C library keeps for each thread the most that it ever needed, and that grew to 300 MiB which nothing used, on a server whose memory is counted to the megabyte. A loss test on one of GitHub's servers found it: Linux killed the home's monitor after 67 losses. Now the monitor has the library give what is large back to the kernel as soon as it is free.

## How a page comes

`Side::serve` hears that a thread waits for a page, and `Pages::choose` says what to do about it. If the page is another server's, the monitor either has the processors go there ([when](#when-the-processors-go)), or it asks for the page and up to 127 more: which ones follows from what was asked for before. The machine's programs take turns on its processors, so the monitor follows up to 16 at once that go through memory from one page to the next, whatever processor each of them is on by now.

Asking and answering are separate. The thread that hears of a missing page writes its question and goes on to the next one. Another thread takes in the answers in the order of the questions, puts each page into memory in one step (`UFFDIO_COPY`), notes it down, and wakes whoever waited. So many pages can be on their way at once. The machine may write into one as soon as it lies in memory, which is before it is noted down. So what is kept as "what both had" is what came over the network, and not what lies in memory by then.

**Waiting for an answer.** An answer is back in less time than the kernel needs to put a thread to sleep and to wake it again. So a thread that waits for one looks at the network itself for up to two milliseconds before it sleeps (`SO_BUSY_POLL`). The one that answers always does, for the processors are on the other server then. The one that asks does where its host has four processors or more; on fewer it would take one away from the machine. Between the two boxd machines a page came in about 0.3 ms before that and in about 0.2 ms with it.

The pages pass through the monitor's own memory, in pieces of up to half a megabyte, and that memory stays the monitor's from one piece to the next. For a day it did not. The C library had been told to give every large piece back to the kernel at once, so that the monitor would take less. Each piece then cost a fault for every page of it and halted all the threads for a moment, and the language model of 30 GiB wrote 2.0 to 2.3 tokens a second where it writes 4.0 to 4.8 now. Nothing failed, and only measuring that model again showed it.

**From the disk, if that is sooner.** As long as the processors are at home, the home's disk has each page of a lender's just as the lender has it. [Losing a server](#losing-a-server) depends on that. So a page can come from either of the two. The monitor remembers how long each took lately for so many pages, and asks the quicker one; the slower one now and then too, for that may change. When a page comes from the disk, the lender is told that it lies at home as well, and nobody waits for its answer. But the processors go there only once it has answered: otherwise it would not know to send home what they change.

A page that stayed the same for 64 crossings is sealed: the host's kernel tells of the first write into it (userfaultfd's write protection), and until then nobody compares it at a crossing.

## A crossing

```mermaid
sequenceDiagram
    participant H as Home
    participant D as Home's disk
    participant L as Lender
    H->>H: stop processors, then devices
    H->>H: wait for pages on their way
    H->>H: find changed lines
    H->>L: lines, processors, clocks
    L->>L: apply all, set, run
    Note over L: works, two seconds at most
    L->>L: stop processors
    L->>H: own pages it wrote
    L->>H: lines, processors, clocks
    H->>D: pages the lender wrote
    H->>H: apply all, set
    H->>H: devices go on, then processors
```

`Side::leave` and `Side::arrive` are the two halves. The order of the steps matters:

1. **The processors stop first and the devices after them**, so that no device gets a new request that nobody hears of. A disk that polls its queue has told the driver to stop announcing requests. Such a driver is made to announce them again before the processors go (`left_undone` in [`monitor.patch`](../patches/monitor.patch)).
2. **No page is brought from here on, and those on their way are waited for.** A page that arrived later would be older than what the processors do to it over there.
3. **What changed is found by comparing**, 64 bytes at a time, on up to four threads. Only pages that lie at both places and are not sealed are looked at. Each side keeps at most 8,192 of the other's, however large the machine is, so a crossing does not take longer in a larger one.
4. **What goes along is one message.** It says which lines changed, which pages are kept here no longer, what the machine asked of its devices, and the state of processors, interrupt controllers and clocks. The other side reads all of it before it applies any.

**A disk is not waited for.** virtax's storage server holds back what machines write while the worker's disk has less left than virtax keeps free of it, and that can last for minutes. A request without an answer 0.1 seconds after its queue is to stop goes back to the head of the queue. The connection to the storage server is cut, so that nothing is done late, and the request is made again once the devices go on ([`served.rs`](../source/worker/vmm/src/vm/portage/served.rs)). At first the processors waited for every answer, and in a recording of an hour the machine stood still for eleven minutes. It went on by itself when the disk had room again, with nothing lost.

On the way home, the pages of its own that the lender's processors wrote into go ahead of that message, whole. KVM notes which these are. To note a write anew costs the machine a fault, so KVM is only told to forget those that it wrote into, and not what both servers have, which is compared anyway. The home gives them to its disk only once the message is there.

The processors' state is what virtax carries when it moves a machine, less what both servers know anyway. Each processor's time stamp counter goes on from where it was, plus the time that the crossing took. For that the home compares its clock with each lender's twice a second, and both directions of a crossing use the same comparison, so that an error in it cancels. The machine is not offered the few features by which KVM writes into a machine's memory behind the processors' back, such as stolen time, because nobody would hear of these writes. ([`carried.rs`](../source/worker/vmm/src/vm/portage/carried.rs))

A processor without work halts, and stays with KVM meanwhile. Otherwise KVM would fetch missing pages for it on a thread of its own, and nobody here would hear that it waits.

Intel's processors note that somebody halted beside the rest of their state, and KVM lets nobody see or change it. A processor that had halted here, and later came back in the middle of a program, would still be halted then. So on Intel each processor gets an INIT before it takes on the state that arrives. It ends a halt, and all else that it does is set anew after it.

**On some virtual servers a machine must not halt at all.** Some of GitHub's servers are virtual machines with Intel's processors. The host below such a server has one set of notes for each of the server's processors, whatever runs on it, and a halt within KVM stays in them. Whichever of the machine's processors came to run there next was halted, too, until something interrupted it. If its interrupts were off, it never went on. If it was in the middle of a program, which cannot halt, the host refused to run it, and the machine had crashed, though KVM could find nothing wrong with its state. All of our own servers have AMD's processors, which keep no such note, so this showed only in public. On such a server the machine's kernel is now told to look for work all the while (`idle=poll`). It costs nothing more there, for a processor that halts within KVM is busy to its server, too. ([`carried.rs`](../source/worker/vmm/src/vm/portage/carried.rs))

The machine is told that each of its processors has one of the server's to itself. Linux then lets a processor without work look for some for up to 0.2 ms before it halts. Whoever has work for it only leaves a note, and does not have to interrupt it. In a virtual machine each such interrupt is an exit or two, and a database causes thousands of them a second.

## When the processors go

Bringing a page takes about 0.2 ms, and going there and back takes as long as some dozens of these. [`hunger.rs`](../source/worker/vmm/src/vm/portage/hunger.rs) weighs the two. The processors go at once when each of them works through memory that lies over there, and not one program that takes turns on all of them. Otherwise they go when they have waited for as long as the way there and back takes, more than they can bear: one that works while the others idle, for half of the time.

A trip can be in vain, since over there they may wait just as much for what is here. So each server tells the other what part of the time was lost to a stay: with waiting for pages, and on the way there and back, when nothing runs at all. They stay where they lose less. After a trip in vain they do not go again for a while, and each time for twice as long. A database shows why: while one program loads new accounts onto server 2, others look for old ones, and most of these lie at home. The first version of this rule went where the loader was. It took the database down to 200 transactions a second, from 2,300.

A big program that works through its memory in a fixed order, as a language model does, showed two more things. A stay is judged at its best moment, because what the processors go on to do after that is no fault of the way there. And where they found nearly all that they needed, twice in a row, they go again as soon as they need any of those 128 MiB, without waiting to see it once more.

Each server also keeps what it uses. A page of the home's that a lender asks for again and again becomes the lender's own, as long as it has room. What a program reads through in a row does not count as needed at home, since it is best left beside the rest of it. Without that, the edges of every long stretch came home page by page, and the next pass had to fetch around a thousand small holes. ([`pages/busy.rs`](../source/worker/vmm/src/vm/portage/pages/busy.rs))

**Where most of the machine lies.** A database between its audits is the other kind of program: it needs memory all over the machine, one or two pages at a time. The shortcut above failed it. An audit reads through everything, so after two audits every part of the lender's memory was known as a place where the processors had found all that they needed. From then on any program that read a few pages in a row over there sent them off, dozens of times in a round of transactions, while most of what the others needed lay at home; they spent up to a quarter of the time away. So each server keeps count of what the machine asked for lately, over about its last thousand questions. While more than nine in ten of these were for one or two pages, the processors stay where more than half of the machine lies. The shortcut does not take them from there. Away from there they go back as soon as waiting takes an eighth of each processor's time, and the way back is never put off after a trip in vain. A language model asks for rows of pages about half of the time and never comes near nine in ten, so nothing changes for it. With that the database's processors were at home for 99% of the time, and it went from about 2,600 transactions a second to about 3,300. The first round of a run stayed at 2,900: each server has to see about a thousand questions before it knows what kind of machine this is. Counting only the last 64 made the first round fast as well (3,707). But a language model has short stretches of single pages: on its recorded questions a count over 64 is above nine in ten for up to 8% of them, and a count over a thousand never is.

They come home for four reasons: the machine asked something of a device, a packet came in, they need memory of the home's, or they have been away for two seconds or written a lot.

## Losing a server

The home keeps a file on its disk ([`keeper.rs`](../source/worker/vmm/src/vm/portage/keeper.rs)). It has every page that belongs to a lender, as it was when the processors last left that lender, or the page last left the home. So the home's memory and its disk together are the whole machine at any moment: as it is now while the processors are at home, and as it was when they left while they are away.

```mermaid
sequenceDiagram
    participant O as Outside
    participant H as Home
    participant D as Home's disk
    participant L as Lender
    H->>L: processors go
    L--xH: the lender dies
    H->>H: give up what came of this stay
    H->>H: its pages belong to the disk now
    H->>H: go on from where they left
    D->>H: pages, as they are needed
    H->>O: the next packet
```

**Why nobody outside can tell.** While the processors are away, the machine's disk writes nothing and its network sends nothing, for both only work at home. What the machine prints is held back, too. So what was done over there has not left the machine when it is given up, and it is done once more at home. The machine's clock goes on, and to its kernel the lost seconds are one instruction that took long.

The file needs as much room as the others may hold of the machine, and beside it the worker's disk still has to have what virtax keeps free there: 20 GiB, or 2 % of it. A machine is not started where that is missing, and says so.

**What has to hold for that:**

- What a lender says of a stay counts as a whole or not at all. If its last words are cut short, all of the stay is given up.
- What the disk has is neither older nor newer than the moment that the machine goes back to. A page that the machine changed at home and that then goes back to its lender is on the disk first, and only then is the lender told: if it turns out to be gone, the disk is what has the page.
- What still waits to be written to the disk is read from where it waits. If the disk fails, that is noted, and the next loss ends the machine with that reason. It never goes on with a page that it is not sure of.

**When a server counts as gone.** Its connections break at once when its program dies. A server that falls silent, frozen or cut off, is given up after two seconds at most: the home asks it for the time twice a second and waits 1.5 seconds for the answer. If it was only slow, that does no harm: it finds its connections closed, forgets the machine, and lends anew.

That is right between servers of one room. Between hosts of a cloud the network itself can pause for longer: at boxd it stood still for one to three seconds about every twenty minutes on 31 December, and each time the home gave up every server that lent to it, with all that they had. So the wait can be set, with `VIRTAX_PORTAGE_PATIENCE` in the worker's environment, in seconds from 0.2 to 120. The home waits that long, and a lender twice as long for the home. With 8 seconds a machine of 64 GiB lost no server in an hour with three such pauses. The price is that it also goes on 8 seconds later after a server that is truly gone.

**When it is back.** The home asks every second whether the address lends again. A lender always starts with nothing. It gets its part of the machine from the disk and from what lies at home, some pages at a time, while the machine runs.

## Pages that change places while the machine runs

The first version left each page where the machine had touched it first. Now a page that the processors need at home again and again becomes the home's own, and one of the home's that nothing used for long goes to the lender for it ([`busy.rs`](../source/worker/vmm/src/vm/portage/pages/busy.rs)). Neither has more or less memory than before.

**What was not used.** Linux does not tell a process when a page of its memory was last used. It can keep a note of that for root, but many kernels are built without it. So the monitor goes round the machine's memory, 2 MiB at a time. It empties its own page tables there and looks at them again later. The memory stays where it is, and the kernel fills the tables in again as the machine reaches for it: what is not in them by then was not used in between. Filling them in takes the machine's time, most of all where the server is a virtual machine itself, so only a sixteenth of the tables is empty at once. The monitor goes on only as far as there is a use for that: when a page was needed twice within a shorter time than half of what the next candidate has rested.

**How a page goes while the machine may write into it:**

1. It is noted as going. Nobody asks for it from now on.
2. It is write-protected. Whoever writes into it waits.
3. It is read, the lender is told that it is its own now, and the disk gets it.
4. It is noted as the lender's.
5. It is taken out of memory.
6. Whoever waited goes on, finds it missing, and asks for it as for any other.

Between 4 and 5 lies a mistake that only a long run found. The table said that the page was gone, while it still lay in memory. When a neighbour was needed at that moment, the page was asked for along with it, came, and was noted down as here. Then step 5 took it out of memory. From then on the table said "here", there was nothing, and the machine waited forever or read zeros. Now a page is not asked for before step 6.

Pages that were brought home and are too many go back in the same way, up to 512 at a time. For these the processors stand still during steps 1 and 2. That takes less time than telling each processor of each page.

## Growing

virtax already grows a machine on its server with virtio-mem: the machine is shown an empty stretch of addresses, and its kernel is told in steps of 128 MiB that there is memory. Portage lays that stretch out on all servers from the start and watches it like the rest. When `vx machine resize` asks for more than the home has, the home first makes sure that the lenders are there and have the room, and then tells the machine. No page is moved for that: the machine touches the new memory, and it is made where there is room.

## Threads and locks

At home, one thread hears of missing pages, one has the processors leave, one has pages change places, one writes to the disk, and one looks for servers that lend again. For each line there are threads that take the processors in, take answers in, give pages, compare the clocks, and serve what the machine asks of its devices from there. They share four locks, always taken in this order:

| Lock | Held |
|---|---|
| `crossing` | While the machine's memory changes hands: a crossing, an exchange, giving up a server |
| `serving` | While one missing page is seen to |
| `state` | For a moment, to read or change where the processors are |
| the table in `Pages` | For a moment, to read or change where pages are |

One rule was missing at first: **nobody holds `crossing` while something may be waiting for a page of a server that is gone.** Giving up that server takes `crossing`. If it is held by whoever waits for a disk to stand still, and the disk waits for that page, then all three wait forever. In the first long run, three machines of four came to a stop that way, after 34 to 168 lost servers. Now the lock is given back whenever processors or devices come to a stop or start again, and everything is looked at anew once it is taken again.

One place was left where the rule did not hold. KVM itself reaches into the machine's memory when a processor's clock is set, and that is while the processors arrive. A lender that lost its home in those few milliseconds was stuck: one thread had the lock and waited for the page, and the thread that brings pages waited for the lock. The machine went on at home, but that server never lent again. It took 188 lost servers on GitHub until one was lost at the wrong moment. So [`lose.py`](../tests/lose.py) now aims: half of the time it takes the server away just as the processors are on their way to it. With that the old code got stuck in five runs of five, after 3 to 69 lost servers.

**A page may still be on its way out when it is given back.** When the processors leave a lender, some pages that it had borrowed go back with them, and a moment later the lender takes these out of its memory. By then the home may already have given it one of them again, this time for good. What had just come was thrown out with the old page, and the machine found zeros there. A language model's machine crashed that way, two seconds after its first question. Now a lender takes nothing in until it is done with what went back. With five more milliseconds between the two, the old code crashes within seconds, and the new one does not.

**A monitor that is killed has to be gone.** When a machine doesn't end as it is asked to, virtax kills its monitor, and lets go of the machine's memory and disk once that is gone. But the kernel has vhost's thread finish what it was at even then. If that needed a page of another server's, it waited for good, for nobody brings pages any more, and the monitor stayed there with all of the machine's memory until the server was started anew. The kernel lets go of what a killed program had open from the highest number down. So the descriptor that the memory is watched with now has the highest number: with it goes the watching, and vhost's thread can end. [`stop.py`](../tests/stop.py) stops machines by force and checks that nothing of them stays.

## What is checked, and how

**While it runs.** Whoever gets a message that does not fit what its table says gives the line up: pages for others than were asked for, processors that come from where they are not, lines of a page that is not at both. A lender that does not keep to the rules is a lost one.

**Every order of events.** [`tests/orders.rs`](../tests/orders.rs) is this design once more, for one page, cut into the steps between which something else may happen. A server may die between any two of them. It walks through every order there is and checks that

- the machine reads what it wrote last,
- nobody asks a server for what it does not have,
- a page whose lines travel is at both ends,
- the machine can always go on.

Then it does so again with each of 23 mistakes planted in it, and has to find each. The four mistakes that long runs and large machines had found are among them.

**The real code, in miniature.** The tests in `pages.rs` run two to four servers in one process, with the real tables and real userfaultfd. A machine that is only a program goes through its memory at random, 1.8 million steps in all. It crosses, has pages change places, and loses servers and gets them back. Every page that it reads is compared with what was last written there.

**Whole machines.** [`tests/`](../tests) runs real ones, in which a program fills memory with numbers that follow from each page's place and age, writes files and answers over the network, and checks every byte that it reads back. [`lose.py`](../tests/lose.py) takes servers away from them meanwhile.

**Every page, at every crossing.** With `VIRTAX_PORTAGE_PROVE` set on all of a machine's servers, a number for each page that two of them both have goes along with the processors, and the server they come to compares each of these pages with it. It also looks for pages that the host has there and the table has not. This is slow, and it is how the huge pages above were found. The three-server test runs so on five of the twenty servers that GitHub gives it, and on every other one of the twenty the host is told to lay huge pages wherever it may.

**Pages that nobody knows of.** On GitHub's servers that check found something else, on 1 January 2027: every server that lends had the machine's first 8 MiB in its memory, 2,048 empty pages, although its table said that they lay at home. Whatever reached for one of them there was given an empty page, and nobody was asked for the real one. A machine seldom uses that memory. In the one run in which the check saw the machine write into some of these pages, it also read zeros from a file, and I take the zeros that other public runs read to be the same. What lays these pages there I do not know yet; my own servers never have them. A server now looks, each time the processors come to it for the first time, for pages that its host has and its table has not, and gives them back before the processors run. A test plants 3,000 such pages on purpose and has to end without a wrong byte.
