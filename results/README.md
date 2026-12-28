# What the programs printed

These are the outputs of the runs on 28 December 2026, as the scripts of that day wrote them. Only the names and addresses of the two servers are replaced, and lines about the start of Linux are left out. [`try/run.py`](../try/run.py) grew out of those scripts and prints the same things more briefly.

| File | What it is |
|---|---|
| [`long-run.txt`](long-run.txt) | The long run on two servers |
| [`long-run-one-server.txt`](long-run-one-server.txt) | The same machine with virtax 0.1.24 on one of them |
| [`long-run.json`](long-run.json) | What the pictures of the long run are drawn from |
| [`language-model.txt`](language-model.txt) | The language model. `one` is one server with room for all of it, `two` is two servers with 2,000 MiB each. A 2 after that means two processors. `o4` and `f4` have four, on one server and on two halves of one. `one-small` is the smaller machine that reads from the disk, and `one-over` the one that was killed. |
| [`harder-cases.txt`](harder-cases.txt) | Seven of the harder cases on two servers |
| [`two-emulated-servers.txt`](two-emulated-servers.txt) | The eighth, on two servers emulated by QEMU |

Lines like `left server 1 for: Full 424  Page 149` say why the processors left. `Page` is memory that lies on the other server. `Full` is that too, when so much of the other server's memory had been brought here that there was no room for more. `Device` is something asked of a device, and `Called` something that came in.

In `long-run.json`, `memory` holds the second and what each server held then, in MiB. `share` is the part of the time that the processors spent on each server, for 240 equal parts of the run. `close_up` holds the server, the start and the end of each stay in the six seconds of the close-up, and what the processors left for.
