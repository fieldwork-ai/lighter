//! Assembling and running a machine.
//!
//! The construction order here is not stylistic — it is the order the framework
//! and the boot protocol require, and each step is commented with what breaks
//! if it moves.

use std::io;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use lighter_hv::{Gic, GicLayout, Vm};

use crate::bus::MmioBus;
use crate::console::{RawMode, spawn_input_thread};
use crate::devices::pl011::Pl011;
use crate::fdt::{self, FdtParams};
use crate::irq::GicSpi;
use crate::kernel::KernelLoader;
use crate::layout::{GuestLayout, UART_SPI};
use crate::memory::GuestMemory;
use crate::net::Network;
use crate::smp::CpuPark;
use crate::vcpu::{RunContext, StopReason, VcpuRunner};
use crate::virtio::VirtioDevice;
use crate::virtio::balloon::{Balloon, BalloonState};
use crate::virtio::block::Block;
use crate::virtio::disk::Disk;
use crate::virtio::fs::{Fs, Share};
use crate::virtio::mem::MemControl;
use crate::virtio::mmio::VirtioMmio;
use crate::virtio::net::Net;
use crate::virtio::rng::Rng;
use crate::virtio::vsock::{Vsock, VsockShared};
use crate::vsock_proxy::VsockProxy;
use crate::{net, virtio};

#[derive(Debug, thiserror::Error)]
pub enum MachineError {
    #[error("hypervisor: {0}")]
    Hv(#[from] lighter_hv::HvError),
    #[error("memory layout: {0}")]
    Layout(#[from] crate::layout::LayoutError),
    #[error("guest memory: {0}")]
    Memory(#[from] crate::memory::MemoryError),
    #[error("kernel: {0}")]
    Kernel(#[from] crate::kernel::KernelError),
    #[error("device tree: {0}")]
    Fdt(#[from] vm_fdt::Error),
    #[error("device bus: {0}")]
    Bus(#[from] crate::bus::BusError),
    #[error("vCPU: {0}")]
    Run(#[from] crate::vcpu::RunError),
    #[error("console: {0}")]
    Console(#[from] io::Error),
    #[error("spawning the {0} thread: {1}")]
    Thread(&'static str, io::Error),
    #[error("network: {0}")]
    Network(#[from] crate::net::NetError),
    #[error(
        "this host reports no hardware virtualization support (kern.hv_support = 0); \
         lighter cannot run inside another VM"
    )]
    NoHypervisor,
    #[error(
        "the guest's memory map reaches {top:#x}, past the {max_bits}-bit address space \
         this Mac's hypervisor allows; lower the memory ceiling"
    )]
    AddressSpace { top: u64, max_bits: u32 },
    #[error(
        "{count} virtio devices requested but the memory map has only {} slots",
        crate::layout::VIRTIO_MMIO_SLOTS
    )]
    TooManyDevices { count: usize },
}

/// How to build the machine.
/// The guest port dockerd's API is reached on.
pub const DOCKER_PORT: u32 = 2375;

#[derive(Debug, Clone)]
pub struct MachineConfig {
    pub vcpus: u32,
    /// RAM the guest boots with. With `hotplug_bytes` this is the base, and
    /// the rest is plugged in as the host offers it (`virtio::mem`).
    pub ram_bytes: u64,
    /// Memory beyond `ram_bytes` the guest may plug in, in 128 MiB blocks;
    /// zero means no virtio-mem device and RAM alone.
    pub hotplug_bytes: u64,
    pub kernel: PathBuf,
    pub initramfs: Option<PathBuf>,
    pub cmdline: String,
    /// Attach the host terminal to the guest console.
    pub interactive: bool,
    /// Disk images, in order. The first becomes /dev/vda.
    pub disks: Vec<PathBuf>,
    /// Logical size for a disk image that has to be created.
    pub disk_size_bytes: u64,
    /// Images that also grow to `disk_size_bytes` when they are smaller, so
    /// a configured size applies to a disk that already exists. The guest
    /// grows the filesystem to fill it as it mounts it.
    pub grow_to_size: Vec<PathBuf>,
    /// Whether the machine has a network device. Off builds one with no card
    /// at all, which is what the boot and device gates want: they are testing
    /// something else.
    pub network: bool,
    /// Where the network's sockets live.
    pub run_dir: PathBuf,
    /// Host directories carried into the guest, each on its own device.
    pub shares: Vec<Share>,
    /// Run every vCPU with the x86-64 memory model (total store ordering),
    /// which is what Rosetta-translated code assumes. Costs native code a
    /// little; on only when Rosetta is.
    pub tso: bool,
    /// A GPU (`virtio::gpu`): a render node the guest reaches Vulkan through.
    pub gpu: bool,
    /// Address space reserved for blobs the GPU maps into the guest; costs
    /// nothing until a blob lands there.
    pub gpu_aperture_bytes: u64,
    /// A video decoder and encoder (`virtio::media`): V4L2 nodes the guest
    /// decodes and encodes through, on VideoToolbox.
    pub video: bool,
    /// Address space for their buffers, split between the two; costs
    /// nothing until used.
    pub video_aperture_bytes: u64,
    /// A second card, bridged to one of the Mac's (`lan`): the machine on
    /// the user's network. Placed after every other device, so it is eth1
    /// and nothing else moves.
    pub lan: Option<Arc<crate::lan::Lan>>,
    /// The link (`Lan::host_link`): a card on a network of the Mac and the
    /// machine alone, through which the Mac reaches containers at their own
    /// addresses. Placed after the LAN card; the guest finds it by MAC.
    pub link: Option<Arc<crate::lan::Lan>>,
}

impl Default for MachineConfig {
    fn default() -> Self {
        MachineConfig {
            vcpus: 1,
            ram_bytes: 2 << 30,
            hotplug_bytes: 0,
            kernel: PathBuf::from("guest/out/Image"),
            initramfs: None,
            // `panic=-1` so a guest that dies exits the VMM instead of sitting
            // at a dead prompt; `reboot=t` makes reboot a PSCI call we see.
            cmdline: "console=ttyAMA0 earlycon=pl011,0xc000000 panic=-1 reboot=t".into(),
            interactive: true,
            disks: Vec::new(),
            disk_size_bytes: 64 << 30,
            grow_to_size: Vec::new(),
            network: false,
            run_dir: std::env::temp_dir().join("lighter"),
            shares: Vec::new(),
            tso: false,
            gpu: false,
            gpu_aperture_bytes: 8 << 30,
            video: false,
            video_aperture_bytes: 2 << 30,
            lan: None,
            link: None,
        }
    }
}

/// A built, running machine.
pub struct Machine {
    /// Kept alive for the machine's lifetime. Nothing reads it: the VM is
    /// reached through the clones held by guest memory and the vCPU threads,
    /// and `hv_vm_destroy` runs when the last of them goes.
    _vm: Arc<Vm>,
    ctx: Arc<RunContext>,
    threads: Vec<JoinHandle<Result<StopReason, crate::vcpu::RunError>>>,
    /// Held for the machine's lifetime; restores the terminal on drop.
    _raw_mode: Option<RawMode>,
    /// Kept alive because devices hold `Arc<Gic>` clones.
    _gic: Arc<Gic>,
    /// Kept alive because the guest's mappings point into it.
    _memory: Arc<GuestMemory>,
    /// The virtio transports, held so the policy loop can reach them and so
    /// they outlive the guest that is using them.
    virtio: Vec<Arc<Mutex<VirtioMmio>>>,
    disks: Vec<Arc<Disk>>,
    balloon: Arc<BalloonState>,
    /// The hot-plug range's state, when the machine has one, and its slot.
    mem: Option<MemControl>,
    /// The card's host side, if the machine has one.
    network: Option<Arc<Network>>,
    vsock: Arc<VsockShared>,
    filesystem_notifications: Vec<Arc<lighter_fs::notify::Sink>>,
    /// Lets the shares close what they hold on a volume being ejected.
    _eject_watch: Option<lighter_fs::eject::Watch>,
    /// Socket proxies, held because dropping one unlinks its socket.
    proxies: Vec<VsockProxy>,
    /// Held for the machine's lifetime: dropping it ends the subscription to
    /// host memory pressure and the balloon stops responding.
    _memory_policy: Option<crate::memory_policy::MemoryPolicy>,
    /// Queue watchers, and the handles that retire them. Held because a
    /// detached poller would outlive the transport it polls.
    pollers: Vec<(Arc<virtio::poll::Kicks>, JoinHandle<()>)>,
    memory_preparation: Option<JoinHandle<()>>,
}

/// Bits of guest-physical address needed to reach `top`.
fn ipa_bits_for(top: u64) -> u32 {
    64 - top.saturating_sub(1).leading_zeros()
}

/// The VM, with the default address space when the map fits in it and the
/// narrowest wider one that fits otherwise.
fn create_vm(top: u64) -> Result<Vm, MachineError> {
    let needed = ipa_bits_for(top);
    let default = Vm::default_ipa_bits()?;
    if needed <= default {
        return Ok(Vm::create()?);
    }
    let max_bits = Vm::max_ipa_bits()?;
    if needed > max_bits {
        return Err(MachineError::AddressSpace { top, max_bits });
    }
    Ok(Vm::create_with_ipa_bits(Some(needed))?)
}

/// The most RAM, base and range together, a guest can have on this Mac with
/// windows of `gpu_bytes` and `video_bytes` above it: what the widest
/// address space the hypervisor allows can hold. `None` when it cannot say.
pub fn max_ram_bytes(gpu_bytes: u64, video_bytes: u64) -> Option<u64> {
    let limit = 1u64 << Vm::max_ipa_bits().ok()?;
    // The windows go above RAM on 1 GiB boundaries; a gigabyte for each
    // boundary's rounding, and a block for the range's.
    let above = gpu_bytes.div_ceil(1 << 30) * (1 << 30)
        + video_bytes.div_ceil(1 << 30) * (1 << 30)
        + (3 << 30);
    Some(limit.saturating_sub(GuestLayout::RAM_BASE + above))
}

impl Machine {
    /// Builds a machine and starts every core.
    pub fn start(config: &MachineConfig) -> Result<Machine, MachineError> {
        let _total = crate::boot_timing::Phase::new("machine_start");
        if !lighter_hv::hv_supported() {
            return Err(MachineError::NoHypervisor);
        }

        // 1. The VM must exist before anything else can be created for it,
        //    and its address space is fixed when it does: wide enough for the
        //    memory map's top, which a Mac-sized virtio-mem range can put past
        //    the default (36 bits, 64 GiB, on the M1).
        let vm = Arc::new(create_vm(GuestLayout::top_for(
            config.ram_bytes,
            config.hotplug_bytes,
            if config.gpu {
                config.gpu_aperture_bytes
            } else {
                0
            },
            if config.video {
                config.video_aperture_bytes
            } else {
                0
            },
        ))?);

        // 2. The GIC comes before the layout, not after. Its windows sit at
        //    fixed addresses that are ours to choose, but its *sizes* are the
        //    host's to report, and those sizes go straight into the device tree
        //    as the region the guest scans for its redistributors. Reading them
        //    from a GIC that exists removes a class of question about whether
        //    they were meaningful yet.
        //
        //    It must also be created before the first vCPU: it allocates
        //    per-core interrupt state and refuses once a vCPU has claimed it.
        //    That is why no vCPU is created until step 8.
        let gic = Arc::new(Gic::create(
            &vm,
            GicLayout {
                distributor_base: GuestLayout::GICD_BASE,
                redistributor_base: GuestLayout::GICR_BASE,
                msi_region_base: None,
                msi_intid_range: (0, 0),
            },
        )?);

        // 3. The rest of the map, derived from the geometry the GIC reported.
        let layout = GuestLayout::new(
            &gic.params(),
            config.vcpus,
            config.ram_bytes,
            config.hotplug_bytes,
            if config.gpu {
                config.gpu_aperture_bytes
            } else {
                0
            },
            if config.video {
                config.video_aperture_bytes
            } else {
                0
            },
        )?;
        tracing::debug!(
            gicd = format_args!("{:#x}..{:#x}", layout.gicd.base, layout.gicd.end()),
            gicr = format_args!("{:#x}..{:#x}", layout.gicr.base, layout.gicr.end()),
            "interrupt controller placed"
        );

        // 4. Guest RAM.
        let mut memory = GuestMemory::new(vm.clone());
        let background_ram = std::env::var("LIGHTER_BACKGROUND_RAM").as_deref() != Ok("0");
        // Preserve the original eager opt-out; an explicit demand setting
        // takes precedence when comparing preparation strategies.
        let demand_ram = match std::env::var("LIGHTER_DEMAND_RAM").as_deref() {
            Ok("0") => false,
            Ok("1") => true,
            _ => background_ram,
        };
        let demand_base = demand_ram && std::env::var("LIGHTER_DEMAND_BASE").as_deref() != Ok("0");
        if demand_base {
            memory.reserve_demand_region(layout.ram.base, layout.ram.size as usize)?;
        } else {
            memory.add_region(layout.ram.base, layout.ram.size as usize)?;
        }
        // Hybrid RAM is safe on first access while a worker completes backing.
        // Explicit DEMAND_RAM=1,BACKGROUND_RAM=0 retains pure demand for diagnosis.
        // The legacy background comparison offers blocks only after preparation.
        if let Some(hotplug) = layout.hotplug {
            if demand_ram {
                memory.reserve_demand_region(hotplug.base, hotplug.size as usize)?;
            } else if background_ram {
                memory.reserve_region(hotplug.base, hotplug.size as usize)?;
            } else {
                memory.add_region(hotplug.base, hotplug.size as usize)?;
            }
        }
        let memory = Arc::new(memory);

        // 5. Kernel and initramfs.
        let kernel_phase = crate::boot_timing::Phase::new("kernel_load");
        let mut loader = KernelLoader::new(&layout, &config.kernel)?;
        if let Some(initramfs) = &config.initramfs {
            loader = loader.with_initramfs(initramfs)?;
        }
        let (boot, initramfs) = loader.load(&memory)?;
        drop(kernel_phase);

        // 6. Devices, and the bus they sit on.
        let raw_mode = if config.interactive {
            RawMode::enable()?
        } else {
            None
        };
        let uart_irq = Arc::new(GicSpi::new(gic.clone(), UART_SPI)?);
        let uart = Arc::new(Mutex::new(Pl011::new(
            Box::new(crate::dump::HostLostWatch::new(io::stdout())),
            uart_irq,
        )));
        let mut bus = MmioBus::new();
        bus.register(layout.uart, uart.clone())?;

        // virtio devices occupy consecutive slots, and the device tree must
        // describe exactly the ones that exist: an advertised slot with nothing
        // behind it costs the guest a failed probe, and a populated slot with no
        // node is a device the guest never finds.
        let balloon_state = Arc::new(BalloonState::default());
        let mut virtio: Vec<Box<dyn VirtioDevice>> = Vec::new();
        let mut disks = Vec::new();

        // The card's host side starts before the device that uses it. The
        // device's slot index is remembered because the pumps need the
        // transport, which does not exist until every device has been placed.
        let network = if config.network {
            Some(Arc::new(Network::start(net::link_mtu())?))
        } else {
            None
        };
        let mut net_slot = None;
        let net_inbox = Net::new_inbox();

        crate::exitstats::spawn_reporter_if_enabled();
        let mut block_slots = Vec::with_capacity(config.disks.len());
        for path in &config.disks {
            let grow = config.grow_to_size.contains(path);
            let disk = Arc::new(Disk::open_or_create(
                path,
                config.disk_size_bytes,
                false,
                grow,
            )?);
            tracing::info!(
                path = %path.display(),
                capacity_mib = disk.len() / (1 << 20),
                allocated_kib = disk.allocated_bytes().unwrap_or(0) / 1024,
                "attached disk"
            );
            disks.push(disk.clone());
            block_slots.push(virtio.len());
            virtio.push(Box::new(Block::new(disk, config.vcpus as usize)));
        }
        if let Some(network) = &network {
            net_slot = Some(virtio.len());
            virtio.push(Box::new(Net::new(
                network.outbox(),
                net::GUEST_MAC,
                net_inbox.clone(),
                network.mtu(),
            )));
        }

        // vsock is unconditional. It costs one slot and nothing else when idle,
        // and everything host-to-guest above the network — the Docker socket,
        // the control channel — rides on it.
        let vsock_state = Arc::new(VsockShared::new());
        vsock_state.start_warden();
        let vsock_slot = virtio.len();
        virtio.push(Box::new(Vsock::new(vsock_state.clone())));

        // Shares come after the sockets and before the housekeeping devices.
        // Their slot indices are remembered for the same reason the network's
        // is: each needs a waker, and the transports do not exist yet.
        let mut share_wakers = Vec::with_capacity(config.shares.len());
        let mut pollers = Vec::new();
        let descriptors = lighter_fs::inode::Pool::default();
        for share in &config.shares {
            let fs = Fs::in_pool(share, &descriptors)?;
            share_wakers.push((virtio.len(), fs.waker(), fs.notifications()));
            virtio.push(Box::new(fs));
        }
        // Without it a drive any container had used could not be ejected
        // while the machine ran. A machine that cannot register still runs:
        // ejecting is then refused while the guest holds a file, as before.
        let eject_watch = if config.shares.is_empty() {
            None
        } else {
            lighter_fs::eject::Watch::start(&descriptors)
                .inspect_err(|e| tracing::warn!(%e, "cannot watch for ejected volumes"))
                .ok()
        };
        let filesystem_notifications = share_wakers
            .iter()
            .map(|(_, _, sink)| sink.clone())
            .collect();

        virtio.push(Box::new(Rng::from_host()?));
        let balloon_slot = virtio.len();
        virtio.push(Box::new(Balloon::new(balloon_state.clone())));
        // virtio-mem, when the machine has a range: none of it offered to
        // begin with (or `LIGHTER_MEM_PLUG_MIB` of it), so the guest boots on
        // its base and grows by the policy's headroom and its needs. Offered
        // whole, as before the headroom, a Mac-sized range was plugged at
        // every boot and only the idle shrink ever took it back.
        let mem_state = layout.hotplug.map(|hotplug| {
            let offered = std::env::var("LIGHTER_MEM_PLUG_MIB")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .map(|mib| mib << 20)
                .unwrap_or(0);
            let state = Arc::new(crate::virtio::mem::MemState::new(
                config.ram_bytes,
                hotplug.base,
                hotplug.size,
                offered,
            ));
            // Demand RAM is safe to offer immediately: both CPU faults and
            // device accesses prepare backing before they complete the access.
            if background_ram && !demand_ram {
                state.defer_backing();
            }
            state
        });
        // Listening before the guest runs, so that no plug is missed.
        let plugs = mem_state
            .as_ref()
            .filter(|_| demand_ram && background_ram)
            .map(|state| state.plugs());
        let mem_slot = mem_state.as_ref().map(|state| {
            let slot = virtio.len();
            virtio.push(Box::new(crate::virtio::mem::Mem::new(state.clone())));
            slot
        });
        // The GPU last: its aperture is above everything, and its completion
        // thread needs the transport, wired below.
        let gpu = layout.gpu.map(|aperture| {
            let gpu = crate::virtio::gpu::Gpu::new(aperture);
            let fences = gpu.fences();
            let slot = virtio.len();
            virtio.push(Box::new(gpu));
            (slot, fences)
        });

        // The decoder first, so it is /dev/video0 as it always was, then
        // the encoder, each with half the aperture.
        let video = layout.video.map(|aperture| {
            let half = aperture.size / 2;
            let decoder = crate::virtio::media::Media::decoder(
                crate::layout::Window {
                    base: aperture.base,
                    size: half,
                },
                memory.clone(),
            );
            let decoded = decoder.doorbell().expect("the decoder has a doorbell");
            let decoder_slot = virtio.len();
            virtio.push(Box::new(decoder));
            let encoder = crate::virtio::media::Media::encoder(
                crate::layout::Window {
                    base: aperture.base + half,
                    size: aperture.size - half,
                },
                memory.clone(),
            );
            let encoded = encoder.doorbell().expect("the encoder has a doorbell");
            let encoder_slot = virtio.len();
            virtio.push(Box::new(encoder));
            [
                ("video-decode", decoder_slot, decoded),
                ("video-encode", encoder_slot, encoded),
            ]
        });

        let wired: Vec<_> = [&config.lan, &config.link]
            .into_iter()
            .flatten()
            .map(|card| {
                let inbox = Net::new_inbox();
                let slot = virtio.len();
                virtio.push(Box::new(card.device(inbox.clone())));
                (card.clone(), inbox, slot)
            })
            .collect();

        let virtio_slots = virtio.len();
        let mut virtio_devices = Vec::with_capacity(virtio_slots);
        for (index, device) in virtio.into_iter().enumerate() {
            let window = layout
                .virtio_slot(index)
                .ok_or(MachineError::TooManyDevices {
                    count: virtio_slots,
                })?;
            let irq = Arc::new(GicSpi::new(gic.clone(), layout.virtio_spi(index))?);
            let transport = Arc::new(Mutex::new(VirtioMmio::new(device, memory.clone(), irq)));
            bus.register(window, transport.clone())?;
            virtio_devices.push(transport);
        }
        let mem = mem_state
            .zip(mem_slot)
            .map(|(state, slot)| MemControl::new(state, virtio_devices[slot].clone()));
        // Fences signal on the renderer's threads; a thread of the device's
        // takes the transport lock and returns the waiting commands, so the
        // renderer's callback never has to.
        if let Some((slot, fences)) = gpu {
            let transport = virtio_devices[slot].clone();
            std::thread::Builder::new()
                .name("gpu-fences".into())
                .spawn(move || {
                    loop {
                        fences.wait();
                        transport
                            .lock()
                            .expect("gpu transport poisoned")
                            .service_queue(crate::virtio::gpu::CONTROL_QUEUE);
                    }
                })
                .map_err(|e| MachineError::Thread("gpu-fences", e))?;
        }

        // VideoToolbox hands decoded and encoded frames back on its own
        // threads and rings the device's doorbell; a thread per device takes
        // the transport lock and services the event queue, which delivers
        // them.
        for (name, slot, doorbell) in video.into_iter().flatten() {
            let transport = virtio_devices[slot].clone();
            std::thread::Builder::new()
                .name(name.into())
                .spawn(move || {
                    loop {
                        doorbell.wait();
                        transport
                            .lock()
                            .expect("video transport poisoned")
                            .service_queue(crate::virtio::media::EVENT_QUEUE);
                    }
                })
                .map_err(|e| MachineError::Thread(name, e))?;
        }

        // vsock queues packets from host threads and must be able to deliver
        // them itself; see the note on the waker in the vsock module.
        {
            let transport = virtio_devices[vsock_slot].clone();
            // Delivery into the guest on a thread of its own rather than on
            // whoever queued the packet: the copy into guest memory and the
            // interrupt are a core's worth at 90 Gbit/s, and the reactor that
            // queued it has the read of the same bytes to do. The thread
            // spins a moment before parking, so a busy stream pays no
            // scheduler hop per packet and an idle one costs nothing.
            let deliver = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
            {
                let deliver = deliver.clone();
                let transport = transport.clone();
                let deliver_shared = vsock_state.clone();
                std::thread::Builder::new()
                    .name("vsock-deliver".into())
                    .spawn(move || {
                        let deliver_shared = deliver_shared;
                        crate::qos::raise_interactive();
                        let (pending, arrived) = &*deliver;
                        loop {
                            let mut go = false;
                            let spin_until =
                                std::time::Instant::now() + std::time::Duration::from_micros(50);
                            while std::time::Instant::now() < spin_until {
                                if std::mem::take(&mut *pending.lock().expect("deliver poisoned")) {
                                    go = true;
                                    break;
                                }
                                std::hint::spin_loop();
                            }
                            if !go {
                                let mut flag = pending.lock().expect("deliver poisoned");
                                while !*flag {
                                    // Bounded while finished chains wait to go
                                    // back: the service below returns them, and
                                    // nothing else may be coming to prompt it.
                                    if deliver_shared.has_done() {
                                        let (guard, _) = arrived
                                            .wait_timeout(flag, std::time::Duration::from_millis(1))
                                            .expect("deliver poisoned");
                                        flag = guard;
                                        if !*flag {
                                            break;
                                        }
                                    } else {
                                        flag = arrived.wait(flag).expect("deliver poisoned");
                                    }
                                }
                                *flag = false;
                            }
                            transport
                                .lock()
                                .expect("vsock transport poisoned")
                                .service_queue(virtio::vsock::RX_QUEUE);
                        }
                    })?;
            }
            vsock_state.set_deferred_waker(move || {
                let (pending, arrived) = &*deliver;
                *pending.lock().expect("deliver poisoned") = true;
                arrived.notify_one();
            });
            let transport = virtio_devices[vsock_slot].clone();
            vsock_state.set_waker(move || {
                transport
                    .lock()
                    .expect("vsock transport poisoned")
                    .service_queue(virtio::vsock::RX_QUEUE);
            });
        }

        // Each share's worker pool finishes requests on host threads, and a
        // guest whose every core is idle in WFI will not notice until the
        // transport raises the interrupt for it.
        for (slot, waker, notifications) in share_wakers {
            let transport = virtio_devices[slot].clone();

            // A thread that watches the request queue, so a guest making
            // hundreds of thousands of requests need not trap for each one. It
            // sleeps until the guest kicks, which is why an idle machine costs
            // nothing for having it.
            let kicks = virtio::poll::Kicks::new();
            {
                let mut held = transport.lock().expect("fs transport poisoned");
                let signal = kicks.clone();
                // Hiprio too: FORGET rides it, and an install forgets a name
                // for every one it makes. Unwatched, each batch of forgets was
                // a doorbell exit while the request queues were quiet — forty
                // percent of an install's kicks were these.
                let first = virtio::fs::HIPRIO_QUEUE;
                let last = virtio::fs::REQUEST_QUEUE + virtio::fs::request_queues();
                held.set_kick_observer(Arc::new(move |queue| {
                    if (first..last).contains(&queue) {
                        signal.kicked();
                    }
                }));
            }
            // One thread for every request queue rather than one each: a
            // watcher is a thread that spins, and the probe it spins on is a
            // single memory read, so covering four rings costs four reads a
            // turn instead of four threads.
            let watched: Vec<u16> = (virtio::fs::HIPRIO_QUEUE
                ..virtio::fs::REQUEST_QUEUE + virtio::fs::request_queues())
                .collect();
            let poller = virtio::poll::spawn(
                &format!("fs{slot}"),
                transport.clone(),
                watched,
                kicks.clone(),
            )?;
            pollers.push((kicks, poller));

            *waker.lock().expect("fs waker poisoned") = Some(Arc::new({
                let transport = transport.clone();
                move || {
                    transport
                        .lock()
                        .expect("fs transport poisoned")
                        .service_queue(virtio::fs::REQUEST_QUEUE);
                }
            }));
            // Invalidations originate on the FSEvents thread, so the guest has
            // to be poked for those too — and on a different queue, since it is
            // the one the device writes rather than reads.
            notifications.set_waker(Arc::new(move || {
                transport
                    .lock()
                    .expect("fs transport poisoned")
                    .service_queue(virtio::fs::notify_queue());
            }));
        }

        // A disk is served on whichever thread takes its request off the ring,
        // and under load that must not be a vCPU: a package manager's writers
        // on four cores kicking one queue convoy on the transport lock behind
        // the vCPU inside doing the `pwritev`. The same watcher the shares use
        // drains the ring from a host thread and suppresses the doorbell while
        // it does, so the guest neither traps nor waits.
        for slot in block_slots {
            let transport = virtio_devices[slot].clone();
            let kicks = virtio::poll::Kicks::new();
            let watched: Vec<u16> = (0..config.vcpus as u16).collect();
            {
                let mut held = transport.lock().expect("block transport poisoned");
                let signal = kicks.clone();
                held.set_kick_observer(Arc::new(move |_queue| signal.kicked()));
            }
            let poller = virtio::poll::spawn(
                &format!("blk{slot}"),
                transport.clone(),
                watched,
                kicks.clone(),
            )?;
            pollers.push((kicks, poller));
        }

        // The vsock transmit ring gets the same watcher: a stream from the
        // guest arrives as 64 KiB packets, each a kick, and the copy out of
        // the ring was happening on the vCPU that kicked. Watched, the guest
        // publishes and moves on and the copy is this thread's.
        {
            let transport = virtio_devices[vsock_slot].clone();
            let kicks = virtio::poll::Kicks::new();
            {
                let mut held = transport.lock().expect("vsock transport poisoned");
                let signal = kicks.clone();
                held.set_kick_observer(Arc::new(move |queue| {
                    if queue == virtio::vsock::TX_QUEUE {
                        signal.kicked();
                    }
                }));
            }
            let poller = virtio::poll::spawn(
                "vsock-tx",
                transport.clone(),
                vec![virtio::vsock::TX_QUEUE],
                kicks.clone(),
            )?;
            pollers.push((kicks, poller));
        }

        // The card's threads: the responder answers what the guest transmits
        // into the receive queue, outside the vCPU threads because an answer
        // (an echo reply from the world) can arrive while every core is idle
        // in WFI, which is exactly when a guest is waiting for one; and when
        // the device has parked on a full outbox it is the responder that has
        // the transmit ring looked at again.
        for (card, inbox, slot) in wired {
            let rx_transport = virtio_devices[slot].clone();
            let tx_transport = virtio_devices[slot].clone();
            card.spawn(
                inbox,
                move || {
                    rx_transport
                        .lock()
                        .expect("wired card transport poisoned")
                        .service_queue(virtio::net::RX_QUEUE);
                },
                move || {
                    tx_transport
                        .lock()
                        .expect("wired card transport poisoned")
                        .service_queue(virtio::net::TX_QUEUE);
                },
            )?;
            tracing::info!(interface = card.interface(), mac = %lighter_vmnet::mac_text(card.mac()), "the machine's wired card is up");
        }
        if let (Some(network), Some(slot)) = (&network, net_slot) {
            let rx_transport = virtio_devices[slot].clone();
            let tx_transport = virtio_devices[slot].clone();
            network.spawn(
                net_inbox,
                move || {
                    rx_transport
                        .lock()
                        .expect("net transport poisoned")
                        .service_queue(virtio::net::RX_QUEUE);
                },
                move || {
                    tx_transport
                        .lock()
                        .expect("net transport poisoned")
                        .service_queue(virtio::net::TX_QUEUE);
                },
            )?;
            // The transmit ring gets the watcher the disks have. A single TCP
            // stream hands the driver one frame at a time, and the driver
            // kicks for each unless the device has said not to: at 1500 bytes
            // a frame that is a trap every three microseconds, which was the
            // whole of the 3.8 Gbit/s. Watched, the guest publishes and moves
            // on, and the copy into the outbox happens on this thread.
            let transport = virtio_devices[slot].clone();
            let kicks = virtio::poll::Kicks::new();
            {
                let mut held = transport.lock().expect("net transport poisoned");
                let signal = kicks.clone();
                held.set_kick_observer(Arc::new(move |queue| {
                    if queue == virtio::net::TX_QUEUE {
                        signal.kicked();
                    }
                }));
            }
            let poller = virtio::poll::spawn(
                "net-tx",
                transport.clone(),
                vec![virtio::net::TX_QUEUE],
                kicks.clone(),
            )?;
            pollers.push((kicks, poller));
        }

        // The balloon only matters when the Mac itself is short, so it is
        // driven by the same signal macOS uses to decide it is short. A machine
        // whose host never reports pressure never inflates, and gives memory
        // back purely through the guest volunteering it.
        let memory_policy = match crate::memory_policy::MemoryPolicy::start(
            balloon_state.clone(),
            virtio_devices[balloon_slot].clone(),
            config.ram_bytes,
            vsock_state.clone(),
            mem.clone(),
        ) {
            Ok(policy) => Some(policy),
            Err(why) => {
                tracing::warn!(
                    %why,
                    "cannot watch host memory pressure; the guest keeps whatever it takes"
                );
                None
            }
        };

        // 7. The device tree describes the machine built above, from the same
        //    layout rather than a parallel description of it.
        let mut cmdline = config.cmdline.clone();
        if (background_ram || demand_ram) && layout.hotplug.is_some() {
            // Every caller, including the benchmark VMM, gives guest init the
            // full startup target before Docker can restore saved containers.
            cmdline.push_str(&format!(" lighter.boot_ram_mib={}", boot_ram_mib(config)));
        }
        let dtb = fdt::build(&FdtParams {
            layout: &layout,
            vcpus: config.vcpus,
            cmdline: &cmdline,
            initramfs,
            virtio_slots,
        })?;
        memory.write(boot.dtb, &dtb)?;

        let shutdown = Arc::new(AtomicBool::new(false));
        if config.interactive {
            spawn_input_thread(uart.clone(), Arc::new(AtomicBool::new(true)));
        }

        // 8. One thread per core. Each creates its own vCPU, because
        //    hv_vcpu_create binds to the calling thread.
        let ctx = Arc::new(RunContext {
            bus,
            memory: memory.clone(),
            park: Arc::new(CpuPark::new(config.vcpus)),
            shutdown: shutdown.clone(),
            handles: Mutex::new(Vec::with_capacity(config.vcpus as usize)),
        });

        let mut threads = Vec::with_capacity(config.vcpus as usize);
        let tso = config.tso;
        for index in 0..config.vcpus {
            let vm = vm.clone();
            let ctx = ctx.clone();
            let handle = std::thread::Builder::new()
                .name(format!("vcpu-{index}"))
                .spawn(move || {
                    // Creation is serialized so that thread index, vCPU id and
                    // MPIDR affinity all agree; see CpuPark::await_creation_turn
                    // for what goes wrong when they do not.
                    ctx.park.await_creation_turn(index);
                    crate::qos::register_vcpu();
                    let created =
                        vm.create_vcpu()
                            .map_err(|source| crate::vcpu::RunError::Hypervisor {
                                vcpu: u64::from(index),
                                source,
                            });
                    // Release the next core either way, rather than deadlocking
                    // the whole machine behind a failure on this one.
                    ctx.park.finish_creation(index);
                    let mut vcpu = created?;
                    if tso {
                        // Set once, before the first run; the bit survives
                        // guest writes to ACTLR_EL1 because the hypervisor
                        // exposes nothing else of the register. Read back
                        // rather than trusted: a host that ignored the write
                        // would run x86-64 code with the wrong memory model.
                        use lighter_hv::{ACTLR_EL1_TSO, SysReg};
                        let hv = |source| crate::vcpu::RunError::Hypervisor {
                            vcpu: u64::from(index),
                            source,
                        };
                        vcpu.set_sys_reg(SysReg::ACTLR_EL1, ACTLR_EL1_TSO)
                            .map_err(hv)?;
                        let actual = vcpu.sys_reg(SysReg::ACTLR_EL1).map_err(hv)?;
                        if actual & ACTLR_EL1_TSO == 0 {
                            return Err(crate::vcpu::RunError::TsoRefused {
                                vcpu: u64::from(index),
                            });
                        }
                        if index == 0 {
                            tracing::info!(actlr = format_args!("{actual:#x}"), "TSO on");
                        }
                    }

                    // The invariant the ordering exists to guarantee. Checked
                    // here so a violation is named, rather than reaching the
                    // guest as a missing redistributor.
                    if vcpu.id() != u64::from(index) {
                        return Err(crate::vcpu::RunError::VcpuIdMismatch {
                            expected: u64::from(index),
                            actual: vcpu.id(),
                        });
                    }

                    // Publish before running: from here on this core can be
                    // forced out of the guest by whoever stops the machine.
                    ctx.handles
                        .lock()
                        .expect("handle registry poisoned")
                        .push(vcpu.handle());
                    let mut runner = VcpuRunner::new(vcpu, index, ctx);
                    if index == 0 {
                        runner.prepare_boot(boot.entry, boot.dtb)?;
                        runner.run()
                    } else {
                        runner.run_secondary()
                    }
                })
                .expect("failed to spawn vCPU thread");
            threads.push(handle);
        }

        tracing::info!(
            vcpus = config.vcpus,
            ram_mib = config.ram_bytes / (1 << 20),
            entry = format_args!("{:#x}", boot.entry),
            dtb = format_args!("{:#x}", boot.dtb),
            "machine started"
        );

        crate::dump::install(virtio_devices.clone(), vsock_state.clone(), uart.clone());

        let memory_preparation = if background_ram && (demand_ram || mem.is_some()) {
            let memory = memory.clone();
            let control = mem.clone();
            let ctx = ctx.clone();
            let base = layout.ram;
            Some(
                std::thread::Builder::new()
                    .name("memory-prepare".into())
                    .spawn(move || {
                        let prepare = || {
                            let phase = crate::boot_timing::Phase::new("memory_background");
                            if demand_ram {
                                let running =
                                    || !ctx.shutdown.load(std::sync::atomic::Ordering::Acquire);
                                let started = std::time::Instant::now();
                                let worker_bytes =
                                    memory.prepare(base.base, base.size as usize, running)?;
                                tracing::info!(
                                    gpa = base.base,
                                    bytes = base.size,
                                    worker_bytes,
                                    access_bytes = base.size - worker_bytes as u64,
                                    elapsed_us = started.elapsed().as_micros() as u64,
                                    "RAM preparation complete"
                                );
                                drop(phase);
                                // The range has no backing until it is
                                // plugged, and what a block costs the host
                                // goes when it is unplugged.
                                if let (Some(control), Some(plugs)) = (control, plugs) {
                                    let range = control.state();
                                    for block in plugs {
                                        memory.prepare(
                                            range.block_addr(block),
                                            virtio::mem::BLOCK_SIZE as usize,
                                            || running() && range.holds(block),
                                        )?;
                                    }
                                }
                                return Ok::<_, crate::memory::MemoryError>(());
                            }
                            let control = control.expect("deferred memory control");
                            let mut ready = 0;
                            while ready < control.state().region_bytes() {
                                if ctx.shutdown.load(std::sync::atomic::Ordering::Acquire) {
                                    return Ok(());
                                }
                                ready = memory.prepare_next(
                                    control.state().addr(),
                                    virtio::mem::BLOCK_SIZE as usize,
                                )? as u64;
                                control.backing_ready(ready);
                            }
                            Ok(())
                        };
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(prepare)) {
                            Ok(Ok(())) => {}
                            Ok(Err(error)) => {
                                tracing::error!(%error, "background memory preparation failed");
                                std::process::abort();
                            }
                            Err(_) => {
                                tracing::error!("background memory preparation panicked");
                                std::process::abort();
                            }
                        }
                    })
                    .expect("failed to spawn memory preparation"),
            )
        } else {
            None
        };

        Ok(Machine {
            _eject_watch: eject_watch,
            filesystem_notifications,
            _vm: vm,
            ctx,
            threads,
            _raw_mode: raw_mode,
            _gic: gic,
            _memory: memory,
            virtio: virtio_devices,
            disks,
            balloon: balloon_state,
            mem,
            network,
            vsock: vsock_state,
            proxies: Vec::new(),
            _memory_policy: memory_policy,
            pollers,
            memory_preparation,
        })
    }

    /// The guest's network, if one was configured.
    ///
    /// Shared rather than borrowed because port forwards are added from a
    /// thread that outlives any borrow: Docker publishes ports whenever a
    /// container starts.
    pub fn network(&self) -> Option<&Arc<Network>> {
        self.network.as_ref()
    }

    /// Proxies a host unix socket to a port inside the guest.
    ///
    /// Kept on the machine rather than returned, because the proxy unlinks its
    /// socket when dropped and a caller that let it fall out of scope would get
    /// a path that briefly worked.
    /// The vsock state, for host-side listeners.
    pub fn vsock(&self) -> Arc<VsockShared> {
        self.vsock.clone()
    }

    /// Share invalidators, for cache resynchronization and coherence probes.
    pub fn filesystem_notifications(&self) -> Vec<Arc<lighter_fs::notify::Sink>> {
        self.filesystem_notifications.clone()
    }

    /// The Docker API's socket has one thing done to it that no other has:
    /// a guest with a virtio-mem range is readied before a container is
    /// created, started, restarted or built (`MakeWhole`: the balloon let
    /// go and the headroom topped up). Without a memory policy nothing else
    /// would ever grow the range, so there the whole range goes in
    /// (`MemControl::plug_all`). The request line is what is looked for, in
    /// each chunk as it passes.
    pub fn proxy_socket(&mut self, path: &std::path::Path, guest_port: u32) -> io::Result<()> {
        let inspect: Option<crate::vsock_proxy::Inspector> = match &self.mem {
            Some(mem) if guest_port == DOCKER_PORT => {
                let mem = mem.clone();
                let whole = self._memory_policy.as_ref().map(|policy| policy.whole());
                Some(Arc::new(move |bytes: &[u8]| {
                    if starts_a_container(bytes) {
                        if let Some(whole) = &whole {
                            whole.call()?;
                        } else {
                            // Readiness is still required if the host pressure
                            // observer could not start and policy is absent.
                            mem.wait_for_backing()?;
                            mem.plug_all();
                        }
                    }
                    Ok(())
                }))
            }
            _ => None,
        };
        let proxy = VsockProxy::listen(path, guest_port, self.vsock.clone(), inspect)?;
        self.proxies.push(proxy);
        Ok(())
    }

    /// Waits for the guest to stop, returning why.
    pub fn wait(mut self) -> Result<StopReason, MachineError> {
        // The boot core decides the machine's fate; secondaries follow it down.
        let primary = self.threads.remove(0);
        let reason = primary.join().unwrap_or(Ok(StopReason::Shutdown))?;

        self.stop_others();
        Ok(reason)
    }

    /// The balloon's shared state, for the memory policy loop.
    /// The virtio-mem range, when the machine has one.
    pub fn mem(&self) -> Option<&MemControl> {
        self.mem.as_ref()
    }

    pub fn balloon(&self) -> &Arc<BalloonState> {
        &self.balloon
    }

    /// The attached disks, for reporting host allocation.
    pub fn disks(&self) -> &[Arc<Disk>] {
        &self.disks
    }

    /// The virtio transports, for host-driven queue servicing.
    pub fn virtio(&self) -> &[Arc<Mutex<VirtioMmio>>] {
        &self.virtio
    }

    /// Asks every core to stop.
    pub fn shutdown(&self) {
        self.ctx.stop();
        if let Some(mem) = &self.mem {
            mem.cancel_preparation();
        }
    }

    fn stop_others(&mut self) {
        self.shutdown();
        // Before the vCPUs are joined: a poller holds the transport lock in a
        // loop, and a core trying to take it on its way out would wait for a
        // thread nobody had told to stop.
        for (kicks, thread) in self.pollers.drain(..) {
            kicks.stop();
            let _ = thread.join();
        }
        if let Some(worker) = self.memory_preparation.take() {
            let _ = worker.join();
        }
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        // Destroying the VM while a vCPU thread is still executing is
        // undefined, so every core is stopped and joined first.
        self.stop_others();
        debug_assert!(
            self.threads.is_empty(),
            "a vCPU thread was still running when the machine was dropped"
        );

        // The VM itself outliving its guest mappings is handled by `Arc`
        // rather than by drop order: `GuestMemory` holds its own clone and
        // unmaps each region on the way out, so `hv_vm_destroy` cannot run
        // until that has happened. Counting clones here would just encode how
        // many things legitimately hold one.
    }
}

/// The memory guest init waits to see online before Docker restores saved
/// containers: the RAM the guest boots with. A virtio-mem range is plugged
/// on demand after boot, so none of it counts; 0.10.0 counted all of it, and
/// a cooperative machine with a saved container waited ten seconds for
/// memory it would never be given, and its init died.
fn boot_ram_mib(config: &MachineConfig) -> u64 {
    config.ram_bytes >> 20
}

/// Whether a chunk of a Docker API stream carries a request that starts a
/// process in a container: create, start, restart, an exec's start, or a
/// build (BuildKit runs its steps in containers of its own, reached through
/// a session).
fn starts_a_container(bytes: &[u8]) -> bool {
    const REQUESTS: [&[u8]; 9] = [
        b"/containers/create",
        b"/start HTTP/",
        b"/start?",
        b"/restart HTTP/",
        b"/restart?",
        b"/build HTTP/",
        b"/build?",
        b"/session HTTP/",
        b"/session?",
    ];
    debug_assert!(
        REQUESTS
            .iter()
            .all(|needle| needle.len() <= crate::vsock_proxy::INSPECT_OVERLAP)
    );
    REQUESTS
        .iter()
        .any(|needle| bytes.windows(needle.len()).any(|w| w == *needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_waits_for_the_base_not_the_range() {
        let cooperative = MachineConfig {
            ram_bytes: 2 << 30,
            hotplug_bytes: 94 << 30,
            ..MachineConfig::default()
        };
        assert_eq!(boot_ram_mib(&cooperative), 2048);
        let fixed = MachineConfig {
            ram_bytes: 16 << 30,
            ..MachineConfig::default()
        };
        assert_eq!(boot_ram_mib(&fixed), 16384);
    }

    #[test]
    fn the_address_space_reaches_the_top() {
        assert_eq!(ipa_bits_for(1 << 36), 36);
        assert_eq!(ipa_bits_for((1 << 36) + 1), 37);
        assert_eq!(ipa_bits_for(50 << 30), 36);
        assert_eq!(ipa_bits_for(70 << 30), 37);
    }

    #[test]
    fn container_requests_are_inspected_across_every_socket_boundary() {
        for request in [
            "POST /v1.51/containers/create HTTP/1.1\r\n\r\n",
            "POST /v1.51/containers/abc/start HTTP/1.1\r\n\r\n",
            "POST /v1.51/containers/abc/restart HTTP/1.1\r\n\r\n",
            "POST /v1.51/exec/abc/start HTTP/1.1\r\n\r\n",
            "POST /v1.51/build?t=example HTTP/1.1\r\n\r\n",
            "POST /v1.51/session HTTP/1.1\r\n\r\n",
            "POST /v1.51/containers/abc/start?checkpoint=boot HTTP/1.1\r\n\r\n",
            "POST /v1.51/containers/abc/restart?t=10 HTTP/1.1\r\n\r\n",
            "POST /v1.51/build HTTP/1.1\r\n\r\n",
            "POST /v1.51/session?name=build HTTP/1.1\r\n\r\n",
        ] {
            for chunk in 1..=request.len() {
                let inspect: crate::vsock_proxy::Inspector = Arc::new(|bytes| {
                    if starts_a_container(bytes) {
                        Err(io::Error::new(io::ErrorKind::TimedOut, "memory not ready"))
                    } else {
                        Ok(())
                    }
                });
                let mut stream = crate::vsock_proxy::StreamInspector::new(inspect);
                assert!(
                    request
                        .as_bytes()
                        .chunks(chunk)
                        .any(|bytes| stream.check(bytes).is_err()),
                    "missed {request:?} with {chunk}-byte reads"
                );
            }
        }
        assert!(!starts_a_container(b"GET /version HTTP/1.1\r\n\r\n"));
    }
}
