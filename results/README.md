# What the programs printed

These are the outputs of the runs on 28 and 29 December 2026, as the programs wrote them. Only the names and addresses of the two servers are replaced, and lines about the start of Linux are left out. The database ran on the 29th with the code as it is here. The long run, the language model and the harder cases ran on the 28th, before the last changes to when the processors cross and which pages stay. Some of them ran again on the 29th. [`tests/run.py`](../tests/run.py) grew out of the scripts for the machine that checks every byte, and prints the same things more briefly.

| File | What it is |
|---|---|
| [`database.txt`](database.txt) | The hour of the database on two servers, in the words of [`postgres.sh`](../cluster/postgres.sh) inside the machine |
| [`database-one-server.txt`](database-one-server.txt) | The same with fewer accounts, on the larger server alone |
| [`database.json`](database.json) | What the pictures of that hour are drawn from |
| [`bank-that-loses-a-server.txt`](bank-that-loses-a-server.txt) | 1 January: a bank that grows from 12 to 33.5 GiB as it runs, and whose second server boxd switches off and on again |
| [`bank-that-loses-a-server.json`](bank-that-loses-a-server.json) | What the picture at the top of the README and the website's recording are drawn from, in steps of twenty seconds |
| [`power-cut-in-an-answer.txt`](power-cut-in-an-answer.txt) | 1 January: the model of 30 GiB, and a server that is switched off in the middle of its fifth answer |
| [`a-run-recorded-as-it-ran.txt`](a-run-recorded-as-it-ran.txt) | 1 January: terminals recorded as they ran. virtax refuses the machine and, one line later, makes it; the model of 30 GiB answers in it at 4.0 to 4.7 tokens a second; the other server's lending program is killed in the middle of an answer |
| [`real-run/`](real-run) | Those recordings, every byte with its time (`asciinema play real-run/one-line.cast`), and in `made/` the scripts that made them |
| [`a-thousand-lost-servers.txt`](a-thousand-lost-servers.txt) | 1 January: four machines that lose a server 250 times each, and every single loss |
| [`vx-session.txt`](vx-session.txt) | What was typed on the two servers and what virtax answered: it refuses the machine, gets the one line, and starts it |
| [`long-run.txt`](long-run.txt) | The long run on two servers. The program `portage-try` was still called `wide-try` |
| [`long-run-one-server.txt`](long-run-one-server.txt) | The same machine with virtax 0.1.24 on one of them |
| [`long-run.json`](long-run.json) | What the pictures of the long run are drawn from |
| [`language-model.txt`](language-model.txt) | The language model. `one` is one server with room for all of it, `two` is two servers with 2,000 MiB each. A 2 after that means two processors. `o4` and `f4` have four, on one server and on two halves of one. `one-small` is the smaller machine that reads from the disk, and `one-over` the one that was killed. |
| [`harder-cases.txt`](harder-cases.txt) | Seven of the harder cases on two servers |
| [`two-emulated-servers.txt`](two-emulated-servers.txt) | The eighth, on two servers emulated by QEMU |
| [`again.txt`](again.txt) | The language model and harder cases once more, on the 29th, with the code as it is here |
| [`big-model.txt`](big-model.txt) | gpt-oss-120b, 59 GiB, on 31 December: in one machine on three boxd machines, in the words of [`model.sh`](../cluster/model.sh) inside it, and on one of these servers alone. Of the lines that say how much is loaded, every thirtieth is kept |

Lines like `left server 1 for: Full 424  Page 149` say why the processors left. `Page` is memory that lies on the other server. `Full` is that too, when so much of the other server's memory had been brought here that there was no room for more. `Device` is something asked of a device, and `Called` something that came in.

In `database.json`, every list goes by the seconds since the machine started. `home` and `away` say how many MiB of the machine each server held, `db` how large the database was, `done` how many transactions were through, `audits` when an audit ended, and `crossings` how often the processors had crossed. `share` is the part of the time that they spent on server 2, for 144 equal parts of the run, and `monitor` the last that the machine monitor said.

In `long-run.json`, `memory` holds the second and what each server held then, in MiB. `share` is the part of the time that the processors spent on each server, for 240 equal parts of the run. `close_up` holds the server, the start and the end of each stay in the six seconds of the close-up, and what the processors left for.
