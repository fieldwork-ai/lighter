//! Checking that this Mac can run lighter, and saying what to do if not.
//!
//! Every check here exists because something failed confusingly once. The
//! entitlement one reports `HV_DENIED` from deep inside the hypervisor; the
//! missing-guest one produces a VMM that starts and exits; a stale Docker
//! context makes `docker ps` talk to something that is not running. None of
//! those errors point at their cause, which is what this is for.

use std::fmt::Write as _;

use crate::paths;

#[derive(Debug)]
pub struct Finding {
    pub ok: bool,
    pub what: String,
    pub detail: String,
    /// What to do about it, when there is something to do.
    pub remedy: Option<String>,
    /// Worth doing, not blocking: `ok` for the exit code and for `lighter
    /// start`, printed as a warning with its remedy.
    pub warn: bool,
}

impl Finding {
    pub(crate) fn good(what: &str, detail: impl Into<String>) -> Finding {
        Finding {
            ok: true,
            what: what.into(),
            detail: detail.into(),
            remedy: None,
            warn: false,
        }
    }

    fn bad(what: &str, detail: impl Into<String>, remedy: &str) -> Finding {
        Finding {
            ok: false,
            what: what.into(),
            detail: detail.into(),
            remedy: Some(remedy.into()),
            warn: false,
        }
    }
    /// Something the user should fix that nothing here can refuse to run
    /// over: a permission that macOS grants only to a machine that is
    /// running and has asked, for one.
    pub(crate) fn warn(what: &str, detail: impl Into<String>, remedy: &str) -> Finding {
        Finding {
            ok: true,
            what: what.into(),
            detail: detail.into(),
            remedy: Some(remedy.into()),
            warn: true,
        }
    }

    /// Whether the machine cannot start until this is put right. The rest
    /// are faults it runs in spite of.
    pub(crate) fn blocks_start(&self) -> bool {
        !self.ok
            && !matches!(
                self.what.as_str(),
                "docker client"
                    | "docker context"
                    | "machine"
                    | "rosetta"
                    // Starting is what mends an agent naming a release that
                    // has gone (`service::start_registered`), and one that
                    // cannot be mended only matters at login.
                    | "login agent"
                    | "lighter.sh/gpu"
                    | "lighter.sh/ane"
                    | "lighter.sh/metal"
                    | "lighter.sh/video"
                    | "local network"
            )
    }
}

/// Runs every check.
pub fn run() -> Vec<Finding> {
    examine(true)
}

/// The same before a start, without loading the Mac's PyTorch: the machine
/// does that itself, and its absence stops nothing.
pub fn before_start() -> Vec<Finding> {
    examine(false)
}

fn examine(pytorch: bool) -> Vec<Finding> {
    let mut findings = Vec::new();
    findings.push(match crate::installation::current() {
        Ok(_) => Finding::good("installation", crate::installation::describe()),
        Err(error) => Finding::bad(
            "installation",
            format!("conflicting metadata: {error}"),
            "repair this installation using its original installer before updating",
        ),
    });
    findings.push(Finding::good(
        "release versions",
        crate::installation::version_report().trim(),
    ));

    findings.push(if lighter_hv::hv_supported() {
        Finding::good("hardware virtualization", "supported")
    } else {
        Finding::bad(
            "hardware virtualization",
            "kern.hv_support is 0",
            "lighter cannot run inside another virtual machine, and needs Apple Silicon",
        )
    });

    findings.push(match std::env::current_exe() {
        Ok(exe) if is_entitled(&exe) => Finding::good("hypervisor entitlement", "present"),
        Ok(_) => Finding::bad(
            "hypervisor entitlement",
            "the binary is not signed with com.apple.security.hypervisor",
            "reinstall lighter, or run `make sign` in a checkout",
        ),
        Err(e) => Finding::bad("hypervisor entitlement", e.to_string(), "unreadable binary"),
    });

    findings.push(if lighter_vmm::rosetta::installed() {
        match lighter_vmm::rosetta::key() {
            Ok(_) => Finding::good("rosetta", "installed; amd64 containers run under Rosetta"),
            Err(e) => Finding::bad(
                "rosetta",
                format!("installed but not usable: {e}"),
                "amd64 containers will not run until lighter is updated for this Rosetta",
            ),
        }
    } else {
        // Not a fault the machine cannot start with (`start` ignores this
        // finding), but a fault: there is no emulator, so amd64 images fail
        // until Rosetta is installed.
        Finding::bad(
            "rosetta",
            "not installed; amd64 containers will not run",
            "lighter rosetta --install",
        )
    });

    findings.push(match paths::kernel() {
        Ok(path) if path.exists() => Finding::good("guest kernel", path.display().to_string()),
        Ok(path) => Finding::bad(
            "guest kernel",
            format!("missing at {}", path.display()),
            "run `make guest` in a checkout, or reinstall",
        ),
        Err(e) => Finding::bad("guest kernel", e.to_string(), "set LIGHTER_GUEST_DIR"),
    });

    findings.push(match paths::rootfs() {
        Ok(path) if path.exists() => Finding::good("guest filesystem", path.display().to_string()),
        Ok(path) => Finding::bad(
            "guest filesystem",
            format!("missing at {}", path.display()),
            "run `make guest` in a checkout, or reinstall",
        ),
        Err(e) => Finding::bad("guest filesystem", e.to_string(), "set LIGHTER_GUEST_DIR"),
    });

    // The agent starts the default home's machine and no other.
    let agent = if paths::is_default_home() {
        crate::service::configured_executable()
    } else {
        Ok(None)
    };
    match agent {
        Ok(None) => {}
        Ok(Some(exe)) if exe.exists() => {
            findings.push(Finding::good("login agent", exe.display().to_string()))
        }
        Ok(Some(exe)) => findings.push(Finding::bad(
            "login agent",
            format!("names {}, which no longer exists", exe.display()),
            "`lighter install` registers the installed release",
        )),
        Err(e) => findings.push(Finding::bad(
            "login agent",
            e.to_string(),
            "`lighter install`",
        )),
    }

    // The accelerator devices: each is on when its host component is in
    // the binary (the GPU, the Neural Engine, ggml) or on the Mac (torch).
    let config = crate::config::Config::load().unwrap_or_default();
    findings.push(
        match (config.gpu, lighter_vmm::virtio::gpu::virgl::linked()) {
            (false, _) => Finding::good("lighter.sh/gpu", "off in the configuration"),
            (true, true) => {
                Finding::good("lighter.sh/gpu", "Vulkan in containers, on the Mac's GPU")
            }
            (true, false) => Finding::bad(
                "lighter.sh/gpu",
                "this build has no renderer",
                "run `make gpu` and rebuild, or reinstall a release build",
            ),
        },
    );
    findings.push(
        match (config.ane, lighter_vmm::ane::ort::Runtime::linked()) {
            (false, _) => Finding::good("lighter.sh/ane", "off in the configuration"),
            (true, true) => Finding::good("lighter.sh/ane", "the Neural Engine, for ONNX models"),
            (true, false) => Finding::bad(
                "lighter.sh/ane",
                "this build has no ONNX Runtime",
                "run `make ane` and rebuild, or reinstall a release build",
            ),
        },
    );
    findings.push(match (config.metal, lighter_vmm::metal::linked()) {
        (false, _) => Finding::good("lighter.sh/metal", "off in the configuration"),
        (true, true) => Finding::good(
            "lighter.sh/metal",
            "ggml on the Mac's GPU, for llama.cpp and friends",
        ),
        (true, false) => Finding::bad(
            "lighter.sh/metal",
            "this build has no ggml",
            "run `make metal` and rebuild, or reinstall a release build",
        ),
    });
    findings.push(if config.video {
        Finding::good(
            "lighter.sh/video",
            "H.264 decode in containers, on the Mac's media engine (V4L2, /dev/video0)",
        )
    } else {
        Finding::good("lighter.sh/video", "off in the configuration")
    });
    findings.push(if !config.mps {
        Finding::good("lighter.sh/mps", "off in the configuration")
    } else if !pytorch {
        Finding::good("lighter.sh/mps", "looked for as the machine starts")
    } else {
        match crate::mps::find_python(&config.torch_python) {
            Ok((python, version)) => Finding::good(
                "lighter.sh/mps",
                format!(
                    "PyTorch on the Mac's GPU: torch {version} in {}",
                    python.display()
                ),
            ),
            // Not a fault: torch on the Mac is the user's choice, and without
            // it the device is simply absent. Said as a finding that passes,
            // with the way to turn it on.
            Err(why) => Finding::good(
                "lighter.sh/mps",
                format!(
                    "absent: no Python with torch and MPS ({why}); pip install torch in a Python on PATH, or `lighter config --torch-python <path>`"
                ),
            ),
        }
    });
    findings.push(match which("docker") {
        Some(path) => Finding::good("docker client", path),
        None => Finding::bad(
            "docker client",
            "not on PATH",
            "install it with `brew install docker` — lighter is the daemon, not the CLI",
        ),
    });

    findings.push(match free_space_gib() {
        Some(gib) if gib >= 10 => Finding::good("disk space", format!("{gib} GiB free")),
        Some(gib) => Finding::bad(
            "disk space",
            format!("{gib} GiB free"),
            "images and volumes live in ~/.lighter; ten gigabytes is a sensible floor",
        ),
        None => Finding::good("disk space", "unknown"),
    });

    findings.push(match crate::machine::running_pid() {
        Ok(Some(pid)) => Finding::good("machine", format!("running, pid {pid}")),
        Ok(None) => Finding::good("machine", "not running"),
        Err(e) => Finding::bad("machine", e.to_string(), "check ~/.lighter"),
    });

    if let Ok(config) = crate::config::Config::load() {
        let missing: Vec<&String> = config
            .shares
            .iter()
            .filter(|path| !std::path::Path::new(path).is_dir())
            .collect();
        findings.push(if missing.is_empty() {
            Finding::good("shared folders", config.shares.join(", "))
        } else {
            Finding::warn(
                "shared folders",
                format!(
                    "not there, so not shared: {}",
                    missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
                ),
                "connect the drive and run `lighter restart`, or remove it with `lighter config --unshare`",
            )
        });
    }

    // A published port the Mac refused is still listed by `docker ps`, with
    // nothing listening, so only the machine can say. A warning: the machine
    // retries it, and what holds the port is the Mac's to let go.
    if let Ok(Some(pid)) = crate::machine::running_pid()
        && let Ok(home) = paths::home()
        && let Ok(report) = crate::storage_status::query(&home, pid)
    {
        if let Some(shares) = &report.shares {
            let unshared = crate::mounts::running(shares);
            findings.push(if unshared.is_empty() {
                Finding::good("bind mounts", "every one from the Mac is shared")
            } else {
                Finding::warn(
                    "bind mounts",
                    format!(
                        "from folders the machine does not share, so the containers see empty folders: {}",
                        unshared
                            .iter()
                            .map(|m| format!("{} ({})", m.source, m.container))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    &unshared
                        .iter()
                        .map(|m| m.remedy())
                        .collect::<std::collections::BTreeSet<_>>()
                        .into_iter()
                        .collect::<Vec<_>>()
                        .join("; "),
                )
            });
        }
        // LAN mode: whether the machine is on the network, and if not, why
        // and what to do.
        if crate::config::Config::load().is_ok_and(|c| c.lan) {
            let state = match std::fs::read_to_string(home.join("lan-error")) {
                Ok(why) => Some(crate::machine::LanState::Missing(why.trim().to_string())),
                Err(_) => crate::machine::control("lan")
                    .ok()
                    .and_then(|r| crate::machine::LanState::parse(&r)),
            };
            findings.push(match state {
                Some(crate::machine::LanState::Address(a)) => Finding::good("LAN", format!("on the network as {a}")),
                Some(crate::machine::LanState::Waiting) => Finding::warn(
                    "LAN",
                    "the card is up, waiting for the router to lease it an address",
                    "on Wi-Fi a router may never lease one (the Mac's Wi-Fi carries one MAC); set one outside its DHCP range with `lighter config --lan-address 192.168.x.y` and `lighter restart`",
                ),
                Some(crate::machine::LanState::Declined(mac)) => Finding::warn(
                    "LAN",
                    format!("no address: the router offered the Mac's own ({mac}), as routers do for a machine bridged over Wi-Fi"),
                    "set one outside the router's DHCP range with `lighter config --lan-address 192.168.x.y` and `lighter restart`",
                ),
                Some(crate::machine::LanState::Missing(why)) => Finding::warn(
                    "LAN",
                    format!("not on the network: {why}"),
                    if crate::lan::can_bridge() {
                        "check `lighter lan status`, then `lighter restart`"
                    } else {
                        "LAN mode needs a release: a build of your own lacks com.apple.vm.networking"
                    },
                ),
                None => Finding::warn("LAN", "the machine does not say", "`lighter restart`"),
            });
        }
        // Direct access: whether the Mac reaches containers at their own
        // addresses, and which networks it does not.
        if crate::config::Config::load().is_ok_and(|c| c.direct) {
            findings.push(match crate::link::state(&home) {
                Ok(subnet) => {
                    let outside = paths::docker_socket()
                        .map(|socket| crate::link::networks_outside(&socket, subnet))
                        .unwrap_or_default();
                    if outside.is_empty() {
                        Finding::good(
                            "direct access",
                            format!(
                                "containers at their own addresses in {subnet}/16 and as NAME.{}",
                                lighter_docker::names::DOMAIN
                            ),
                        )
                    } else {
                        Finding::warn(
                            "direct access",
                            format!(
                                "the Mac reaches containers on {} by published ports only: outside {subnet}/16, made before it or with a subnet of their own",
                                outside.join(", ")
                            ),
                            "make them again without a subnet of their own: `docker compose down` then `up` for a Compose project",
                        )
                    }
                }
                Err(why) => Finding::warn(
                    "direct access",
                    format!("off: {why}"),
                    if why.contains("routes") {
                        "choose a subnet the Mac does not use with `lighter config --direct-subnet 10.x.0.0/16`, then `lighter restart`"
                    } else {
                        "`lighter restart`; or turn it off with `lighter config --direct off`"
                    },
                ),
            });
        } else {
            findings.push(Finding::good(
                "direct access",
                "off: `lighter config --direct on` reaches containers at their own addresses and as NAME.lighter.local",
            ));
        }
        findings.extend(published_ports(&report.unforwarded));
        let applied = crate::machine::control("docker-config")
            .ok()
            .and_then(|reply| crate::docker_settings::InGuest::parse(&reply));
        findings.extend(crate::docker_settings::finding(&home, applied));
        if crate::helper::old_installed() {
            findings.push(Finding::warn(
                "helper",
                "the network helper of lighter 0.13.10 and earlier is still installed, and nothing uses it",
                "`sudo lighter helper uninstall` removes it (and `sudo lighter helper install` replaces it, if you publish ports below 1024 on one address)",
            ));
        }
    }

    // Only a connect made by the machine's own process tests the machine's
    // own Local Network permission: the gateway is exempt and a shell is
    // not subject, so a check from here against the router would pass while
    // every camera, printer and NAS failed.
    findings.push({
        let identity = paths::home()
            .ok()
            .and_then(|home| crate::instance::Identity::read(&home).ok().flatten());
        let pid = identity.as_ref().map(|identity| identity.pid());
        // Outside its bundle the machine is not what macOS gives the
        // permission to, so allowing lighter in System Settings cannot help
        // it: a machine an older lighter started that way (`brew services`
        // before 0.13.9, #101), or one whose bundle could not be had.
        let outside = identity
            .and_then(|identity| identity.executable().ok())
            .filter(|exe| !crate::bundle::contains(exe));
        let (ok, detail, remedy) = match (paths::home(), outside) {
            (_, Some(exe)) => (
                false,
                format!(
                    "the machine runs as {}, outside lighter.app, which is what macOS gives Local Network permission to",
                    exe.display()
                ),
                Some(
                    "`lighter restart`, or `brew update && brew services restart lighter` if `brew services` starts it"
                        .into(),
                ),
            ),
            (Ok(home), None) => crate::localnet::doctor_finding(&home, pid),
            (Err(e), None) => (true, format!("untested: {e}"), None),
        };
        // A warning, never a failure: `lighter start` must not refuse over
        // a permission macOS grants only to a machine that is running and
        // has asked, and a gate's fresh machine is a fresh identity.
        match remedy {
            Some(remedy) if !ok => Finding::warn("local network", detail, &remedy),
            _ => Finding::good("local network", detail),
        }
    });

    // The loop that gives a working machine's idle cache back to the Mac
    // (`guest/agent/src/warm.rs`). A machine at 12 GiB "while idle" is the
    // report this row exists to answer in one read: whether the loop runs,
    // how hard the Mac is asking, and how often the guest's own stall held
    // it. An agent that predates the loop answers with an error: no row.
    if matches!(crate::machine::running_pid(), Ok(Some(_)))
        && let Some(finding) = crate::machine::control("warm")
            .ok()
            .as_deref()
            .and_then(warm_finding)
    {
        findings.push(finding);
    }

    // The guest's memory: how much is available, whether it stalls for it,
    // and whether it is in pieces. Fragmented alone is not a fault — the
    // receive buffers come from a pool (guest patch 0054) — so it is said in
    // the detail and only shortage warns.
    if matches!(crate::machine::running_pid(), Ok(Some(_)))
        && let Some(memory) = crate::machine::control("memory")
            .ok()
            .and_then(|reply| crate::machine::GuestMemory::parse(&reply))
    {
        findings.push(memory_finding(&memory));
    }

    // The vsock link's warden. A reset means a shared resource sat exhausted
    // for seconds, which the link's own rules should make impossible: it is
    // a bug, and the row asks for the report (#84).
    if let Ok(Some(pid)) = crate::machine::running_pid()
        && let Ok(home) = paths::home()
        && let Ok(report) = crate::storage_status::query(&home, pid)
        && let Some(link) = &report.link
    {
        findings.push(link_finding(link));
    }

    // How the guest carried streams: joined in its kernel, or copied by its
    // agent at a fraction of the throughput, which nothing else shows (#107).
    if matches!(crate::machine::running_pid(), Ok(Some(_)))
        && let Ok(reply) = crate::machine::control("streams")
        && let Some(finding) = streams_finding(&Carried::parse(&reply))
    {
        findings.push(finding);
    }

    // A custom home never owns the global context; its machine is reached
    // by DOCKER_HOST, and telling someone to `docker context use lighter`
    // would point them at a machine this doctor is not examining.
    if crate::paths::is_default_home() {
        findings.push(match crate::context::current() {
            Ok(Some(name)) if name == crate::context::NAME => {
                Finding::good("docker context", format!("{name} (selected)"))
            }
            Ok(Some(name)) => Finding::bad(
                "docker context",
                format!("{name} is selected, not {}", crate::context::NAME),
                "run `lighter start`, or `docker context use lighter`",
            ),
            Ok(None) => Finding::bad("docker context", "not registered", "run `lighter start`"),
            Err(e) => Finding::bad("docker context", e.to_string(), "check the docker CLI"),
        });
    } else {
        findings.push(Finding::good(
            "docker context",
            "custom home; reached by DOCKER_HOST, context not touched",
        ));
    }

    findings
}

/// The agent's `warm` line, as a row. `None` for anything that is not one.
fn warm_finding(line: &str) -> Option<Finding> {
    let mut words = line.split_whitespace();
    if words.next()? != "warm" {
        return None;
    }
    let state = words.next()?;
    let field = |name: &str| -> Option<u64> {
        line.split_whitespace()
            .find_map(|w| w.strip_prefix(name)?.strip_prefix('='))?
            .parse()
            .ok()
    };
    Some(match state {
        "on" => {
            let (periods, paused) = (field("periods")?, field("paused")?);
            Finding::good(
                "idle cache",
                format!(
                    "{} MiB returned since start; the Mac's need is {} of 20; the guest's own stall held it {} of {} periods",
                    field("reclaimed_mib")?,
                    field("gain")?,
                    paused,
                    periods,
                ),
            )
        }
        "no-psi" => Finding::warn(
            "idle cache",
            "not returned while containers run: the guest has no pressure stall information",
            "remove `psi=0` from the guest's command line",
        ),
        _ => Finding::good("idle cache", "kept while containers run (`lighter.warm=0`)"),
    })
}

fn memory_finding(memory: &crate::machine::GuestMemory) -> Finding {
    if memory.short() {
        Finding::warn(
            "guest memory",
            format!("short: {}", memory.line()),
            "give the machine more with `lighter config --memory`, or stop what it does not need",
        )
    } else {
        Finding::good("guest memory", memory.line())
    }
}

fn link_finding(link: &crate::storage_status::Link) -> Finding {
    let ended = link.closed_expired + link.connect_expired;
    if link.resets > 0 {
        let resets: Vec<&str> = link
            .recent
            .iter()
            .filter(|r| r.starts_with("reset "))
            .map(String::as_str)
            .collect();
        return Finding::warn(
            "vsock link",
            format!(
                "the watchdog reset {} connection{} holding the transmit ring: {}",
                link.resets,
                if link.resets == 1 { "" } else { "s" },
                if resets.is_empty() {
                    "see `lighter logs`".to_string()
                } else {
                    resets.join("; ")
                }
            ),
            "this is a lighter bug: please report it at https://github.com/fieldwork-ai/lighter/issues with `lighter logs`",
        );
    }
    Finding::good(
        "vsock link",
        format!(
            "no resets; {ended} abandoned connection{} removed, {} stalled peer{} slowed",
            if ended == 1 { "" } else { "s" },
            link.stalled,
            if link.stalled == 1 { "" } else { "s" },
        ),
    )
}

/// How one of the guest's stream processes carried its streams, from the
/// agent's one-line `streams` verb: `streams inbound joined=1 copied=2
/// refused=0 outbound joined=5 copied=0 refused=0 last=<error>`, a route
/// standing alone before it has carried anything, and the last refusal at the
/// end, to the end of the line.
#[derive(Debug, Default, PartialEq)]
struct Carried {
    route: String,
    joined: u64,
    copied: u64,
    /// Of those copied, the ones already closed one way when there was a
    /// byte to carry, which the kernel cannot join; none before 0.13.10.
    closed: u64,
    refused: u64,
    last: String,
}

impl Carried {
    fn parse(reply: &str) -> Vec<Carried> {
        let Some(rest) = reply.trim_end().strip_prefix("streams") else {
            return Vec::new();
        };
        let (counts, last) = rest.split_once(" last=").unwrap_or((rest, ""));
        let mut carried: Vec<Carried> = Vec::new();
        for word in counts.split_whitespace() {
            let Some((key, value)) = word.split_once('=') else {
                carried.push(Carried {
                    route: word.to_string(),
                    ..Carried::default()
                });
                continue;
            };
            let (Some(route), Ok(value)) = (carried.last_mut(), value.parse()) else {
                continue;
            };
            match key {
                "joined" => route.joined = value,
                "copied" => route.copied = value,
                "closed" => route.closed = value,
                "refused" => route.refused = value,
                _ => {}
            }
        }
        let last = last.trim();
        if let Some(route) = carried.iter_mut().find(|c| c.refused > 0) {
            route.last = last.to_string();
        }
        carried
    }
}

fn streams_finding(carried: &[Carried]) -> Option<Finding> {
    if carried.is_empty() {
        return None;
    }
    let name = |route: &str| {
        match route {
            "inbound" => "published ports",
            "outbound" => "outbound",
            other => other,
        }
        .to_string()
    };
    let parts: Vec<String> = carried
        .iter()
        .map(|c| {
            let closed = if c.closed > 0 {
                format!(" ({} of them already closed one way)", c.closed)
            } else {
                String::new()
            };
            format!(
                "{}: {} joined, {} copied{closed}",
                name(&c.route),
                c.joined,
                c.copied
            )
        })
        .collect();
    let mut detail = parts.join("; ");
    let refused: u64 = carried.iter().map(|c| c.refused).sum();
    if refused > 0 {
        let last = carried
            .iter()
            .filter(|c| c.refused > 0 && !c.last.is_empty())
            .map(|c| c.last.as_str())
            .next_back()
            .unwrap_or("see `lighter logs`");
        detail.push_str(&format!(
            "; {refused} join{} refused, the last: {last}",
            if refused == 1 { "" } else { "s" }
        ));
    }
    // Copied with nothing ever joined or refused is a guest with no kernel
    // join at all on this boot: every stream at the copying path's speed.
    // Streams already closed one way are copied on any guest.
    let never_joined = carried.iter().all(|c| c.joined == 0 && c.refused == 0)
        && carried.iter().any(|c| c.copied > c.closed);
    Some(if never_joined {
        Finding::warn(
            "streams",
            detail,
            "no stream is joined in the guest's kernel on this boot; `lighter logs` says why (\"streams copy in this process\")",
        )
    } else {
        Finding::good("streams", detail)
    })
}

/// Formats the findings the way `lighter doctor` prints them.
pub fn report(findings: &[Finding]) -> String {
    let mut out = String::new();
    for finding in findings {
        let mark = if !finding.ok {
            "FAIL"
        } else if finding.warn {
            "warn"
        } else {
            "ok  "
        };
        let _ = writeln!(out, "  {mark}  {:<24} {}", finding.what, finding.detail);
        if let Some(remedy) = &finding.remedy {
            let _ = writeln!(out, "        {remedy}");
        }
    }
    out
}

/// Whether a binary carries the hypervisor entitlement.
///
/// Asked of `codesign` rather than parsed out of the Mach-O: the entitlement
/// only counts if the signature is valid, and validating a signature by hand is
/// not something to reimplement for a diagnostic.
fn is_entitled(path: &std::path::Path) -> bool {
    let Ok(output) = std::process::Command::new("/usr/bin/codesign")
        .args(["-d", "--entitlements", "-", "--xml"])
        .arg(path)
        .output()
    else {
        return false;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    text.contains("com.apple.security.hypervisor")
}

fn which(program: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
        .map(|found| found.display().to_string())
}

fn free_space_gib() -> Option<u64> {
    let home = paths::home().ok()?;
    let target = if home.exists() {
        home
    } else {
        std::path::PathBuf::from(std::env::var("HOME").ok()?)
    };
    let c = std::ffi::CString::new(target.to_string_lossy().as_bytes()).ok()?;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: a valid path and an output buffer we own.
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some(st.f_bavail * u64::from(st.f_bsize) / (1 << 30))
}

/// The published ports the machine could not forward, a finding for each
/// cause, since each has its own remedy (#113); one line when all are open.
fn published_ports(unforwarded: &[crate::storage_status::Unforwarded]) -> Vec<Finding> {
    use crate::storage_status::Cause;
    if unforwarded.is_empty() {
        return vec![Finding::good("published ports", "all forwarded")];
    }
    let mut findings = Vec::new();
    // A machine before 0.13.11 says no cause; macOS's own word for a port
    // only root may bind tells that case from the rest.
    let needs = |p: &crate::storage_status::Unforwarded| {
        p.cause == Cause::NeedsHelper
            || (p.cause == Cause::Unknown && p.reason.contains("Permission denied (os error 13)"))
    };
    let pick = |want: &dyn Fn(&crate::storage_status::Unforwarded) -> bool| -> Vec<String> {
        unforwarded
            .iter()
            .filter(|p| want(p))
            .map(|p| format!("{} {} ({})", p.proto, p.port, p.reason))
            .collect()
    };
    let needs_helper = pick(&needs);
    if !needs_helper.is_empty() {
        findings.push(Finding::warn(
            "published ports",
            format!(
                "not forwarded, waiting for lighter's helper: {}",
                needs_helper.join("; ")
            ),
            "macOS lets only root bind a port below 1024 to one address, loopback included: \
             `sudo lighter helper install` lets lighter open them, and a running machine does \
             within half a minute. Publishing on every address (`80:80`, with `--publish lan`) \
             needs no helper but reaches the network",
        ));
    }
    // The rest of an older machine's refusals were the ones this advice was
    // written for.
    let held = pick(&|p| p.cause == Cause::Held || (p.cause == Cause::Unknown && !needs(p)));
    if !held.is_empty() {
        findings.push(Finding::warn(
            "published ports",
            format!("not forwarded, retrying: {}", held.join("; ")),
            "something else on the Mac holds these ports, such as Tailscale Serve or another \
             user's process: macOS refuses lighter the port on every address while it holds \
             one. lighter opens them as soon as it lets go",
        ));
    }
    let other = pick(&|p| p.cause == Cause::Other);
    if !other.is_empty() {
        findings.push(Finding::warn(
            "published ports",
            format!("not forwarded, retrying: {}", other.join("; ")),
            "`lighter logs` has the machine's side; a refusal through lighter's helper is also \
             in /var/log/dev.lighter.helper.log",
        ));
    }
    findings
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A login agent left naming a deleted release stopped every `lighter
    /// start`, including the one that would have mended it.
    #[test]
    fn a_stale_login_agent_does_not_stop_a_start() {
        assert!(!Finding::bad("login agent", "gone", "").blocks_start());
        assert!(Finding::bad("guest kernel", "missing", "").blocks_start());
        assert!(!Finding::good("guest kernel", "there").blocks_start());
    }

    fn unforwarded(
        port: u16,
        cause: crate::storage_status::Cause,
    ) -> crate::storage_status::Unforwarded {
        crate::storage_status::Unforwarded {
            proto: "tcp".into(),
            port,
            addrs: vec!["127.0.0.1".into()],
            cause,
            reason: format!("tcp 127.0.0.1:{port}: cannot listen on 127.0.0.1:{port}: x"),
        }
    }

    /// A port only root may bind is not blamed on another process (#113),
    /// and each cause gets its own advice.
    #[test]
    fn each_cause_of_a_closed_port_gets_its_own_advice() {
        use crate::storage_status::Cause;
        let all_open = published_ports(&[]);
        assert_eq!(all_open.len(), 1);
        assert!(all_open[0].ok && !all_open[0].warn);

        let findings = published_ports(&[
            unforwarded(80, Cause::NeedsHelper),
            unforwarded(9000, Cause::Held),
        ]);
        assert_eq!(findings.len(), 2);
        let helper = findings
            .iter()
            .find(|f| f.detail.contains("tcp 80"))
            .unwrap();
        assert!(
            helper
                .remedy
                .as_deref()
                .unwrap()
                .contains("sudo lighter helper install")
        );
        assert!(!helper.remedy.as_deref().unwrap().contains("Tailscale"));
        assert!(!helper.detail.contains("9000"));
        let held = findings
            .iter()
            .find(|f| f.detail.contains("tcp 9000"))
            .unwrap();
        assert!(held.remedy.as_deref().unwrap().contains("Tailscale"));

        // An older machine says no cause: the advice it always had, but for
        // a port only root may bind, which it names in its own words.
        let old = published_ports(&[unforwarded(9000, Cause::Unknown)]);
        assert!(old[0].remedy.as_deref().unwrap().contains("Tailscale"));
        let mut root_only = unforwarded(80, Cause::Unknown);
        root_only.reason =
            "tcp 127.0.0.1:80: cannot listen on 127.0.0.1:80: Permission denied (os error 13)"
                .into();
        let old = published_ports(&[root_only]);
        assert_eq!(old.len(), 1);
        assert!(
            old[0]
                .remedy
                .as_deref()
                .unwrap()
                .contains("sudo lighter helper install")
        );
    }

    #[test]
    fn streams_read_as_what_was_joined_and_copied() {
        let reply = "streams inbound joined=12 copied=3 refused=2 outbound joined=40 copied=1 refused=0 last=Operation not supported (os error 95)\n";
        let carried = Carried::parse(reply);
        assert_eq!(carried.len(), 2);
        assert_eq!(carried[0].route, "inbound");
        assert_eq!(
            (carried[0].joined, carried[0].copied, carried[0].refused),
            (12, 3, 2)
        );
        assert_eq!(carried[0].last, "Operation not supported (os error 95)");
        assert_eq!(carried[1].route, "outbound");
        assert_eq!((carried[1].joined, carried[1].copied), (40, 1));
        let finding = streams_finding(&carried).unwrap();
        assert!(!finding.warn);
        assert_eq!(
            finding.detail,
            "published ports: 12 joined, 3 copied; outbound: 40 joined, 1 copied; 2 joins refused, the last: Operation not supported (os error 95)"
        );
        // A stream process that has carried nothing yet.
        assert_eq!(
            Carried::parse("streams inbound outbound joined=1 copied=0 refused=0 last=\n"),
            vec![
                Carried {
                    route: "inbound".into(),
                    ..Carried::default()
                },
                Carried {
                    route: "outbound".into(),
                    joined: 1,
                    ..Carried::default()
                },
            ]
        );
        // 0.13.10: the streams copied because they had already closed one
        // way, apart from refusals, which say which end.
        let carried = Carried::parse(
            "streams inbound joined=89 copied=1 closed=1 refused=0 outbound joined=159 copied=104 closed=101 refused=3 last=the stream to the Mac: Operation not supported (os error 95)\n",
        );
        assert_eq!((carried[1].closed, carried[1].refused), (101, 3));
        assert_eq!(
            streams_finding(&carried).unwrap().detail,
            "published ports: 89 joined, 1 copied (1 of them already closed one way); outbound: 159 joined, 104 copied (101 of them already closed one way); 3 joins refused, the last: the stream to the Mac: Operation not supported (os error 95)"
        );
        // Copied only because they had closed: not a guest without joins.
        let closed_only =
            Carried::parse("streams inbound joined=0 copied=2 closed=2 refused=0 outbound last=\n");
        assert!(!streams_finding(&closed_only).unwrap().warn);
        // Copied and never joined: no kernel join on this boot.
        let copying =
            Carried::parse("streams inbound joined=0 copied=9 refused=0 outbound last=\n");
        assert!(streams_finding(&copying).unwrap().warn);
        assert!(streams_finding(&Carried::parse("")).is_none());
    }

    #[test]
    fn the_guests_memory_warns_only_when_it_is_short() {
        let reply =
            "memory total_mib=12004 available_mib=3124 free_mib=596 stall_some=12 blocks_256k=0";
        let memory = crate::machine::GuestMemory::parse(reply).unwrap();
        let row = memory_finding(&memory);
        assert!(row.ok && !row.warn, "fragmented is said, not warned");
        assert!(row.detail.contains("3124 of 12004 MiB available"));
        assert!(row.detail.contains("fragmented"));
        let short = crate::machine::GuestMemory::parse(
            "memory total_mib=12004 available_mib=400 free_mib=90 stall_some=2500 blocks_256k=3",
        )
        .unwrap();
        let row = memory_finding(&short);
        assert!(row.warn);
        assert!(row.detail.contains("stalling 25.00%"), "{}", row.detail);
        assert!(crate::machine::GuestMemory::parse("error unknown command").is_none());
    }

    #[test]
    fn a_watchdog_reset_asks_for_a_report_and_names_the_connection() {
        let quiet = crate::storage_status::Link {
            closed_expired: 3,
            stalled: 1,
            ..Default::default()
        };
        let row = link_finding(&quiet);
        assert!(!row.warn);
        assert_eq!(
            row.detail,
            "no resets; 3 abandoned connections removed, 1 stalled peer slowed"
        );
        let reset = crate::storage_status::Link {
            resets: 1,
            recent: vec![
                "cut the window of a client of port 8096, which had stopped taking bytes".into(),
                "reset a client of port 8096".into(),
            ],
            ..Default::default()
        };
        let row = link_finding(&reset);
        assert!(row.warn);
        assert!(
            row.detail.ends_with("reset a client of port 8096"),
            "{}",
            row.detail
        );
        assert!(row.remedy.unwrap().contains("issues"));
    }

    #[test]
    fn the_agents_warm_line_becomes_a_row() {
        let on = warm_finding("warm on gain=8 some_ppm=120 step_kib=4096 periods=400 paused=3 reclaimed_mib=1234 compactions=2").unwrap();
        assert!(on.ok && !on.warn);
        assert!(
            on.detail.contains("1234 MiB")
                && on.detail.contains("8 of 20")
                && on.detail.contains("3 of 400"),
            "{}",
            on.detail
        );
        let blind = warm_finding("warm no-psi gain=1 some_ppm=0 step_kib=0 periods=0 paused=0 reclaimed_mib=0 compactions=0").unwrap();
        assert!(blind.warn && blind.remedy.is_some());
        assert!(warm_finding("warm off gain=1").is_some());
        // An agent from before the loop, and anything else, is no row.
        assert!(warm_finding("error unknown").is_none());
        assert!(warm_finding("").is_none());
    }

    #[test]
    fn the_report_names_a_remedy_for_every_failure() {
        let findings = vec![
            Finding::good("fine", "yes"),
            Finding::bad("broken", "no", "do this"),
        ];
        let text = report(&findings);
        assert!(text.contains("ok    fine"));
        assert!(text.contains("FAIL  broken"));
        assert!(
            text.contains("do this"),
            "a failure with no remedy is a diagnostic that helps nobody"
        );
    }

    /// Every check this build makes must offer a remedy when it fails, because
    /// the whole point is to turn a confusing error into an instruction.
    #[test]
    fn every_check_can_say_what_to_do() {
        for finding in run() {
            if !finding.ok {
                assert!(
                    finding.remedy.is_some(),
                    "{} failed with no remedy",
                    finding.what
                );
            }
        }
    }
}
