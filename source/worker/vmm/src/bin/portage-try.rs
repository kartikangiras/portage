//! Starts one machine through a vmm's orders, prints its console, and stops once it says it is done: for trying a
//! machine by hand, on one server or on several.
//!
//!   portage-try ORDERS KERNEL DISK TAP ADDRESS CPUS MEMORY-MIB PATIENCE-SECONDS [WORDS OF THE KERNEL'S COMMAND LINE]
//!   portage-try grow ORDERS MEMORY-MIB
//!
//! MEMORY-MIB is what the machine starts with; with `700-1500` it may grow to 1500 while it runs, which `grow` has it do.
//! DISK is a file, or `storage:VOLUME` for a volume that the vmm's storage server serves. `VIRTAX_PORTAGE` says how much of
//! the machine this server has at most, in MiB, and each server that lends with how much it does, such as
//! `1400 10.0.0.2:7700,1400 10.0.0.3:7700,700`; `VIRTAX_PORTAGE_KEEP` a directory on this server's disk for what the others
//! have, so that they can be lost; `VIRTAX_PORTAGE_ASSETS` a directory to show to the machine.

use std::io::Write;
use std::time::{Duration, Instant};

use anyhow::Context;
use hyper_util::rt::TokioIo;
use tokio::net::UnixStream;
use tonic::transport::{Channel, Endpoint};
use virtax_machine::proto as machine;
use virtax_vmm::proof::Key;
use virtax_vmm::vmm_client::VmmClient;
use virtax_vmm::{
    Assets, File, Fittings, KernelBoot, Lends, PauseRequest, ResizeRequest, ResumeRequest,
    StartRequest, StopRequest, TakeRequest, Tap, Wide, fittings,
};

const DONE: &str = "portage-try: done";

/// The servers that lend, as `VIRTAX_PORTAGE` names them.
fn lenders(said: &str) -> anyhow::Result<Wide> {
    let mib = |said: &str| Some(said.parse::<u64>().ok()? << 20);
    let read = || {
        let mut words = said.split_whitespace();
        let home = mib(words.next()?)?;
        let lends = words.map(|word| {
            let (at, memory) = word.split_once(',')?;
            Some(Lends {
                at: at.to_owned(),
                memory: mib(memory)?,
            })
        });
        Some((home, lends.collect::<Option<Vec<_>>>()?))
    };
    let (home, lends) = read()
        .with_context(|| format!("VIRTAX_PORTAGE is MIB ADDRESS:PORT,MIB .., not {said:?}"))?;
    Ok(Wide {
        lends,
        home: Some(home),
        keep: std::env::var("VIRTAX_PORTAGE_KEEP").unwrap_or_default(),
        key: Key::told()?.bytes().to_vec(),
    })
}

/// The vmm that takes its orders at `orders`, once it answers.
async fn vmm(orders: &str, patience: Duration) -> anyhow::Result<VmmClient<Channel>> {
    let path = std::path::PathBuf::from(orders);
    let began = Instant::now();
    loop {
        let path = path.clone();
        let endpoint = Endpoint::from_static("http://vmm");
        let connecting = endpoint.connect_with_connector(tower::service_fn(move |_| {
            let path = path.clone();
            async move { Ok::<_, std::io::Error>(TokioIo::new(UnixStream::connect(path).await?)) }
        }));
        match connecting.await {
            Ok(channel) => return Ok(VmmClient::new(channel)),
            Err(error) if began.elapsed() > patience => {
                return Err(error).context("the vmm does not answer");
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

/// Has the machine that runs have so many MiB, and says how many it has then.
async fn grow(orders: &str, mib: &str) -> anyhow::Result<()> {
    let mut vmm = vmm(orders, Duration::from_secs(5)).await?;
    let began = Instant::now();
    let memory = Some(mib.parse::<u64>()? << 20);
    let asked = ResizeRequest { memory, cpus: None };
    let busy = vmm.resize(asked).await?.into_inner();
    let has = busy.holding.map_or(0, |machine| machine.memory >> 20);
    println!(
        "portage-try: the machine has {has} MiB after {:.1} s",
        began.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let words: Vec<String> = std::env::args().skip(1).collect();
    if let [what, orders, mib] = &words[..]
        && what == "grow"
    {
        return grow(orders, mib).await;
    }
    let [
        orders,
        kernel,
        disk,
        tap,
        address,
        cpus,
        memory,
        patience,
        rest @ ..,
    ] = &words[..]
    else {
        anyhow::bail!(
            "usage: portage-try ORDERS KERNEL DISK TAP ADDRESS CPUS MEMORY-MIB PATIENCE-SECONDS [WORDS]"
        );
    };
    let patience = Duration::from_secs(patience.parse()?);
    let mut vmm = vmm(orders, patience).await?;
    let (_typing, typed) = tokio::sync::mpsc::channel(1);
    let mut console = vmm
        .console(tokio_stream::wrappers::ReceiverStream::new(typed))
        .await?
        .into_inner();
    let (memory, most) = memory.split_once('-').unwrap_or((memory, memory));
    let (cpus, memory) = (cpus.parse::<u32>()?, memory.parse::<u64>()? << 20);
    let most = most.parse::<u64>()? << 20;
    let volume = disk.strip_prefix("storage:");
    let wide = std::env::var("VIRTAX_PORTAGE").ok();
    let wide = wide.map(|said| lenders(&said)).transpose()?;
    let nets = [("eth0", tap, address)]
        .into_iter()
        .filter(|(_, tap, _)| *tap != "-");
    vmm.take(TakeRequest {
        machine: Some(machine::Machine {
            id: "portage-try".into(),
            cpus,
            memory,
            most: Some(machine::Most { cpus, memory: most }),
            blocks: vec![machine::Block {
                name: "root".into(),
                volume: volume.unwrap_or("root").into(),
            }],
            boot: Some(machine::Boot {
                by: machine::boot::By::Kernel.into(),
                block: "root".into(),
            }),
            nets: nets
                .clone()
                .map(|(name, _, address)| machine::Net {
                    name: name.into(),
                    address: address.clone(),
                })
                .collect(),
        }),
        fittings: Some(Fittings {
            boot: Some(fittings::Boot::Kernel(KernelBoot {
                kernel: kernel.clone(),
                command_line: format!(
                    "console=ttyS0 root=/dev/vda rw init=/init panic=-1 {}",
                    rest.join(" ")
                ),
                initramfs: None,
            })),
            taps: nets
                .map(|(name, tap, _)| Tap {
                    net: name.into(),
                    tap: tap.clone(),
                    largest: None,
                })
                .collect(),
            files: match volume {
                Some(_) => Vec::new(),
                None => vec![File {
                    block: "root".into(),
                    file: disk.clone(),
                }],
            },
            assets: std::env::var("VIRTAX_PORTAGE_ASSETS")
                .ok()
                .map(|from| Assets { from: vec![from] }),
            wide,
            ..Default::default()
        }),
    })
    .await?;
    let started = Instant::now();
    vmm.start(StartRequest::default()).await?;
    println!(
        "portage-try: the machine started after {:?}",
        started.elapsed()
    );
    let mut seen = String::new();
    let mut line = Vec::new();
    let reading = async {
        while let Ok(Some(characters)) = console.message().await {
            let mut out = std::io::stdout();
            for byte in &characters.bytes {
                line.push(*byte);
                if *byte == b'\n' {
                    let _ = out.write_all(&line);
                    // The machine's clock beside this server's, for each line that says how long it has checked.
                    if line.starts_with(b"check:") {
                        let _ = writeln!(out, "clock: {:.2}", started.elapsed().as_secs_f64());
                    }
                    line.clear();
                }
            }
            let _ = out.flush();
            seen.push_str(&String::from_utf8_lossy(&characters.bytes));
            if seen.contains(DONE) {
                return true;
            }
            let keep = seen.len().saturating_sub(4096);
            if let Some(at) = (keep..=seen.len()).find(|at| seen.is_char_boundary(*at)) {
                seen.drain(..at);
            }
        }
        false
    };
    // VIRTAX_PORTAGE_PAUSE: after so many seconds the machine is paused for three, and goes on.
    let pausing = {
        let mut vmm = vmm.clone();
        let after = std::env::var("VIRTAX_PORTAGE_PAUSE")
            .ok()
            .and_then(|after| after.parse().ok());
        async move {
            let Some(after) = after else {
                return std::future::pending::<()>().await;
            };
            tokio::time::sleep(Duration::from_secs(after)).await;
            let began = Instant::now();
            let paused = vmm.pause(PauseRequest::default()).await;
            println!(
                "portage-try: paused after {:?}: {}",
                began.elapsed(),
                paused.is_ok()
            );
            tokio::time::sleep(Duration::from_secs(3)).await;
            let resumed = vmm.resume(ResumeRequest::default()).await;
            println!("portage-try: goes on: {}", resumed.is_ok());
            std::future::pending::<()>().await;
        }
    };
    let done = tokio::select! {
        done = tokio::time::timeout(patience, reading) => done,
        () = pausing => Ok(false),
    };
    println!(
        "\nportage-try: {} after {:.1} s",
        match done {
            Ok(true) => "the machine is done",
            Ok(false) => "the machine's console closed",
            Err(_) => "the machine is not done in time",
        },
        started.elapsed().as_secs_f64()
    );
    if let Err(refused) = vmm.stop(StopRequest::default()).await {
        println!(
            "portage-try: the vmm has nothing to stop: {}",
            refused.message()
        );
    }
    anyhow::ensure!(done == Ok(true), "the machine did not say it was done");
    Ok(())
}
