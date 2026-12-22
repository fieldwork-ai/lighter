//! The lighter guest agent.
//!
//! Runs inside the VM and answers vsock connections from the host. Its whole
//! job is to be the guest end of a stream: the host's `~/.lighter/docker.sock`
//! becomes a vsock connection here, and this bridges it to the real
//! `/run/docker.sock` that dockerd is listening on.
//!
//! It is a separate binary rather than part of init because it must be
//! restartable without restarting PID 1, and separate from the VMM because it
//! is a Linux program.
//!
//! ```text
//!   docker CLI ──unix──▶ lighter ──vsock──▶ agent ──unix──▶ dockerd
//! ```

mod accelerator;
mod bpf;
mod doorbell;
mod idle;
mod inbound;
mod listeners;
mod loopback;
mod memory_policy;
mod sockmap;
mod streams;
mod throttle;
mod udp;
mod udp_inbound;
mod usb;
mod vsock;
mod warm;

use std::io::{Read, Write};
use std::time::Instant;
use std::os::fd::{AsRawFd, OwnedFd};

use memory_policy::{IdleTrim, TICKS_PER_SEC, TRIM_AFTER};
use vsock::VsockListener;

fn main() -> std::process::ExitCode {
    // Last to go when the guest runs out of memory: the machine is dead
    // without the agent, and the OOM killer chose it once by size.
    let _ = std::fs::write("/proc/self/oom_score_adj", "-1000");

    // Run under its other name, this is the binfmt handler for x86-64 on a
    // machine whose Mac has no Rosetta: the kernel hands it every amd64
    // program with the program's own path as the first argument. Say what
    // to do and stop, so `docker run --platform linux/amd64 …` prints the
    // fix instead of "exec format error". `/proc/self/exe` and not argv[0]:
    // binfmt_misc puts the program's path there, not the interpreter's.
    if std::fs::read_link("/proc/self/exe")
        .ok()
        .and_then(|p| p.file_name().map(|n| n == "lighter-noamd64"))
        .unwrap_or(false)
    {
        let program = std::env::args().nth(1).unwrap_or_default();
        eprintln!(
            "lighter: {program} is an x86-64 program, and this Mac has no Rosetta to run it. Install it once with `lighter rosetta --install` on the Mac, then `lighter stop` and `lighter start`."
        );
        return std::process::ExitCode::from(126);
    }
    let mut port: u32 = 2375;
    let mut target: Option<String> = None;
    let mut echo = false;
    let mut control = false;
    let mut tcp_proxy: Option<u16> = None;
    let mut inbound: Option<u32> = None;
    let mut dns: Option<String> = None;
    let mut udp_proxy: Option<u16> = None;
    let mut udp_inbound = false;
    let mut usb: Option<u32> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => port = args.next().and_then(|v| v.parse().ok()).unwrap_or(2375),
            "--to" => target = args.next(),
            // Answers connections itself instead of bridging. The vsock gate
            // uses it to prove the transport with nothing else installed.
            "--echo" => echo = true,
            // Answers the host's control commands. Small on purpose: the only
            // one that exists sets the clock, and the only reason it exists is
            // that a Mac that slept wakes with a guest whose clock did not.
            "--control" => control = true,
            // Takes the TCP connections netfilter redirects to it — every
            // connection from a container or the guest that would have left
            // through eth0 — and carries each to the host as a vsock stream.
            "--tcp-proxy" => tcp_proxy = args.next().and_then(|v| v.parse().ok()),
            // The other direction: a connection the Mac accepted on a
            // published port arrives as a vsock stream naming the port, and
            // is carried to the guest address Docker publishes on.
            "--inbound" => inbound = args.next().and_then(|v| v.parse().ok()),
            // Answers DNS on the given address by carrying each query to the
            // host over one vsock stream; the Mac's own resolver answers.
            "--dns" => dns = args.next(),
            // Takes the UDP datagrams netfilter redirects to it and carries
            // every flow to the host over one vsock stream (see udp.rs).
            "--udp-proxy" => udp_proxy = args.next().and_then(|v| v.parse().ok()),
            // The other direction for UDP: the host's flows to published
            // UDP ports arrive on one vsock stream (see udp_inbound.rs).
            "--udp-inbound" => udp_inbound = true,
            // USB devices from the Mac: each on a vsock stream, attached to
            // vhci-hcd, with /dev/serial/by-id kept (see usb.rs).
            "--usb" => usb = args.next().and_then(|v| v.parse().ok()),
            // Once, before dockerd: waits for the devices the Mac attaches at
            // boot (`lighter.usb_expect=`), so no container starts without one.
            "--usb-expect" => {
                usb::wait_expected();
                return std::process::ExitCode::SUCCESS;
            }
            // What host-network containers listen on, once, as the
            // control verb answers it: for looking from a shell.
            "--listeners" => {
                print!("{}", listeners::report());
                return std::process::ExitCode::SUCCESS;
            }
            "--bpf-rollback-test" => {
                return match sockmap::check_failed_join() {
                    Ok(()) => std::process::ExitCode::SUCCESS,
                    Err(error) => { eprintln!("sockmap rollback: {error}"); std::process::ExitCode::FAILURE }
                };
            }
            "--bpf-probe" => {
                sockmap::probe();
                return std::process::ExitCode::SUCCESS;
            }
            other => {
                eprintln!("lighter-agent: unknown argument {other}");
                return std::process::ExitCode::from(2);
            }
        }
    }

    if let Some(port) = tcp_proxy {
        return serve_tcp_proxy(port);
    }
    if let Some(port) = usb {
        return usb::serve(port);
    }
    if let Some(port) = inbound {
        return serve_inbound(port);
    }
    if let Some(port) = udp_proxy {
        // One proxy per family, each with its own stream to the host: a
        // v4 socket and a v6-only socket on the same port, the flows of
        // each on their own mux.
        let stream = || match vsock::connect(udp::UDP_PORT) {
            Ok(fd) => {
                let _ = vsock::set_buffer(&fd, STREAM_WINDOW);
                Ok(Fd(fd))
            }
            Err(e) => {
                eprintln!("lighter-agent: udp stream to host refused: {e}");
                Err(e)
            }
        };
        let (Ok(host4), Ok(host6)) = (stream(), stream()) else {
            return std::process::ExitCode::FAILURE;
        };
        std::thread::spawn(move || {
            if let Err(e) = udp::serve(port, host6, true) {
                eprintln!("lighter-agent: udp proxy (v6): {e}");
            }
        });
        return match udp::serve(port, host4, false) {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("lighter-agent: udp proxy: {e}");
                std::process::ExitCode::FAILURE
            }
        };
    }
    if udp_inbound {
        let host = match vsock::connect(udp_inbound::UDP_INBOUND_PORT) {
            Ok(fd) => fd,
            Err(e) => {
                eprintln!("lighter-agent: udp inbound stream to host refused: {e}");
                return std::process::ExitCode::FAILURE;
            }
        };
        let _ = vsock::set_buffer(&host, STREAM_WINDOW);
        return match udp_inbound::serve(Fd(host)) {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("lighter-agent: udp inbound: {e}");
                std::process::ExitCode::FAILURE
            }
        };
    }
    if let Some(addr) = dns {
        return serve_dns(&addr);
    }
    if target.is_none() && !echo && !control {
        eprintln!("lighter-agent: one of --to <path>, --echo, --control or --tcp-proxy <port> is required");
        return std::process::ExitCode::from(2);
    }

    if control {
        std::thread::spawn(bound_container_cache);
        // The clock, as soon as there is an agent to ask for it: the seed on
        // the command line is a whole second old before the kernel starts.
        std::thread::spawn(|| {
            for attempt in 0..50u32 {
                match sync_clock_from_host() {
                    Ok(trip) => {
                        println!("AGENT clock=set trip_us={} attempt={attempt}", trip / 1000);
                        return;
                    }
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
                }
            }
            println!("AGENT clock=unset");
        });
    }

    let listener = match VsockListener::bind(port) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("lighter-agent: cannot bind vsock port {port}: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };

    // The line the gate waits for. Printed only once the socket is bound, so
    // seeing it means a connection now would be accepted rather than refused.
    println!("AGENT listening port={port}");

    if let Some(path) = target {
        return streams::serve(listener.into_fd(), streams::Route::Unix(path.into()), stream_env(None));
    }
    if control {
        listeners::keep();
        loopback::start((std::net::Ipv4Addr::new(192, 168, 127, 2), DNS_LISTEN).into());
    }
    loop {
        let stream = match listener.accept() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("lighter-agent: accept failed: {e}");
                continue;
            }
        };
        if control {
            let _ = vsock::set_buffer(&stream, STREAM_WINDOW);
        }
        let spawned = std::thread::Builder::new().spawn(move || if control { serve_control(stream) } else { echo_back(stream) });
        if let Err(e) = spawned {
            // One request refused; the next may find a thread.
            eprintln!("lighter-agent: no thread for a request: {e}");
        }
    }
}

/// Return free memory throughout the workload lifecycle. Proactive file-cache
/// trimming waits for an empty container hierarchy: a quiet process can still
/// need its executable and mapped files, including pages charged to the engine.
fn bound_container_cache() {
    let Some(mut total) = mem_total() else { return };
    // With a virtio-mem range the guest's size is the host's to set, from
    // the lines this loop sends: `MemTotal` is read again each tick because
    // it moves.
    // A device bound to the driver, not the driver: every kernel has the
    // driver, and a fixed machine taken for a range offered its spare to the
    // balloon below eight gigabytes and throttled its containers (m6, the
    // M1, 2026-09-25).
    let range = virtio_mem_device();
    let dynamic = range.is_some();
    let containers = "/sys/fs/cgroup/docker";
    // A bound on the containers' cache while they work, on guests with the
    // RAM for it: a quarter of RAM from eight gigabytes up, none below, and
    // `lighter.cachebound=<MiB>` on the command line to say otherwise (0
    // for none). An install's working set is a gigabyte or two and fits;
    // what the bound evicts is the stale cache of the builds before it,
    // which the suite's sequence otherwise grows to the whole of RAM —
    // a 16 GiB guest read 17 GB in Activity Monitor through an install
    // against OrbStack's 5.5, whose guest is sized dynamically. On the M1's
    // 4 GiB guests a bound at half or three quarters of RAM was measured to
    // cost an install a third, so small guests keep none. An eighth on the
    // 16 GiB guest was measured too: pnpm 4.2–7.9 s against 3.8–4.3, a
    // working set larger than two gigabytes paid on every page. It shipped
    // by accident for a morning (the UDP commit carried it), which is what
    // the pnpm regressions of 2026-09-04's memory runs were.
    //
    // Opt-in only (`lighter.cachebound=<MiB>`), never a default: on a daily
    // driver the containers' cgroup is every container the user runs at
    // once — Postgres, dev servers, brokers — and a shared ceiling there
    // is `memory.high` throttling the lot. A 24 GiB machine carrying the
    // benchmark's bound had 36 tasks in D state, a load of 80, every
    // health check failing and 782,575 throttle events before the bound
    // was lifted by hand. The benchmark asks for it on its own command
    // line; a machine that did not ask keeps its cache.
    let trims = cmdline_value("lighter.trim").is_none_or(|v| v != 0);
    // `lighter.balloonmin=<GiB>` lowers the line below which the balloon is
    // not offered memory (eight gigabytes), for the A/B on a small guest.
    let balloon_min = cmdline_value("lighter.balloonmin").map(|g| g << 30).unwrap_or(8 << 30);
    let bound = cmdline_value("lighter.cachebound")
        .map(|mib| mib << 20)
        .unwrap_or(0);
    // Init creates the containers' parent. Retry the opt-in bound until its
    // memory controller is available.
    let mut bounded = bound == 0;
    let always_fast = std::fs::read_to_string("/proc/cmdline")
        .map(|c| c.split_whitespace().any(|w| w == "lighter.reporting=fast"))
        .unwrap_or(false);
    if always_fast {
        set_reporting(100, 5, Compaction::Full);
    }
    // `lighter.reporting_order=<n>`: the smallest order reporting returns at
    // rest. Five (128 KiB runs) rather than the kernel's nine (two
    // megabytes): while containers run, reporting is the only path that
    // gives the host anything back, and the runs a trim leaves under two
    // megabytes were 130 MB the Mac kept under the m8 stack for as long as
    // it ran (order 5 sat at 837–904 MB across half an hour where 9 sat at
    // 966–1033, both creeping the same 67 MB, which is the cache growing);
    // the install cases read level and the memory case 120 MiB lower at
    // rest. The hurried setting after a trim was already five.
    // Three since 0.7.2, two host pages: with one memory zone nothing
    // unplugs the fragments an install leaves, and reporting them at 128 KiB
    // left 150 MiB more on the M1 and 50–90 on the M5 a minute after the
    // build than at 32 KiB (six runs each, 2026-09-21); 16 KiB gained
    // nothing further and reports twice as often.
    let rest_order = cmdline_value("lighter.reporting_order")
        .map(|o| o as u32)
        .unwrap_or(3);
    // The kernel's own order, two megabytes, while the containers work.
    // `lighter.churn_order=<n>` changes it, for the A/B (#112).
    let churn_order = cmdline_value("lighter.churn_order")
        .map(|o| o as u32)
        .unwrap_or(9);
    // The rest settings from the start, not from the first trim: the kernel
    // boots with proactive compaction at 20.
    if !always_fast {
        set_reporting(2000, rest_order, Compaction::Off);
    }
    let mut reporting = memory_policy::ReportingOrder::new(!always_fast);
    // Ticks since the containers last used half a core (the rest order's mark).
    let mut light_for = 0u32;
    // The engine's cgroup (init puts dockerd there): the image layers it
    // extracted, and whatever else it read, charged where a trim can reach.
    let engine = "/sys/fs/cgroup/engine";
    let mut idle_for = 0u32;
    let mut idle_trim = IdleTrim::default();
    // The hourly pass over idle page cache (`idle.rs`); `lighter.idle_age=<s>`
    // shortens the hour for the gate, 0 leaves it off.
    let idle = idle::Idle::start(
        cmdline_value("lighter.idle_age").unwrap_or(idle::IDLE_HORIZON_SECS),
        range.as_deref(),
    );
    // The loop that keeps the containers' cache near their working set
    // while they run (`warm.rs`): the one policy here that does not wait
    // for them to stop. The floors are the trims' resting levels, so what
    // an empty guest is trimmed to is what a busy one is never taken under.
    // `lighter.warm=0` leaves it off, for the A/B.
    if cmdline_value("lighter.warm").is_none_or(|v| v != 0) {
        warm::start(
            vec![
                warm::Group { path: containers.into(), floor: total / 64 },
                warm::Group { path: engine.into(), floor: 8 << 20 },
            ],
            compact_once,
        );
    }
    // With a range, the containers' throttle and the stall that answers it
    // (`throttle.rs`); not beside the opt-in cache bound, which owns the
    // same file.
    let wake = std::sync::Arc::new(throttle::Wake::default());
    let mut edge = (dynamic && bound == 0).then(|| {
        throttle::Stall::watch(wake.clone());
        throttle::Throttle::new(containers)
    });
    let mut at_edge = false;
    let mut last = container_cpu_usec(containers);
    let mut memory_stream: Option<OwnedFd> = None;
    let mut last_offer: Option<[u8; 32]> = None;
    let mut global_reclaim = memory_policy::GlobalReclaim::default();
    let mut cpu_last = guest_cpu_usec();
    let mut quiet_for = 0u32;
    // Whether a trim has left reporting hurried, so the restore below is a
    // latch and not a mark: once the counter steps by four it can pass its
    // mark without landing on it, and did — a guest that had trimmed sat idle
    // with reporting at 100 ms and compaction at full strength until its
    // next container.
    let mut hurried = always_fast;
    // The tick at which a trim's burst moves from the bulk to the
    // fragments: reporting hurried at order 5 first, then at the rest
    // order. Zero while no burst is in its first phase.
    let mut fragments_at = 0u32;
    // Quarter-second ticks: the offer to the host waits for two seconds of
    // idle, and a one-second tick put the first offer three seconds after
    // the last container stopped — past the moment anything looking at the
    // machine five seconds after its work would read.
    loop {
        // A quarter-second tick while anything is happening; one a second
        // once the guest has been idle ten seconds. Each tick is a timer
        // wakeup for a vCPU and, above eight gigabytes, a message to the
        // host: four a second of each on a machine doing nothing. The
        // counters step by four so the marks they are compared against
        // (the trims, the reporting rate after them) fall where they did.
        let step = if idle_for >= 10 * TICKS_PER_SEC && quiet_for >= 10 * TICKS_PER_SEC { 4 } else { 1 };
        wake.sleep(std::time::Duration::from_millis(step as u64 * 1000 / TICKS_PER_SEC as u64));
        // Under a megabyte is DAMON's own sampling: the ten pages a minute
        // it marks old for the region estimate this does not use, evicted
        // when the pass finds them. Not an eviction, and not an offer.
        if let Some(evicted) = idle.take()
            && evicted >= 1 << 20
        {
            // What the pass freed is in pieces the size of the files that
            // held it; compacted, reporting returns it within seconds: on
            // the M1's gate, 2227 of 2258 MiB evicted were back with the
            // host fifteen seconds later, with the range in and no balloon.
            // A balloon offer beside it was tried and dropped: the offer is
            // "beyond what the balloon holds", so lines a quarter-second
            // apart compounded it to three times the eviction, and with
            // containers running the balloon then stood in the next one's
            // way.
            compact_until_reportable();
            println!(
                "AGENT idle: evicted {} MiB untouched for {}",
                evicted >> 20,
                idle::horizon_text(idle.horizon_secs())
            );
        }
        if dynamic {
            total = mem_total().unwrap_or(total);
        }
        if let Some(edge) = edge.as_mut() {
            at_edge = edge.tick(total, mem_available().unwrap_or(0));
        }
        if !bounded && std::path::Path::new(containers).exists() {
            bounded = std::fs::write(format!("{containers}/memory.high"), bound.to_string()).is_ok();
            // The engine's cache (image layers) bounded too, at an eighth of
            // the containers': measured at a quarter of RAM for the
            // containers alone, the sequence still read ten gigabytes.
            let _ = std::fs::write(format!("{engine}/memory.high"), (bound / 8).to_string());
        }
        let now = container_cpu_usec(containers);
        let used = now.saturating_sub(last);
        last = now;
        idle_for = if used < step as u64 * 50_000 / TICKS_PER_SEC as u64 { idle_for + step } else { 0 };
        let populated = memory_policy::populated(std::path::Path::new(containers));
        let trim_due = idle_trim.tick(populated, idle_for > 0, step);
        let heavy = used >= step as u64 * 500_000 / TICKS_PER_SEC as u64;
        light_for = if heavy { 0 } else { light_for + step };
        // Freed memory goes back at reporting's idle rate for a while after
        // a trim, and at its churn rate again once the containers work or
        // the burst is over (guest kernel patch 0019).
        // `lighter.reporting=fast` on the command line keeps reporting
        // hurried throughout, to measure what the churn of an install
        // costs against the footprint it holds while waiting to re-report.
        if hurried && !always_fast
            && (populated || idle_for == 0 || idle_trim.elapsed_ticks() >= TRIM_AFTER[1] + 17 * TICKS_PER_SEC)
        {
            set_reporting(2000, if heavy { churn_order } else { rest_order }, Compaction::Off);
            hurried = false;
            fragments_at = 0;
            reporting.reset(!heavy);
        } else if hurried && fragments_at != 0 && idle_trim.elapsed_ticks() >= fragments_at {
            // The burst's second phase: the bulk is back, the fragments go
            // at the same pace at the rest order. Lowering the order is
            // what asks the kernel to report runs already free (patch
            // 0035); at the rest pace they would wait for the next free
            // large enough to ask, which on an idle guest was longer than
            // the minute the Mac is measured over.
            set_reporting(100, rest_order, Compaction::Full);
            fragments_at = 0;
        }
        // The rest order only at rest. Reporting 128 KiB runs while an
        // install runs is a treadmill: every two seconds it hands back what
        // the install just freed, the allocator then prefers pages it has
        // never touched to the reported ones, and the guest walks through
        // its whole range. Rest is judged by heavy use, not by the idle
        // mark above: a day's stack answers health checks every few
        // seconds, enough container CPU to keep that mark from ever being
        // reached (ten minutes under the m8 stack never read the rest
        // order), and nothing like an install, which saturates a core. So
        // the churn order once the containers have used half a core in a
        // tick, and the rest order once they have been under that for eight
        // seconds.
        //
        // And a drain each minute the churn order lasts (`ReportingOrder`):
        // everything free down to the rest order, reported at once (a delay
        // under 2000 ms takes each free list whole in one cycle, and
        // lowering the order starts the cycle, patch 0035), then the churn
        // order again (#112). On the M1 under a load freeing 150 MiB a minute
        // in short runs, each drain took the footprint down 75-150 MiB, for
        // 3 s of VMM CPU in fifteen minutes; installs read as before
        // (docs/guest-memory-2026-09-20.md).
        if !always_fast && !hurried {
            match reporting.tick(heavy, light_for, step) {
                Some(memory_policy::Reporting::Rest) => set_reporting(2000, rest_order, Compaction::Off),
                Some(memory_policy::Reporting::Churn) => set_reporting(2000, churn_order, Compaction::Off),
                // Not with the hurried setting's full compaction: that is
                // for a guest whose containers just stopped, and these are
                // working.
                Some(memory_policy::Reporting::Drain) => set_reporting(100, rest_order, Compaction::Off),
                None => {}
            }
        }
        // Two seconds idle: offer the host what is free beyond a reserve,
        // through the balloon (`memory_guest` on the host side). What the
        // containers freed while they worked sits in the free lists in
        // file-sized pieces that reporting cannot return without a
        // compaction pass, and a pass costs the next command; the balloon
        // takes pages at host-page size from any free list. The offer is
        // withdrawn — the whole balloon asked back — the moment the
        // containers work again or free memory falls under the reserve.
        // The offer does not wait for the containers: free memory beyond the
        // reserve is free whatever they are doing, and taking it costs only a
        // fault on reuse. (Waiting for them was measured: a stopped
        // container's cgroup stays populated past its exit, its teardown
        // shows CPU for two seconds more, and the offer came four seconds
        // after the last case where anything looking at the machine looks
        // at five.) The release, though, is theirs: only work that is
        // running and short of memory asks the balloon back.
        // The offer waits for the guest as a whole to be idle — a second of
        // its CPU under a tenth of a core — not for the containers' cgroup,
        // which outlives a container's exit by seconds. An offer made while
        // work ran seesawed a 4 GiB guest: the work's next allocation
        // tripped the release, the next tick offered everything again, three
        // gigabytes moved every second and a half and copy-tree took twice
        // as long. The release stays with active work short of memory.
        let active = idle_for == 0 && populated;
        let busy = guest_cpu_busy(&mut cpu_last);
        quiet_for = if busy < step as u64 * 100_000 / TICKS_PER_SEC as u64 { quiet_for + step } else { 0 };
        // Three seconds of it, not one: a second's pause between two
        // commands is the suite's gap between cases, and an offer made in
        // it had the next case deflating the balloon and faulting on every
        // page it touched — copy-tree 7.4 s against 5.2 on the M1. Three is
        // longer than the gap and inside the five seconds after work that a
        // footprint is read at.
        //
        // Guests of eight gigabytes and up. On a 4 GiB guest the reserve is
        // a large share of RAM and the balloon broke even against reporting
        // alone: the peak 600 MB better, the minute reading 500 MB worse,
        // one install a tenth slower; the 16 GiB guest gains on every
        // reading. Below the line reporting and the trims are the policy.
        // The line goes whatever the guest's size: need, release and the
        // stall averages are the host's only word from inside, and a ramp
        // that never hears "fine" never moves (m6, the M1, 2026-09-21).
        // Only the offer of spare memory is for guests of eight gigabytes
        // and up, where the balloon beat reporting alone.
        {
            offer_memory(
                &mut memory_stream,
                &mut last_offer,
                total,
                // Offers of spare memory: always with a range to shrink
                // (the idle guest's first way of giving memory back), and
                // to the balloon alone from eight gigabytes up, where it
                // beat reporting alone. Without this the m6 guest, 7930 MiB
                // of 8192 configured, never offered and its range never
                // left (2026-09-21).
                dynamic || total >= balloon_min,
                active,
                // Quiet, or nothing running and the containers eight seconds
                // idle: the quiet rule protects running work from a seesaw,
                // and with no container there is none to protect. Eight was
                // the second trim's moment; the trims now wait half a minute
                // (TRIM_AFTER) and this does not follow them: it offers only
                // what is already free, so it need not wait for the cache.
                quiet_for >= 3 * TICKS_PER_SEC
                    || (!populated && idle_trim.elapsed_ticks() >= 8 * TICKS_PER_SEC),
                !populated,
                // Busy: the guest's CPU was not quiet this tick. A need
                // is work that is short, not a guest that is merely low.
                quiet_for == 0,
                // The containers met the throttle's edge: a need whatever
                // the CPU says, since what is throttled sleeps.
                at_edge,
                &mut global_reclaim,
            );
        }
        // Image extraction charges shared file pages to the engine. A running
        // container can map those pages without owning their charge, so neither
        // cgroup's cache is disposable merely because container CPU is quiet.
        // Trim only after half a minute with no populated descendants (TRIM_AFTER).
        if !trims || !trim_due {
            continue;
        }
        let (floor, engine_floor) = (total / 64, 8 << 20);
        // Both trims take file cache only: a workload's memory is never
        // swapped behind its back, and neither is the engine's — swapping
        // dockerd and containerd into zram here read 60 MiB less at idle
        // and cost the next docker command after three quiet seconds their
        // swap-in, 450–1131 ms for a container start after a suite of
        // installs. zram stays for a guest with nothing left.
        for (cgroup, resting, swappiness) in [(containers, floor, 0), (engine, engine_floor, 0)] {
            // A new container may have arrived since the tick's population
            // read. Recheck before each potentially blocking reclaim request.
            if memory_policy::populated(std::path::Path::new(containers)) {
                break;
            }
            let current = std::fs::read_to_string(format!("{cgroup}/memory.current"))
                .ok()
                .and_then(|c| c.trim().parse::<u64>().ok())
                .unwrap_or(0);
            if current > resting {
                let _ = std::fs::write(
                    format!("{cgroup}/memory.reclaim"),
                    format!("{} swappiness={swappiness}", current - resting),
                );
            }
        }
        // What the trim freed is in pieces the size of the files that held
        // it; the balloon takes the bulk of it as it is, a host page at a
        // time, through the offer above. What it leaves — the reserve, an
        // eighth of RAM — is reporting's: hurried for a while and compacted
        // into reportable runs, as before the balloon. On a 4 GiB guest the
        // reserve alone read 600 MB more at a minute without this.
        // The burst after a trim reports at order 5 first whatever the rest
        // order: at 3 the walk over a 12 GiB guest's free lists was still
        // under way fifteen seconds after an install (3803 MiB against 1745
        // on the M5, 2026-09-21: four reports for every one at 5, each a
        // round trip to the host), where 5 has the bulk back in seconds.
        // Four seconds of ticks later the fragments go at the rest order,
        // still hurried (the second phase above): left to the rest pace they
        // read 1872 MiB a minute after the install against 1349 with the
        // whole burst at 3.
        if !memory_policy::populated(std::path::Path::new(containers)) {
            set_reporting(100, 5, Compaction::Full);
            hurried = true;
            fragments_at = idle_trim.elapsed_ticks() + 4 * TICKS_PER_SEC;
            compact_until_reportable();
        }
    }
}

/// The host port that takes the guest's memory offer.
const MEMORY_PORT: u32 = 2381;

/// Busy CPU time of the whole guest since the last call, in microseconds
/// of core (user, system and interrupt time from `/proc/stat`).
fn guest_cpu_busy(last: &mut u64) -> u64 {
    let now = guest_cpu_usec();
    let busy = now.saturating_sub(*last);
    *last = now;
    busy
}

fn guest_cpu_usec() -> u64 {
    let stat = std::fs::read_to_string("/proc/stat").unwrap_or_default();
    let Some(line) = stat.lines().next() else { return 0 };
    let fields: Vec<u64> = line.split_whitespace().skip(1).filter_map(|f| f.parse().ok()).collect();
    // user nice system idle iowait irq softirq steal: everything but idle
    // and iowait, in jiffies at USER_HZ (100), to microseconds.
    let busy: u64 = fields.iter().enumerate().filter(|(i, _)| *i != 3 && *i != 4).map(|(_, v)| *v).sum();
    busy * 10_000
}

/// Sends only what changed: the host keeps the last offer until the next,
/// so an idle guest repeating itself four times a second was four host
/// wakeups a second for nothing. A reconnect resends.
fn offer_memory(
    stream: &mut Option<OwnedFd>,
    last: &mut Option<[u8; 32]>,
    total: u64,
    offers: bool,
    active: bool,
    quiet: bool,
    nothing_runs: bool,
    busy: bool,
    stalled: bool,
    global_reclaim: &mut memory_policy::GlobalReclaim,
) {
    let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let field = |name: &str| -> u64 {
        meminfo
            .lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|kb| kb.parse::<u64>().ok())
            .unwrap_or(0)
            >> 10
    };
    let (avail, free) = (field("MemAvailable:"), field("MemFree:"));
    let (psi_some, psi_full) = memory_stall();
    // An eighth of RAM while containers run — a command starting draws on
    // it while the balloon deflates — and a sixteenth when nothing runs at
    // all: a 4 GiB guest with no container kept 512 MiB free that
    // reporting could not return in runs, 600 MB at a minute against the
    // record. A thirty-second was tried: 128 MiB left the container that
    // materializes the next case's tree without room to start.
    // A quarter with nothing running was headroom for a virtio-mem shrink to
    // migrate into. The range went in 0.7.2; a sixteenth was measured in its
    // place on the M5's 12 GiB guest and read no better a minute after an
    // install (973/996 MiB against 920/866 at the 128 KiB reporting order,
    // 869 against 832/859 at 32 KiB), so the quarter stays: the balloon's
    // take of a fragmented free list is not what the footprint waits on.
    let reserve = (total >> 20) / if nothing_runs { 4 } else { 8 };
    // Release is its own word: an offer of zero means "nothing more", and
    // the balloon holds what it has. Said as one number, the guest asked
    // for everything back each time inflation dipped it under its line,
    // and the target flapped between fourteen gigabytes and none.
    //
    // And the balloon is asked back when memory is wanted, not when a
    // container merely does something: a daily driver's idle Postgres
    // answering a query would otherwise deflate gigabytes and take them
    // again two seconds later, every time. Work draws on the reserve —
    // an eighth of RAM — and when half of it is gone the whole balloon
    // comes back at a few gigabytes a second; deflate-on-OOM stands
    // behind that.
    // Not on free memory alone: inflation toward a target computed a tick
    // ago dips free memory under the line for a moment, and a release on
    // that dip alternated with the next offer, every tick.
    // Free memory, never available memory: MemAvailable counts the page
    // cache the kernel could reclaim, and a target that counted it had the
    // balloon driver reclaiming the cache to fill itself — on a 4 GiB
    // guest every ripgrep repetition ran cold, copy-tree took four times
    // as long and pnpm twice. The cache is the trims' to give up, when the
    // containers have been idle; the balloon takes only what is already
    // free.
    let release = active && free < reserve / 2;
    // With a range to grow into, work that has less than a quarter of the
    // guest available asks for more before it is short — available, not
    // free, because the cache it could reclaim is its own working set and
    // reclaiming it is the cost this avoids. The host grows the guest.
    // And by the harm itself: pressure stall information says how much of
    // the last ten seconds every task spent waiting on memory. A tenth of
    // it is a guest that is short whatever its free counts say (the M5's
    // guest at 19:16Z on 2026-09-20 was stalling with gigabytes "free" in
    // a zone its kernel could not use). `full`, not `some`: `some` counts
    // one task's reclaim, which is the host's own reclaim request and the
    // compaction after it, and a need on it handed the balloon back the
    // moment the host had asked for it (m6b, the M1, 2026-09-21). Only
    // while the guest itself is reclaiming (`GlobalReclaim`): a container
    // at its own limit stalls the same, and growing the guest is no answer
    // to it.
    let short = global_reclaim.tick(&std::fs::read_to_string("/proc/vmstat").unwrap_or_default());
    let need = stalled || (busy && (avail < (total >> 20) / 8 || (psi_full >= 1000 && short)));
    let spare = if offers && !release && quiet && free > reserve + reserve / 4 {
        free - reserve
    } else {
        0
    };
    if stream.is_none() {
        *stream = vsock::connect(MEMORY_PORT).ok();
        *last = None;
    }
    let Some(fd) = stream.as_ref() else { return };
    let mut bytes = [0u8; 32];
    // Available and free are rounded to 16 MiB: they drift by a page or two
    // on an idle guest and would defeat the comparison; the stall averages
    // to whole percent, for the same reason.
    let coarse = |v: u64| (v & !15) as u32;
    let flags = u32::from(release) | (u32::from(need) << 1) | (u32::from(nothing_runs) << 2);
    let words = [
        spare as u32,
        coarse(avail),
        coarse(free),
        flags,
        psi_some / 100 * 100,
        psi_full / 100 * 100,
        0,
        0,
    ];
    for (i, v) in words.iter().enumerate() {
        bytes[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    if *last == Some(bytes) {
        return;
    }
    // SAFETY: a plain write of a stack buffer to a descriptor we own.
    let n = unsafe { libc::write(fd.as_raw_fd(), bytes.as_ptr().cast(), 32) };
    if n != 32 {
        *stream = None;
        *last = None;
    } else {
        *last = Some(bytes);
    }
}

/// Pressure stall information for memory, in hundredths of a percent of
/// the last ten seconds: `some` (any task stalled) and `full` (every task
/// stalled). Zero when the kernel does not account it.
/// One line, `memory total_mib=12004 available_mib=3124 free_mib=596
/// stall_some=12 blocks_256k=0`: the stall in hundredths of a percent of
/// the last ten seconds, and how many free blocks of 256 KiB or more the
/// page allocator holds — none is a fragmented guest, whose memory is
/// there but not in pieces large enough for a full-size receive buffer.
fn streams_report() -> String {
    streams_line(|route| std::fs::read_to_string(format!("/run/lighter/streams-{route}")).unwrap_or_default())
}

fn streams_line(written_by: impl Fn(&str) -> String) -> String {
    let mut line = String::from("streams");
    let mut last = String::new();
    for route in ["inbound", "outbound"] {
        let written = written_by(route);
        let (counts, refusal) = written.trim_end().split_once(" last=").unwrap_or((written.trim_end(), ""));
        line.push(' ');
        line.push_str(route);
        if !counts.is_empty() {
            line.push(' ');
            line.push_str(counts);
        }
        if last.is_empty() {
            last = refusal.to_string();
        }
    }
    format!("{line} last={last}\n")
}

fn memory_report() -> String {
    let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let field = |name: &str| -> u64 {
        meminfo
            .lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|kb| kb.parse::<u64>().ok())
            .unwrap_or(0)
            >> 10
    };
    let buddyinfo = std::fs::read_to_string("/proc/buddyinfo").unwrap_or_default();
    format!(
        "memory total_mib={} available_mib={} free_mib={} stall_some={} blocks_256k={}\n",
        field("MemTotal:"),
        field("MemAvailable:"),
        field("MemFree:"),
        memory_stall().0,
        free_blocks(&buddyinfo, 6),
    )
}

/// Free blocks of at least `2^order` pages across every zone, from
/// `/proc/buddyinfo`: a block of a higher order is that many of this one.
fn free_blocks(buddyinfo: &str, order: usize) -> u64 {
    buddyinfo
        .lines()
        .filter_map(|line| line.split_once("zone").map(|(_, rest)| rest))
        .flat_map(|rest| {
            rest.split_whitespace()
                .skip(1)
                .enumerate()
                .filter(move |(o, _)| *o >= order)
                .filter_map(move |(o, n)| Some(n.parse::<u64>().ok()? << (o - order)))
        })
        .sum()
}

fn memory_stall() -> (u32, u32) {
    let text = std::fs::read_to_string("/proc/pressure/memory").unwrap_or_default();
    (psi_avg10(&text, "some"), psi_avg10(&text, "full"))
}

fn psi_avg10(text: &str, line: &str) -> u32 {
    text.lines()
        .find(|l| l.starts_with(line))
        .and_then(|l| l.split_whitespace().find_map(|w| w.strip_prefix("avg10=")))
        .and_then(|v| {
            let (whole, frac) = v.split_once('.').unwrap_or((v, "0"));
            let frac = format!("{frac:0<2}");
            Some(whole.parse::<u32>().ok()? * 100 + frac[..2].parse::<u32>().ok()?)
        })
        .unwrap_or(0)
}

/// The virtio-mem device, if one is bound: its driver's directory holds a
/// link per device (`virtio3`), beside `bind`, `unbind` and `module`.
fn virtio_mem_device() -> Option<String> {
    std::fs::read_dir("/sys/bus/virtio/drivers/virtio_mem")
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .find(|name| name.starts_with("virtio"))
}

/// `MemAvailable`, in bytes.
fn mem_available() -> Option<u64> {
    std::fs::read_to_string("/proc/meminfo")
        .ok()?
        .lines()
        .find(|l| l.starts_with("MemAvailable:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|kb| kb.parse::<u64>().ok())
        .map(|kb| kb * 1024)
}

/// `MemTotal`, in bytes.
fn mem_total() -> Option<u64> {
    std::fs::read_to_string("/proc/meminfo")
        .ok()?
        .lines()
        .find(|l| l.starts_with("MemTotal:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|kb| kb.parse::<u64>().ok())
        .map(|kb| kb * 1024)
}

/// A `key=<n>` on the kernel command line, if given.
fn cmdline_value(key: &str) -> Option<u64> {
    let cmdline = std::fs::read_to_string("/proc/cmdline").ok()?;
    cmdline
        .split_whitespace()
        .find_map(|w| w.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
        .and_then(|v| v.parse().ok())
}

/// How hard the background compactor works while reporting runs.
#[derive(Clone, Copy)]
enum Compaction {
    /// None: the kernel's 20 has kcompactd wake twice a second on an idle
    /// guest to check a fragmentation score nothing is changing (2 of the 38
    /// wakeups a second an idle guest made). At rest the trims compact
    /// explicitly; while the containers work, their own allocations are
    /// what it would be competing with.
    Off,
    /// Full strength, for the hurried spell after a trim, when what was
    /// freed is wanted back in reportable runs at once.
    Full,
}

/// The kernel's delay before a free page reporting cycle (patch 0019), the
/// smallest order it reports, and how hard the background compactor works
/// meanwhile. A delay under 2000 ms also reports each free list whole in one
/// cycle, where 2000 reports a sixteenth of it a cycle.
fn set_reporting(delay_ms: u32, order: u32, compaction: Compaction) {
    let _ = std::fs::write("/sys/module/page_reporting/parameters/page_reporting_delay_ms", delay_ms.to_string());
    let _ = std::fs::write("/sys/module/page_reporting/parameters/page_reporting_order", order.to_string());
    let proactiveness = match compaction {
        Compaction::Off => "0",
        Compaction::Full => "100",
    };
    let _ = std::fs::write("/proc/sys/vm/compaction_proactiveness", proactiveness);
}

/// Runs compaction until little free memory is left below the reporting
/// order (two megabytes), a bounded number of passes.
fn compact_until_reportable() {
    for _ in 0..12 {
        let _ = std::fs::write("/proc/sys/vm/compact_memory", "1");
        if free_below_reporting_order() < 64 << 20 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

/// One pass, for the warm loop: it runs beside working containers, and a
/// pass is paid for by whatever allocates next.
fn compact_once() {
    let _ = std::fs::write("/proc/sys/vm/compact_memory", "1");
}

/// Bytes free in orders below nine, from /proc/buddyinfo, across all zones.
fn free_below_reporting_order() -> u64 {
    let Ok(text) = std::fs::read_to_string("/proc/buddyinfo") else { return 0 };
    let mut total = 0u64;
    for line in text.lines() {
        // "Node 0, zone   Normal  a b c ..." — the counts start after "zone <name>".
        let Some(pos) = line.find("zone") else { continue };
        let counts: Vec<u64> = line[pos..]
            .split_whitespace()
            .skip(2)
            .filter_map(|w| w.parse().ok())
            .collect();
        for (order, n) in counts.iter().enumerate().take(9) {
            total += n * (4096u64 << order);
        }
    }
    total
}

/// CPU time the containers have used, in microseconds, from their cgroup.
fn container_cpu_usec(cgroup: &str) -> u64 {
    std::fs::read_to_string(format!("{cgroup}/cpu.stat"))
        .ok()
        .and_then(|stat| {
            stat.lines()
                .find(|l| l.starts_with("usage_usec "))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
}

/// The host's vsock port for outbound streams.
const STREAM_PORT: u32 = 2377;

/// A joined socket's peer is a container. One removed while a connection
/// stands never answers again, and nothing tells the socket so: its unsent
/// bytes retransmit until TCP's own limit, a quarter of an hour, and for
/// all of it the redirect into it is a backlog worker retrying (guest
/// kernel patch 0025 for what each retry costs). Data unacknowledged for
/// thirty seconds ends the connection instead. A peer alive and merely not
/// reading keeps acknowledging the probes and is not touched.
fn ends_with_its_peer(fd: libc::c_int) {
    let ms: libc::c_uint = 30_000;
    // SAFETY: a live socket descriptor; the option value is the size given.
    unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_USER_TIMEOUT,
            &ms as *const libc::c_uint as *const libc::c_void,
            std::mem::size_of_val(&ms) as libc::socklen_t,
        );
    }
}

/// The kernel-side join for streams, if this kernel and this boot allow
/// it (`lighter.nosockmap` on the command line keeps the copying path).
fn joiner() -> Option<&'static sockmap::Joiner> {
    static JOINER: std::sync::OnceLock<Option<sockmap::Joiner>> = std::sync::OnceLock::new();
    JOINER
        .get_or_init(|| {
            let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
            if cmdline.split_whitespace().any(|w| w == "lighter.nosockmap") {
                return None;
            }
            match sockmap::Joiner::new() {
                Ok(j) => {
                    println!("AGENT sockmap=on");
                    Some(j)
                }
                Err(e) => {
                    eprintln!("lighter-agent: streams copy in this process: {e}");
                    None
                }
            }
        })
        .as_ref()
}


/// The credit window a stream advertises: a millisecond of a fast link.
const STREAM_WINDOW: u64 = 8 << 20;

/// Where a redirected connection was really going, from conntrack.
///
/// netfilter's REDIRECT rewrote the destination to this machine and kept the
/// original in the connection's conntrack entry; SO_ORIGINAL_DST reads it
/// back. IPv4 first, then IPv6, because a socket accepted on a dual-stack
/// listener answers one or the other and nothing says which in advance.
fn original_destination(fd: libc::c_int) -> Option<(std::net::IpAddr, u16)> {
    const SOL_IP: libc::c_int = 0;
    const SOL_IPV6: libc::c_int = 41;
    const SO_ORIGINAL_DST: libc::c_int = 80;
    let mut v4: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::sockaddr_in>() as libc::socklen_t;
    // SAFETY: the buffer is a sockaddr_in and `len` its size.
    if unsafe { libc::getsockopt(fd, SOL_IP, SO_ORIGINAL_DST, std::ptr::addr_of_mut!(v4).cast(), &mut len) } == 0 {
        let ip = std::net::Ipv4Addr::from(u32::from_be(v4.sin_addr.s_addr));
        return Some((ip.into(), u16::from_be(v4.sin_port)));
    }
    let mut v6: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::sockaddr_in6>() as libc::socklen_t;
    // SAFETY: the buffer is a sockaddr_in6 and `len` its size.
    if unsafe { libc::getsockopt(fd, SOL_IPV6, SO_ORIGINAL_DST, std::ptr::addr_of_mut!(v6).cast(), &mut len) } == 0 {
        let ip = std::net::Ipv6Addr::from(v6.sin6_addr.s6_addr);
        return Some((ip.into(), u16::from_be(v6.sin6_port)));
    }
    None
}

/// Accepts the connections netfilter redirects here and carries each to the
/// host as one vsock stream, the destination in a fixed header first.
///
/// TCP as streams, not packets: the guest's own kernel terminates the
/// container's connection and the host's kernel originates the real one, so
/// the only thing crossing the boundary is bytes, with no stack in between
/// to get wrong. The header is what the host needs to dial: a family byte,
/// sixteen bytes of address (IPv4 in the first four), and the port.
fn serve_tcp_proxy(port: u16) -> std::process::ExitCode {
    let listener = match std::net::TcpListener::bind((std::net::Ipv6Addr::UNSPECIFIED, port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("lighter-agent: cannot bind tcp port {port}: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    println!("AGENT tcp-proxy port={port}");
    streams::CARRIED.publish("/run/lighter/streams-outbound");
    streams::serve(OwnedFd::from(listener), streams::Route::Outbound, stream_env(joiner()))
}

/// How the stream loop reaches the Mac and reads a redirected connection's
/// destination, in the guest.
fn stream_env(joiner: Option<&'static sockmap::Joiner>) -> streams::Env {
    fn dial_host() -> std::io::Result<OwnedFd> {
        vsock::connect_nonblocking(STREAM_PORT)
    }
    fn destination(fd: libc::c_int) -> Option<std::net::SocketAddr> {
        original_destination(fd).map(|(ip, port)| std::net::SocketAddr::new(ip, port))
    }
    streams::Env { dial_host, destination, joiner, host_window: HOST_CONNECT_WINDOW }
}

static HOST_TIMEOUTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static HOST_LOST_REPORTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// How long a stream keeps trying to reach the host before it is refused.
///
/// A host that is paging its guest, or otherwise not running the VMM's
/// threads, answers nothing for tens of seconds and then everything: on
/// 2026-09-20 the M5 stopped for thirty seconds while macOS faulted the
/// guest's memory back in, and every connect in that window failed at the
/// kernel's two-second vsock timeout, twenty-five of them, one of which was
/// BuildKit's session, which it then deregistered and the export failed.
/// The container's connection is already accepted and its client waiting,
/// so the right answer to a slow host is to keep trying for as long as a
/// client would wait, and refuse only after that.
const HOST_CONNECT_WINDOW: std::time::Duration = std::time::Duration::from_secs(45);

/// A host that stops answering vsock connects is, from inside, a stall with
/// no visible cause: the control channel that would carry a diagnosis rides
/// the same device. So after a few streams have each tried for the whole
/// window (`HOST_CONNECT_WINDOW`) the guest reports its own state the one
/// way that still reaches the host — the console: sysrq's memory summary
/// and blocked tasks, once. Not every task's stack: that overran the
/// kernel's log buffer and lost most of all three (#84). The host, seeing
/// this line, samples its own threads.
fn host_lost() {
    use std::sync::atomic::Ordering;
    if HOST_TIMEOUTS.fetch_add(1, Ordering::Relaxed) + 1 < 3 {
        return;
    }
    if HOST_LOST_REPORTED.swap(true, Ordering::Relaxed) {
        return;
    }
    // The host watches its console for this line (`HOST_LOST`, lighter-vmm's dump.rs).
    eprintln!("lighter-agent: the host has stopped answering; dumping the guest's state to the console");
    for key in ["m", "w"] {
        let _ = std::fs::write("/proc/sysrq-trigger", key);
    }
    if let Ok(meminfo) = std::fs::read_to_string("/proc/meminfo") {
        for line in meminfo.lines().take(8) {
            eprintln!("lighter-agent: {line}");
        }
    }
}

/// The host's vsock port for DNS.
const DNS_PORT: u32 = 2379;
/// Where the resolver listens. Not 53: a socket on the guest's port 53, on
/// any address, keeps Docker from publishing port 53 (it reserves
/// `0.0.0.0:53`), and a DNS server a container publishes, Pi-hole or
/// AdGuard Home, is the one thing that must have it. Queries to
/// `192.168.127.2:53` reach this port through the guest's nat rules (init).
const DNS_LISTEN: u16 = 15353;

/// DNS for the guest and its containers, answered by the Mac's resolver.
///
/// One UDP socket here, one vsock stream to the host, queries multiplexed
/// on it as `[len u16][client id u16][query]`, replies the same way back.
/// The client id is ours, not DNS's own, because two clients may use the
/// same transaction id at once. The host forwards each query to the
/// resolver macOS is configured with — a VPN's, when one is up — so a
/// container sees the names the Mac sees.
fn serve_dns(addr: &str) -> std::process::ExitCode {
    let socket = match std::net::UdpSocket::bind((addr, DNS_LISTEN)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("lighter-agent: cannot bind dns on {addr}:{DNS_LISTEN}: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let host = match vsock::connect(DNS_PORT) {
        Ok(fd) => fd,
        Err(e) => {
            eprintln!("lighter-agent: dns stream to host refused: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let mut host_write = Fd(host);
    let Ok(mut host_read) = host_write.try_clone() else {
        return std::process::ExitCode::FAILURE;
    };
    println!("AGENT dns addr={addr} port={DNS_LISTEN}");
    // Who asked, by our id, so the reply finds its way back. Bounded and
    // overwritten in order: a reply for a forgotten query is dropped.
    let clients: std::sync::Arc<std::sync::Mutex<[Option<(std::net::SocketAddr, u16)>; 4096]>> =
        std::sync::Arc::new(std::sync::Mutex::new([None; 4096]));
    let reply_socket = match socket.try_clone() {
        Ok(s) => s,
        Err(_) => return std::process::ExitCode::FAILURE,
    };
    let reply_clients = clients.clone();
    std::thread::spawn(move || {
        let mut header = [0u8; 4];
        loop {
            if host_read.read_exact(&mut header).is_err() {
                return;
            }
            let len = u16::from_be_bytes([header[0], header[1]]) as usize;
            let id = u16::from_be_bytes([header[2], header[3]]) as usize;
            let mut reply = vec![0u8; len];
            if host_read.read_exact(&mut reply).is_err() {
                return;
            }
            let client = reply_clients.lock().expect("dns clients poisoned")[id % 4096];
            if let Some((client, original)) = client {
                // The reply carries our id; the client expects its own.
                reply[0..2].copy_from_slice(&original.to_be_bytes());
                let _ = reply_socket.send_to(&reply, client);
            }
        }
    });
    let mut buf = [0u8; 4096];
    let mut next: u16 = 0;
    loop {
        let Ok((n, from)) = socket.recv_from(&mut buf) else { continue };
        if n < 12 || n > 4000 {
            continue;
        }
        let id = next;
        next = next.wrapping_add(1) % 4096;
        let original = u16::from_be_bytes([buf[0], buf[1]]);
        clients.lock().expect("dns clients poisoned")[id as usize] = Some((from, original));
        let mut frame = Vec::with_capacity(4 + n);
        frame.extend_from_slice(&(n as u16).to_be_bytes());
        frame.extend_from_slice(&id.to_be_bytes());
        frame.extend_from_slice(&buf[..n]);
        if host_write.write_all(&frame).is_err() {
            eprintln!("lighter-agent: dns stream to host closed");
            return std::process::ExitCode::FAILURE;
        }
    }
}

/// Answers the host's inbound streams: nineteen bytes naming the address
/// Docker published on in this guest (the host knows: eth0's for a publish
/// on every interface, the address itself for one bound somewhere in
/// particular, where only Docker's proxy answers), then bytes both ways to
/// whatever Docker has there.
fn serve_inbound(port: u32) -> std::process::ExitCode {
    let listener = match VsockListener::bind(port) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("lighter-agent: cannot bind vsock port {port}: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    println!("AGENT inbound port={port}");
    streams::CARRIED.publish("/run/lighter/streams-inbound");
    streams::serve(listener.into_fd(), streams::Route::Inbound, stream_env(joiner()))
}

/// This guest's interfaces and their addresses, as getifaddrs reports them.
fn interfaces() -> Vec<(String, std::net::IpAddr)> {
    let mut out = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills a list we free below.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return out;
    }
    let mut cursor = list;
    while !cursor.is_null() {
        // SAFETY: a live entry of the list getifaddrs returned.
        let entry = unsafe { &*cursor };
        if !entry.ifa_addr.is_null() {
            // SAFETY: ifa_name is a C string for the entry's lifetime.
            let name = unsafe { std::ffi::CStr::from_ptr(entry.ifa_name) }.to_string_lossy().into_owned();
            // SAFETY: the family says which sockaddr the pointer holds.
            let ip = match unsafe { (*entry.ifa_addr).sa_family } as libc::c_int {
                libc::AF_INET => {
                    let a = unsafe { &*(entry.ifa_addr as *const libc::sockaddr_in) };
                    Some(std::net::IpAddr::from(std::net::Ipv4Addr::from(u32::from_be(a.sin_addr.s_addr))))
                }
                libc::AF_INET6 => {
                    let a = unsafe { &*(entry.ifa_addr as *const libc::sockaddr_in6) };
                    Some(std::net::IpAddr::from(std::net::Ipv6Addr::from(a.sin6_addr.s6_addr)))
                }
                _ => None,
            };
            if let Some(ip) = ip {
                out.push((name, ip));
            }
        }
        cursor = entry.ifa_next;
    }
    // SAFETY: the list getifaddrs returned, freed once.
    unsafe { libc::freeifaddrs(list) };
    out
}

fn serve_control(stream: OwnedFd) {
    let mut reader = Fd(stream);
    let mut writer = match reader.try_clone() {
        Ok(fd) => fd,
        Err(_) => return,
    };

    let mut buffer = Vec::new();
    let mut chunk = [0u8; 256];
    loop {
        let read = match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        buffer.extend_from_slice(&chunk[..read]);
        while let Some(end) = buffer.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buffer.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line[..end]).trim().to_string();
            // The two verbs that move bytes rather than words, for measuring
            // the channel itself: `blast N` writes N bytes as fast as the
            // socket takes them, `sink N` reads N bytes and then says so.
            // Raw bytes on the line protocol's own connection, so what is
            // measured is exactly what a stream over this device costs.
            let mut words = line.split_whitespace();
            match (words.next(), words.next().and_then(|n| n.parse::<u64>().ok())) {
                (Some("blast"), Some(mut left)) => {
                    let chunk = vec![0x5au8; 256 * 1024];
                    while left > 0 {
                        let take = (chunk.len() as u64).min(left) as usize;
                        if writer.write_all(&chunk[..take]).is_err() {
                            return;
                        }
                        left -= take as u64;
                    }
                    continue;
                }
                (Some("sink"), Some(mut left)) => {
                    // Whatever followed the line in the same read is data.
                    let have = buffer.len().min(left as usize);
                    buffer.drain(..have);
                    left -= have as u64;
                    let mut big = vec![0u8; 256 * 1024];
                    while left > 0 {
                        let want = big.len().min(left as usize);
                        match reader.read(&mut big[..want]) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => left -= n as u64,
                        }
                    }
                    if writer.write_all(b"sunk\n").is_err() {
                        return;
                    }
                    continue;
                }
                _ => {}
            }
            // The one verb that keeps the connection: what host-network
            // containers listen on, now and each time it changes.
            if line == "watch-listeners" {
                listeners::watch(&mut writer, || peer_gone(&reader.0));
                return;
            }
            let reply = handle_control(&line);
            if writer.write_all(reply.as_bytes()).is_err() {
                return;
            }
        }
        if buffer.len() > 4096 {
            // Nothing legitimate is this long; a peer sending it is confused.
            return;
        }
    }
}

/// Whether a control connection's peer has hung up: an end of stream
/// waiting to be read. Bytes waiting are a peer still there.
fn peer_gone(fd: &OwnedFd) -> bool {
    let mut byte = 0u8;
    // SAFETY: peeking one byte into a buffer we own, without blocking.
    let n = unsafe { libc::recv(fd.as_raw_fd(), std::ptr::addr_of_mut!(byte).cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
    n == 0 || (n < 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EAGAIN))
}

/// init's record of restarted agents, one line of arguments per restart, as
/// `name=count` in the order each first restarted.
fn agent_restarts(record: &str) -> String {
    let mut counts: Vec<(String, u32)> = Vec::new();
    for line in record.lines() {
        let Some(name) = line.split_whitespace().next().map(|w| w.trim_start_matches('-')) else { continue };
        let name = if name == "port" { if line.contains("--control") { "control" } else { "docker" } } else { name };
        match counts.iter_mut().find(|(n, _)| n == name) {
            Some((_, c)) => *c += 1,
            None => counts.push((name.to_owned(), 1)),
        }
    }
    if counts.is_empty() {
        return "none".into();
    }
    counts.iter().map(|(n, c)| format!("{n}={c}")).collect::<Vec<_>>().join(" ")
}

/// The answer to `docker-config`, from init's record: one line.
fn docker_config_report(record: Option<&str>) -> String {
    match record.map(str::trim) {
        None | Some("") => "docker-config none\n".into(),
        Some(state) => format!("docker-config {}\n", state.replace(['\n', '\r'], " ")),
    }
}

fn handle_control(line: &str) -> String {
    let mut words = line.split_whitespace();
    match (words.next(), words.next()) {
        (Some("ping"), _) => "pong\n".into(),
        // What host-network containers listen on, for the Mac to forward
        // as it does Docker's published ports (`listeners.rs`).
        (Some("listeners"), _) => listeners::report(),
        // The LAN card's state, for `lighter status` and `doctor`.
        (Some("lan"), _) => listeners::lan_report(),
        // What init made of the user's Docker settings (`~/.lighter/docker/
        // daemon.json`): `docker-config applied`, `refused <dockerd's
        // reason>`, `unmounted`, or `none` when it was given none.
        (Some("docker-config"), _) => docker_config_report(
            std::fs::read_to_string("/run/lighter/docker-config").ok().as_deref()),
        // Which agents init has had to restart, and how often: one line,
        // `restarts tcp-proxy=2 dns=1`, or `restarts none`.
        (Some("restarts"), _) => format!("restarts {}\n", agent_restarts(
            &std::fs::read_to_string("/run/lighter/agent-restarts").unwrap_or_default())),
        // How hard the warm loop may push: the host's need, which the
        // guest's own stall then limits (`warm.rs`).
        (Some("gain"), Some(gain)) => match gain.parse::<u32>() {
            Ok(gain) => {
                warm::SHARED.set_gain(gain);
                "ok\n".into()
            }
            Err(_) => "error bad gain\n".into(),
        },
        (Some("warm"), _) => warm::SHARED.report(),
        // Memory as `lighter status` and `doctor` show it: how much is
        // available, whether the guest is stalling for it, and whether it
        // is in pieces (`memory_report`).
        (Some("memory"), _) => memory_report(),
        // How streams were carried, as each stream process last wrote it
        // (`streams::Carried`): one line, since the control protocol is one,
        // `streams inbound joined=1 copied=0 refused=0 outbound joined=5
        // copied=0 refused=0 last=<error>`, a route that has written nothing
        // yet standing alone, and the last refusal published ports' if they
        // have one, else outbound's.
        (Some("streams"), _) => streams_report(),
        // The host is compressing our pages: give back that much page cache,
        // coldest first, from the cgroup every container lives in. The
        // kernel frees it in bulk and free page reporting returns it to the
        // host in runs it can take, which the balloon's scattered 4 KiB
        // pages never were.
        (Some("reclaim"), Some(amount)) => match amount.parse::<u64>() {
            Err(_) => "error bad amount\n".into(),
            Ok(mib) => {
                let current = || {
                    std::fs::read_to_string("/sys/fs/cgroup/docker/memory.current")
                        .ok()
                        .and_then(|v| v.trim().parse::<u64>().ok())
                        .unwrap_or(0)
                };
                let before = current();
                let began = Instant::now();
                let result = std::fs::write("/sys/fs/cgroup/docker/memory.reclaim", format!("{mib}M"));
                // This reclaim stalled this task, not a container: the warm
                // loop must not read it as the guest being short.
                warm::SHARED.charge_own(began.elapsed());
                let reclaimed = before.saturating_sub(current()) >> 20;
                match result {
                    Ok(()) => format!("reclaimed {reclaimed}\n"),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => format!("reclaimed {reclaimed} partial\n"),
                    Err(e) => format!("error {e}\n"),
                }
            }
        },
        // Diagnostics that touch no disk: procfs, sysfs and the kernel log
        // stay readable when a block device has wedged.
        (Some("read"), Some(path)) => match std::fs::read(path) {
            Ok(bytes) => {
                let mut out = String::from_utf8_lossy(&bytes[..bytes.len().min(1 << 16)]).into_owned();
                out.push_str("\n--end--\n");
                out
            }
            Err(e) => format!("error {e}\n--end--\n"),
        },
        // Diagnostics only: a shell command, output and exit status back.
        (Some("sh"), Some(_)) => {
            let command = line.trim_start_matches("sh").trim();
            match std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(command)
                .output()
            {
                Ok(out) => format!(
                    "{}{}\nexit={}\n--end--\n",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr),
                    out.status.code().unwrap_or(-1)
                ),
                Err(e) => format!("error {e}\n--end--\n"),
            }
        }
        // Diagnostics only: bytes of guest-physical memory, through the
        // direct map that /proc/kcore exposes.
        (Some("peek"), Some(addr)) => {
            let len = words.next().and_then(|w| w.parse().ok()).unwrap_or(16usize);
            let addr = u64::from_str_radix(addr.trim_start_matches("0x"), 16).unwrap_or(0);
            match peek_physical(addr, len.min(4096)) {
                Ok(bytes) => {
                    let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
                    format!("{}\n--end--\n", hex.join(" "))
                }
                Err(e) => format!("error {e}\n--end--\n"),
            }
        }
        (Some("kmsg"), _) => match read_kmsg() {
            Ok(text) => format!("{text}\n--end--\n"),
            Err(e) => format!("error {e}\n--end--\n"),
        },
        // The host asks on `lighter stop`: the engine down first so the data
        // disk is quiet, then sync, then power off. A machine stopped from
        // outside mid-commit (btrfs commits every 30 s) lost an image once.
        (Some("poweroff"), _) => {
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(100));
                // What it took is said on the console, because a stop that
                // waits out the whole allowance is a daemon that did not
                // answer its signal, and the log is the only place to see it.
                let _ = std::process::Command::new("/bin/sh")
                    .arg("-c")
                    .arg("t0=$(cut -d' ' -f1 /proc/uptime); pid=$(pidof dockerd); [ -n \"$pid\" ] && kill $pid; i=0; while [ $i -lt 50 ] && kill -0 $pid 2>/dev/null; do sleep 0.1; i=$((i+1)); done; state=exited; kill -0 $pid 2>/dev/null && state=alive; cpid=$(pidof containerd); [ -n \"$cpid\" ] && kill $cpid; sync; umount /var/lib/docker 2>/dev/null; sync; echo \"INIT poweroff dockerd=$state after=$((i*100))ms took=$(echo $(cut -d' ' -f1 /proc/uptime) $t0 | awk '{printf \"%dms\", ($1-$2)*1000}')\" > /dev/console; [ $i -lt 20 ] || tail -8 /var/log/dockerd.log > /dev/console")
                    .status();
                unsafe {
                    libc::sync();
                    libc::reboot(libc::LINUX_REBOOT_CMD_POWER_OFF);
                }
            });
            "ok\n".into()
        }
        // The host's nudge after a wake; whatever it used to say after the
        // word is ignored, the agent asks for the time itself.
        (Some("time"), _) => match sync_clock_from_host() {
            Ok(_) => "ok\n".into(),
            Err(e) => format!("error {e}\n"),
        },
        _ => "error unknown\n".into(),
    }
}

/// Reads guest-physical memory through `/proc/kcore`, whose largest LOAD
/// segment is the kernel's direct map of System RAM, laid out from the
/// first RAM address in `/proc/iomem`.
fn peek_physical(pa: u64, len: usize) -> Result<Vec<u8>, std::io::Error> {
    use std::io::{Seek, SeekFrom};
    let iomem = std::fs::read_to_string("/proc/iomem")?;
    let ram_start = iomem
        .lines()
        .find(|l| l.contains("System RAM"))
        .and_then(|l| l.trim().split('-').next())
        .and_then(|s| u64::from_str_radix(s.trim(), 16).ok())
        .ok_or_else(|| std::io::Error::other("no System RAM in /proc/iomem"))?;
    let mut kcore = std::fs::File::open("/proc/kcore")?;
    let mut ehdr = [0u8; 64];
    kcore.read_exact(&mut ehdr)?;
    let phoff = u64::from_le_bytes(ehdr[32..40].try_into().unwrap());
    let phentsize = u16::from_le_bytes(ehdr[54..56].try_into().unwrap()) as u64;
    let phnum = u16::from_le_bytes(ehdr[56..58].try_into().unwrap()) as u64;
    // The direct map of System RAM: the LOAD segment whose physical address
    // is the start of RAM, and the largest such (the kernel image is a
    // smaller one at the same physical address).
    let mut best: Option<(u64, u64, u64)> = None; // (offset, vaddr, memsz)
    for i in 0..phnum {
        kcore.seek(SeekFrom::Start(phoff + i * phentsize))?;
        let mut ph = [0u8; 56];
        kcore.read_exact(&mut ph)?;
        let p_type = u32::from_le_bytes(ph[0..4].try_into().unwrap());
        if p_type != 1 {
            continue;
        }
        let offset = u64::from_le_bytes(ph[8..16].try_into().unwrap());
        let vaddr = u64::from_le_bytes(ph[16..24].try_into().unwrap());
        let paddr = u64::from_le_bytes(ph[24..32].try_into().unwrap());
        let memsz = u64::from_le_bytes(ph[40..48].try_into().unwrap());
        if paddr != ram_start {
            continue;
        }
        if best.map_or(true, |(_, _, m)| memsz > m) {
            best = Some((offset, vaddr, memsz));
        }
    }
    let (offset, _vaddr, memsz) = best.ok_or_else(|| std::io::Error::other("no LOAD segment"))?;
    if pa < ram_start || pa - ram_start + len as u64 > memsz {
        return Err(std::io::Error::other("address outside System RAM"));
    }
    kcore.seek(SeekFrom::Start(offset + (pa - ram_start)))?;
    let mut buf = vec![0u8; len];
    kcore.read_exact(&mut buf)?;
    Ok(buf)
}

/// The kernel log, read record by record from `/dev/kmsg` until it has no
/// more, without blocking.
fn read_kmsg() -> Result<String, std::io::Error> {
    use std::os::fd::FromRawFd;
    let path = std::ffi::CString::new("/dev/kmsg").expect("static path");
    // SAFETY: a valid C string; the descriptor is owned below.
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: just opened, owned by nothing else.
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    let mut out = String::new();
    let mut buf = [0u8; 8192];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                out.push_str(&String::from_utf8_lossy(&buf[..n]));
                if out.len() > (1 << 18) {
                    out.drain(..out.len() - (1 << 17));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) if e.raw_os_error() == Some(libc::EPIPE) => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

/// Sets the guest's wall clock.
///
/// The machine has no real-time clock, so the guest's idea of the time comes
/// from the host at boot and then drifts — and after the Mac sleeps, it does
/// not so much drift as stop. Everything that checks a certificate breaks, and
/// the error names the certificate rather than the clock.
///
/// The clock is asked for, not pushed (the VMM's `clock.rs`): the guest's
/// monotonic clock is the host's counter and cannot drift, so one accurate
/// set is enough, and accurate means measured from this side. Three
/// questions on one connection, the answer with the shortest round trip
/// kept, and the wallclock set to that answer plus half its trip plus what
/// the monotonic clock has moved since — microseconds of error where the
/// pushed whole seconds carried half a second, the boot time and the wake
/// retries. `set_clock` was `settimeofday` with `tv_usec: 0`.
const TIME_PORT: u32 = 2382;

fn monotonic_ns() -> i128 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a valid timespec for the call's duration.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as i128 * 1_000_000_000 + ts.tv_nsec as i128
}

fn sync_clock_from_host() -> Result<i128, std::io::Error> {
    let fd = vsock::connect(TIME_PORT)?;
    let mut sock = std::fs::File::from(fd);
    let mut best: Option<(i128, i128, i128)> = None; // (host ns, at monotonic ns, round trip)
    for _ in 0..3 {
        let t1 = monotonic_ns();
        sock.write_all(&[1])?;
        let mut reply = [0u8; 12];
        sock.read_exact(&mut reply)?;
        let t2 = monotonic_ns();
        let secs = u64::from_le_bytes(reply[..8].try_into().expect("8 bytes"));
        let nanos = u32::from_le_bytes(reply[8..].try_into().expect("4 bytes"));
        let host = secs as i128 * 1_000_000_000 + nanos as i128;
        let trip = t2 - t1;
        if best.is_none_or(|(_, _, t)| trip < t) {
            best = Some((host + trip / 2, t2, trip));
        }
    }
    let (host_at_t2, t2, trip) = best.expect("three rounds");
    let now = host_at_t2 + (monotonic_ns() - t2);
    let ts = libc::timespec {
        tv_sec: (now / 1_000_000_000) as libc::time_t,
        tv_nsec: (now % 1_000_000_000) as libc::c_long,
    };
    // SAFETY: a correctly-shaped timespec for the call's duration.
    let rc = unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(trip)
}

/// Sends back whatever arrives, so the gate can prove the round trip.
fn echo_back(stream: OwnedFd) {
    let mut fd = Fd(stream);
    let mut buf = [0u8; 4096];
    loop {
        match fd.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                if fd.write_all(&buf[..n]).is_err() {
                    return;
                }
            }
        }
    }
}

/// `Read`/`Write` over a raw fd.
///
/// std has no owned-fd stream type that is not tied to a socket family it
/// knows, and vsock is not one of those.
struct Fd(OwnedFd);

impl Fd {
    fn try_clone(&self) -> std::io::Result<Fd> {
        self.0.try_clone().map(Fd)
    }
}

impl Read for Fd {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // SAFETY: reading into a buffer we own, with its true length.
        let n = unsafe { libc::read(self.0.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(n as usize)
    }
}

impl Write for Fd {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // SAFETY: writing from a buffer we own, with its true length.
        let n = unsafe { libc::write(self.0.as_raw_fd(), buf.as_ptr().cast(), buf.len()) };
        if n < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(n as usize)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    /// init's record, as one line the CLI parses (`docker_settings::Applied`).
    #[test]
    fn the_docker_settings_report_is_one_line() {
        use super::docker_config_report;
        assert_eq!(docker_config_report(None), "docker-config none\n");
        assert_eq!(docker_config_report(Some("")), "docker-config none\n");
        assert_eq!(docker_config_report(Some("applied\n")), "docker-config applied\n");
        assert_eq!(
            docker_config_report(Some("refused unable to configure the Docker daemon with file x: y\r\n")),
            "docker-config refused unable to configure the Docker daemon with file x: y\n"
        );
    }

    #[test]
    fn streams_answer_in_one_line() {
        let line = super::streams_line(|route| match route {
            "inbound" => "joined=12 copied=3 closed=1 refused=2 last=the TCP socket (CLOSE-WAIT): Operation not supported (os error 95)\n".into(),
            _ => String::new(),
        });
        assert_eq!(
            line,
            "streams inbound joined=12 copied=3 closed=1 refused=2 outbound last=the TCP socket (CLOSE-WAIT): Operation not supported (os error 95)\n"
        );
        let line = super::streams_line(|route| match route {
            "inbound" => "joined=1 copied=0 refused=0 last=\n".into(),
            _ => "joined=4 copied=1 refused=1 last=Broken pipe (os error 32)\n".into(),
        });
        assert_eq!(
            line,
            "streams inbound joined=1 copied=0 refused=0 outbound joined=4 copied=1 refused=1 last=Broken pipe (os error 32)\n"
        );
    }

    /// skwiz0d's guest at the stall (#84): 3.1 GB available and not one
    /// free block of 256 KiB in the main zone; the DMA zone held 37.
    #[test]
    fn free_blocks_count_every_zone_and_split_the_larger_orders() {
        let buddyinfo = "Node 0, zone      DMA  15395   6792   8025   4054    918    144     25      9      1      1      0 \n\
                         Node 0, zone   Normal   3291   1399   2220    679    649     67      0      0      0      0      0 \n";
        assert_eq!(super::free_blocks(buddyinfo, 6), 25 + 9 * 2 + 4 + 8);
        assert_eq!(super::free_blocks("Node 0, zone   Normal 0 0 0 0 0 0 0 0 0 0 0\n", 6), 0);
        assert_eq!(super::free_blocks("", 6), 0);
    }

    #[test]
    fn restarts_are_counted_by_agent() {
        assert_eq!(super::agent_restarts(""), "none");
        let record = "--tcp-proxy 15201\n--dns 192.168.127.2\n--tcp-proxy 15201\n--port 2376 --control\n--port 2375 --to /run/docker.sock\n";
        assert_eq!(super::agent_restarts(record), "tcp-proxy=2 dns=1 control=1 docker=1");
    }
    use super::psi_avg10;

    #[test]
    fn the_stall_average_is_read_in_hundredths() {
        let text = "some avg10=12.34 avg60=5.00 avg300=1.20 total=123456\nfull avg10=0.50 avg60=0.10 avg300=0.00 total=9\n";
        assert_eq!(psi_avg10(text, "some"), 1234);
        assert_eq!(psi_avg10(text, "full"), 50);
        assert_eq!(psi_avg10("", "some"), 0, "no accounting reads as no stall");
        assert_eq!(psi_avg10("some avg10=7 total=1\n", "some"), 700);
    }
}
