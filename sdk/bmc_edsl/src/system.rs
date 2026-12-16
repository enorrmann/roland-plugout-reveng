use std::collections::{BTreeMap, BTreeSet};

use crate::ir::{
    CoreKind, Kernel, MemAddr, MemBank, MemRef, Op, PokedDecl, PokedId, RingShift, SlotRole,
    SymSlotId,
};
use crate::numfmt::{DspWord, ImmWidth};

// =============================================================================
// 1. Hardware Topology Constants (7-Core, 3-Stage + DSPM Architecture)
// =============================================================================

pub const BANK_WORDS: usize = 0x2000; // 8192 words per bank (13-bit offset)

/// Fixed DAC stereo output slots in IOMD0 (Bank 3).
pub const DAC_OUT_L: u16 = 0x6020;
pub const DAC_OUT_R: u16 = 0x6021;

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(u8)]
pub enum CoreId {
    Dsp0 = 0,
    Dsp1 = 1,
    Dsp2 = 2,
    Dsp3 = 3,
    Dsp4 = 4,
    Dsp5 = 5,
    Dsp6 = 6,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum Stage {
    Stage0, // DSP 0 / DSP 1 (front-end PCM voice mixer / router)
    Stage1, // DSP 2 / DSP 3 (mid-stage bus / router)
    Stage2, // DSP 4 / DSP 5 (main MFX / filter engine -> DAC)
    Dspm,   // DSP 6 (7th engine / mixer core)
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum IomdWindow {
    Iomd0, // 0x6000..=0x60BF (Stage 2 / DSP 4-5 + DAC at 6020..6021)
    Iomd1, // 0x60C0..=0x60DF (Stage 1 / DSP 2-3)
    Iomd2, // 0x60E0..=0x60FF (Stage 0 / DSP 0-1)
}

impl IomdWindow {
    pub const fn flat_range(self) -> (u16, u16) {
        match self {
            Self::Iomd0 => (0x6000, 0x60BF),
            Self::Iomd1 => (0x60C0, 0x60DF),
            Self::Iomd2 => (0x60E0, 0x60FF),
        }
    }

    pub const fn from_flat(flat: u16) -> Option<Self> {
        match flat {
            0x6000..=0x60BF => Some(Self::Iomd0),
            0x60C0..=0x60DF => Some(Self::Iomd1),
            0x60E0..=0x60FF => Some(Self::Iomd2),
            _ => None,
        }
    }

    /// Which stage owns writes into this IOMD window (DSPM may also drive IOMD0).
    pub const fn can_be_written_by(self, core: CoreId) -> bool {
        match (self, core.stage()) {
            (Self::Iomd2, Stage::Stage0) => true,
            (Self::Iomd1, Stage::Stage1) => true,
            (Self::Iomd0, Stage::Stage2 | Stage::Dspm) => true,
            _ => false,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CoreHwInfo {
    pub id: CoreId,
    pub chan: u8,
    pub stage: Stage,
    pub kind: CoreKind,
    pub ctl_base: u32,
    pub prg_base: u32,
    pub dt_base: Option<u32>,
    pub dpc_base: Option<u32>,
    pub iomd: IomdWindow,
}

impl CoreId {
    pub const ALL: [CoreId; 7] = [
        Self::Dsp0,
        Self::Dsp1,
        Self::Dsp2,
        Self::Dsp3,
        Self::Dsp4,
        Self::Dsp5,
        Self::Dsp6,
    ];

    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn stage(self) -> Stage {
        match self {
            Self::Dsp0 | Self::Dsp1 => Stage::Stage0,
            Self::Dsp2 | Self::Dsp3 => Stage::Stage1,
            Self::Dsp4 | Self::Dsp5 => Stage::Stage2,
            Self::Dsp6 => Stage::Dspm,
        }
    }

    pub const fn hw(self) -> CoreHwInfo {
        match self {
            Self::Dsp0 => CoreHwInfo {
                id: self, chan: 0, stage: Stage::Stage0, kind: CoreKind::Standard,
                ctl_base: 0x4110_4000, prg_base: 0x4146_0000,
                dt_base: None, dpc_base: None, iomd: IomdWindow::Iomd2,
            },
            Self::Dsp1 => CoreHwInfo {
                id: self, chan: 1, stage: Stage::Stage0, kind: CoreKind::Standard,
                ctl_base: 0x4110_5000, prg_base: 0x4156_0000,
                dt_base: None, dpc_base: None, iomd: IomdWindow::Iomd2,
            },
            Self::Dsp2 => CoreHwInfo {
                id: self, chan: 2, stage: Stage::Stage1, kind: CoreKind::Standard,
                ctl_base: 0x4110_6000, prg_base: 0x4166_0000,
                dt_base: None, dpc_base: None, iomd: IomdWindow::Iomd1,
            },
            Self::Dsp3 => CoreHwInfo {
                id: self, chan: 3, stage: Stage::Stage1, kind: CoreKind::Standard,
                ctl_base: 0x4110_7000, prg_base: 0x4176_0000,
                dt_base: None, dpc_base: None, iomd: IomdWindow::Iomd1,
            },
            Self::Dsp4 => CoreHwInfo {
                id: self, chan: 4, stage: Stage::Stage2, kind: CoreKind::Standard,
                ctl_base: 0x4110_8000, prg_base: 0x4186_0000,
                dt_base: Some(0x4180_0000), dpc_base: Some(0x4112_4000),
                iomd: IomdWindow::Iomd0,
            },
            Self::Dsp5 => CoreHwInfo {
                id: self, chan: 5, stage: Stage::Stage2, kind: CoreKind::Standard,
                ctl_base: 0x4110_9000, prg_base: 0x4196_0000,
                dt_base: None, dpc_base: None, iomd: IomdWindow::Iomd0,
            },
            Self::Dsp6 => CoreHwInfo {
                id: self, chan: 6, stage: Stage::Dspm, kind: CoreKind::Dspm,
                ctl_base: 0x4110_2000, prg_base: 0x4126_0000,
                dt_base: None, dpc_base: None, iomd: IomdWindow::Iomd0,
            },
        }
    }
}

impl Stage {
    pub const fn pair(self) -> Option<[CoreId; 2]> {
        match self {
            Self::Stage0 => Some([CoreId::Dsp0, CoreId::Dsp1]),
            Self::Stage1 => Some([CoreId::Dsp2, CoreId::Dsp3]),
            Self::Stage2 => Some([CoreId::Dsp4, CoreId::Dsp5]),
            Self::Dspm => None,
        }
    }
}

// =============================================================================
// 2. Bus Handles & Per-Core Bank Allocators
// =============================================================================

/// Reference to an inter-core bus channel (in Bank 3 IOMD or a fixed address).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct BusHandle {
    pub id: u32,
    pub flat_addr: u16,
    pub count: u16,
}

impl BusHandle {
    pub fn channel(self, idx: u16) -> MemAddr {
        assert!(idx < self.count);
        MemAddr::from_flat(self.flat_addr + idx)
    }
}

#[derive(Clone, Debug)]
struct BankAllocator {
    /// Per-bank occupancy bitmaps. Bank 3 (IOMD) is never allocated here.
    used: [Vec<bool>; 8],
}

impl BankAllocator {
    fn new() -> Self {
        Self {
            used: core::array::from_fn(|_| vec![false; BANK_WORDS]),
        }
    }

    fn reserve(&mut self, addr: MemAddr, count: u16) {
        let bank = &mut self.used[addr.bank.index()];
        for i in 0..count {
            let off = (addr.offset + i) as usize;
            if off < BANK_WORDS {
                bank[off] = true;
            }
        }
    }

    /// First-fit contiguous allocation within `[min_off, max_off]`.
    fn alloc_range(
        &mut self,
        bank: MemBank,
        count: u16,
        min_off: u16,
        max_off: u16,
    ) -> Option<MemAddr> {
        assert_ne!(bank, MemBank::Bank3, "Bank 3 (IOMD) must use BusAllocator");
        let n = count as usize;
        let map = &mut self.used[bank.index()];
        let start = min_off as usize;
        let limit = (max_off as usize).min(BANK_WORDS - 1);

        let mut run = 0usize;
        for off in start..=limit {
            if !map[off] {
                run += 1;
                if run == n {
                    let base = off + 1 - n;
                    for k in base..=off {
                        map[k] = true;
                    }
                    return Some(MemAddr { bank, offset: base as u16 });
                }
            } else {
                run = 0;
            }
        }
        None
    }
}

// =============================================================================
// 3. Link Errors & Relocation Manifests
// =============================================================================

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LinkError {
    /// Kernel requires DSP 6 / DSPM hardware but was assigned to DSP 0..5.
    CoreCapabilityMismatch { instance: String, core: CoreId, reason: String },
    /// Symbolic `BusIn`/`BusOut` port was not bound in `port_map`.
    UnboundBusPort { instance: String, port: String },
    /// Bound bus width disagrees with `SymSlotDecl::count`.
    BusWidthMismatch { instance: String, port: String, expected: u16, got: u16 },
    /// Core attempted to drive an IOMD window owned by another stage.
    IllegalIomdWrite { instance: String, core: CoreId, window: IomdWindow, flat_addr: u16 },
    /// Two different cores write the same IOMD bus address (cross-core bus contention).
    CrossCoreBusContention { flat_addr: u16, core_a: CoreId, core_b: CoreId },
    /// Bank ran out of contiguous free words.
    OutOfBankSpace { instance: String, core: CoreId, bank: MemBank, requested: u16 },
    /// IOMD window ran out of bus channels.
    OutOfIomdSpace { window: IomdWindow, requested: u16 },
    /// Symbolic `SymSlotId` referenced in IR does not exist in `Kernel::sym_slots`.
    UnknownSymSlot { instance: String, id: SymSlotId },
    /// Symbolic `elem` index out of bounds for `SymSlotDecl::count`.
    SymElemOutOfBounds { instance: String, id: SymSlotId, elem: u16, count: u16 },
}

/// Relocation entry for a parameter or persistent state slice visible to Cortex-M4F.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataReloc {
    pub core: CoreId,
    pub instance: String,
    pub name: String,
    pub role: SlotRole,
    pub addr: MemAddr,
    pub flat_addr: u16,
    pub count: u16,
}

/// Pre-schedule relocation entry for a runtime-poked immediate.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PokeReloc {
    pub core: CoreId,
    pub instance: String,
    pub name: String,
    pub poked_id: PokedId,
    pub width: ImmWidth,
    pub default: DspWord,
    pub stock_word_offset: Option<u32>,
    /// Populated after `cpsat_sched.py` + assembler place this segment in PRG RAM.
    pub linked_prg_word_offset: Option<u32>,
}

/// One concrete, relocated kernel ready for `cpsat_sched.py` (zero `MemRef::Sym` left).
#[derive(Clone, Debug)]
pub struct LinkedSegment {
    pub instance_name: String,
    pub core: CoreId,
    pub kernel: Kernel,
    pub data_relocs: Vec<DataReloc>,
    pub poke_relocs: Vec<PokeReloc>,
}

#[derive(Clone, Debug)]
pub struct LinkedCore {
    pub hw: CoreHwInfo,
    pub segments: Vec<LinkedSegment>,
    pub ring_shifts: Vec<RingShift>,
}

#[derive(Clone, Debug)]
pub struct SystemBuild {
    pub cores: [LinkedCore; 7],
    pub data_manifest: Vec<DataReloc>,
    pub poke_manifest: Vec<PokeReloc>,
}

impl SystemBuild {
    /// Patch final PRG RAM word offsets emitted by `cpsat_sched.py` / assembler
    /// into the ARM Cortex-M4F poke manifest.
    pub fn finalize_poke_offsets(&mut self, placed: &BTreeMap<(CoreId, String, PokedId), u32>) {
        for p in &mut self.poke_manifest {
            if let Some(&word_off) = placed.get(&(p.core, p.instance.clone(), p.poked_id)) {
                p.linked_prg_word_offset = Some(word_off);
            }
        }
        for core in &mut self.cores {
            for seg in &mut core.segments {
                for p in &mut seg.poke_relocs {
                    if let Some(&word_off) = placed.get(&(p.core, p.instance.clone(), p.poked_id)) {
                        p.linked_prg_word_offset = Some(word_off);
                    }
                }
            }
        }
    }
}

// =============================================================================
// 4. `DspSystem` Topology Builder & Linker
// =============================================================================

struct PendingInstance {
    instance_name: String,
    core: CoreId,
    template: Kernel,
    /// Maps symbolic `BusIn` / `BusOut` port names to concrete `BusHandle`s.
    bus_bindings: BTreeMap<String, BusHandle>,
}

pub struct DspSystem {
    iomd_used: Vec<bool>, // 0x6000..=0x60FF (256 slots)
    next_bus_id: u32,
    explicit_reserves: [Vec<(MemAddr, u16)>; 7],
    instances: Vec<PendingInstance>,
    /// Per-bank allocation windows (override if stock firmware reserves low offsets).
    pub bank_alloc_bounds: BTreeMap<MemBank, (u16, u16)>,
}

impl DspSystem {
    pub fn new() -> Self {
        let mut iomd_used = vec![false; 256];
        // Pre-reserve fixed hardware DAC stereo output at IOMD0[6020..6021].
        iomd_used[(DAC_OUT_L - 0x6000) as usize] = true;
        iomd_used[(DAC_OUT_R - 0x6000) as usize] = true;

        let mut bank_alloc_bounds = BTreeMap::new();
        bank_alloc_bounds.insert(MemBank::Bank0, (0x0000, 0x1FFF));
        bank_alloc_bounds.insert(MemBank::Bank1, (0x0000, 0x1FFF));
        bank_alloc_bounds.insert(MemBank::Bank5, (0x0000, 0x1FFF));
        bank_alloc_bounds.insert(MemBank::Bank6, (0x0000, 0x1FFF));

        Self {
            iomd_used,
            next_bus_id: 0,
            explicit_reserves: core::array::from_fn(|_| Vec::new()),
            instances: Vec::new(),
            bank_alloc_bounds,
        }
    }

    /// Reference the hardware DAC stereo output bus (`IOMD0[6020..6021]`).
    pub fn dac_stereo_bus(&mut self) -> BusHandle {
        let id = self.next_bus_id;
        self.next_bus_id += 1;
        BusHandle { id, flat_addr: DAC_OUT_L, count: 2 }
    }

    /// Reserve a stock/hardware memory range on a specific core so symbolic
    /// allocators never collide with it (e.g. DMA buffers or untouched stock segments).
    pub fn reserve_core_range(&mut self, core: CoreId, flat_start: u16, count: u16) {
        let addr = MemAddr::from_flat(flat_start);
        if addr.bank == MemBank::Bank3 && flat_start <= 0x60FF {
            for i in 0..count {
                let idx = (flat_start + i - 0x6000) as usize;
                if idx < self.iomd_used.len() {
                    self.iomd_used[idx] = true;
                }
            }
        } else {
            self.explicit_reserves[core.index()].push((addr, count));
        }
    }

    /// Allocate a contiguous multi-channel audio bus inside an IOMD window.
    pub fn alloc_bus(&mut self, window: IomdWindow, channels: u16) -> Result<BusHandle, LinkError> {
        let (lo, hi) = window.flat_range();
        let n = channels as usize;
        let mut run = 0usize;

        for flat in lo..=hi {
            let idx = (flat - 0x6000) as usize;
            if !self.iomd_used[idx] {
                run += 1;
                if run == n {
                    let base = flat + 1 - channels;
                    for k in 0..channels {
                        self.iomd_used[(base + k - 0x6000) as usize] = true;
                    }
                    let id = self.next_bus_id;
                    self.next_bus_id += 1;
                    return Ok(BusHandle { id, flat_addr: base, count: channels });
                }
            } else {
                run = 0;
            }
        }
        Err(LinkError::OutOfIomdSpace { window, requested: channels })
    }

    /// Attach a lifted stock segment (all addresses already `MemRef::Fixed`) to a core.
    pub fn add_stock_segment(&mut self, core: CoreId, kernel: Kernel) {
        self.instances.push(PendingInstance {
            instance_name: kernel.name.clone(),
            core,
            template: kernel,
            bus_bindings: BTreeMap::new(),
        });
    }

    /// Instantiate a relocatable template kernel onto a specific core.
    pub fn add_instance(
        &mut self,
        core: CoreId,
        instance_name: impl Into<String>,
        template: Kernel,
        bus_bindings: BTreeMap<String, BusHandle>,
    ) {
        self.instances.push(PendingInstance {
            instance_name: instance_name.into(),
            core,
            template,
            bus_bindings,
        });
    }

    /// Stamp out `count` instances of a template evenly across a paired stage
    /// (e.g. 8 voices split 4/4 across DSP 0 & DSP 1, or MFX split across DSP 4 & DSP 5).
    pub fn add_pair_instances(
        &mut self,
        stage: Stage,
        prefix: &str,
        template: &Kernel,
        count: usize,
        mut bind_ports: impl FnMut(usize, CoreId) -> BTreeMap<String, BusHandle>,
    ) {
        let [c0, c1] = stage.pair().expect("Stage::Dspm is a single core, not a pair");
        for i in 0..count {
            let core = if i % 2 == 0 { c0 } else { c1 };
            let name = format!("{prefix}_{i}");
            let bindings = bind_ports(i, core);
            self.add_instance(core, name, template.clone(), bindings);
        }
    }

    /// Validate core capabilities + IOMD routing, allocate all symbolic slots,
    /// and produce concrete `Kernel`s + Cortex-M4F relocation manifests.
    pub fn link(self) -> Result<SystemBuild, Vec<LinkError>> {
        let mut errors = Vec::new();
        let mut allocs: [BankAllocator; 7] = core::array::from_fn(|_| BankAllocator::new());

        // Pass 1: Reserve explicit ranges and every `MemRef::Fixed` address used by
        // stock segments on each core before allocating any symbolic slots.
        for core in CoreId::ALL {
            for &(addr, count) in &self.explicit_reserves[core.index()] {
                allocs[core.index()].reserve(addr, count);
            }
        }
        for inst in &self.instances {
            let alloc = &mut allocs[inst.core.index()];
            for blk in &inst.template.blocks {
                for op_inst in &blk.insts {
                    match &op_inst.op {
                        Op::LoadDirect(MemRef::Fixed(a))
                        | Op::StoreDirect { addr: MemRef::Fixed(a), .. } => {
                            if a.bank != MemBank::Bank3 {
                                alloc.reserve(*a, 1);
                            }
                        }
                        _ => {}
                    }
                }
            }
            for ring in &inst.template.ring_shifts {
                for &off in &ring.addrs {
                    alloc.reserve(MemAddr { bank: ring.bank, offset: off }, 1);
                }
            }
        }

        // Pass 2: Check capabilities, allocate symbolic slots, rewrite IR, verify IOMD writes.
        let mut iomd_writer: BTreeMap<u16, CoreId> = BTreeMap::new();
        let mut linked_cores: [LinkedCore; 7] = core::array::from_fn(|i| LinkedCore {
            hw: CoreId::ALL[i].hw(),
            segments: Vec::new(),
            ring_shifts: Vec::new(),
        });
        let mut data_manifest = Vec::new();
        let mut poke_manifest = Vec::new();

        for inst in self.instances {
            if let Err(e) = check_core_capabilities(&inst.instance_name, inst.core, &inst.template) {
                errors.push(e);
                continue;
            }

            // Resolve every `SymSlotDecl` to a concrete base `MemAddr`.
            let mut sym_map: BTreeMap<SymSlotId, (MemAddr, u16)> = BTreeMap::new();
            let mut seg_data_relocs = Vec::new();
            let mut new_rings = inst.template.ring_shifts.clone();

            for decl in &inst.template.sym_slots {
                match decl.role {
                    SlotRole::BusIn | SlotRole::BusOut => {
                        let Some(&bus) = inst.bus_bindings.get(&decl.name) else {
                            errors.push(LinkError::UnboundBusPort {
                                instance: inst.instance_name.clone(),
                                port: decl.name.clone(),
                            });
                            continue;
                        };
                        if bus.count != decl.count {
                            errors.push(LinkError::BusWidthMismatch {
                                instance: inst.instance_name.clone(),
                                port: decl.name.clone(),
                                expected: decl.count,
                                got: bus.count,
                            });
                            continue;
                        }
                        if decl.role == SlotRole::BusOut {
                            for ch in 0..bus.count {
                                let flat = bus.flat_addr + ch;
                                check_iomd_write(
                                    &inst.instance_name,
                                    inst.core,
                                    flat,
                                    &mut iomd_writer,
                                    &mut errors,
                                );
                            }
                        }
                        let base = MemAddr::from_flat(bus.flat_addr);
                        sym_map.insert(decl.id, (base, decl.count));
                        seg_data_relocs.push(DataReloc {
                            core: inst.core,
                            instance: inst.instance_name.clone(),
                            name: decl.name.clone(),
                            role: decl.role,
                            addr: base,
                            flat_addr: bus.flat_addr,
                            count: decl.count,
                        });
                    }
                    SlotRole::State | SlotRole::Param | SlotRole::Scratch | SlotRole::Table => {
                        let bank = match decl.role {
                            SlotRole::State => MemBank::Bank0,
                            SlotRole::Param => MemBank::Bank6,
                            SlotRole::Scratch => MemBank::Bank1,
                            SlotRole::Table => MemBank::Bank5,
                            _ => unreachable!(),
                        };
                        let (lo, hi) = self
                            .bank_alloc_bounds
                            .get(&bank)
                            .copied()
                            .unwrap_or((0, (BANK_WORDS - 1) as u16));
                        let Some(base) = allocs[inst.core.index()].alloc_range(bank, decl.count, lo, hi) else {
                            errors.push(LinkError::OutOfBankSpace {
                                instance: inst.instance_name.clone(),
                                core: inst.core,
                                bank,
                                requested: decl.count,
                            });
                            continue;
                        };
                        sym_map.insert(decl.id, (base, decl.count));
                        if decl.ring_shift && decl.count > 1 {
                            new_rings.push(RingShift {
                                bank,
                                addrs: (0..decl.count).map(|k| base.offset + k).collect(),
                            });
                        }
                        seg_data_relocs.push(DataReloc {
                            core: inst.core,
                            instance: inst.instance_name.clone(),
                            name: decl.name.clone(),
                            role: decl.role,
                            addr: base,
                            flat_addr: base.to_flat(),
                            count: decl.count,
                        });
                    }
                }
            }

            // Rewrite all `MemRef::Sym` -> `MemRef::Fixed` and audit fixed IOMD stores.
            let mut relocated = inst.template;
            relocated.name = inst.instance_name.clone();
            relocated.ring_shifts = new_rings.clone();

            for blk in &mut relocated.blocks {
                for ir_inst in &mut blk.insts {
                    match &mut ir_inst.op {
                        Op::LoadDirect(r) => {
                            if let Err(e) = resolve_memref(&inst.instance_name, r, &sym_map) {
                                errors.push(e);
                            }
                        }
                        Op::StoreDirect { addr, .. } => {
                            if let Err(e) = resolve_memref(&inst.instance_name, addr, &sym_map) {
                                errors.push(e);
                            } else if let MemRef::Fixed(a) = *addr {
                                if a.bank == MemBank::Bank3 {
                                    check_iomd_write(
                                        &inst.instance_name,
                                        inst.core,
                                        a.to_flat(),
                                        &mut iomd_writer,
                                        &mut errors,
                                    );
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }

            let seg_pokes: Vec<PokeReloc> = relocated
                .poked_imms
                .iter()
                .map(|p: &PokedDecl| PokeReloc {
                    core: inst.core,
                    instance: inst.instance_name.clone(),
                    name: p.name.clone(),
                    poked_id: p.id,
                    width: p.width,
                    default: p.default,
                    stock_word_offset: p.stock_word_offset,
                    linked_prg_word_offset: None,
                })
                .collect();

            data_manifest.extend(seg_data_relocs.iter().cloned());
            poke_manifest.extend(seg_pokes.iter().cloned());

            let lc = &mut linked_cores[inst.core.index()];
            lc.ring_shifts.extend(new_rings);
            lc.segments.push(LinkedSegment {
                instance_name: inst.instance_name,
                core: inst.core,
                kernel: relocated,
                data_relocs: seg_data_relocs,
                poke_relocs: seg_pokes,
            });
        }

        if errors.is_empty() {
            Ok(SystemBuild {
                cores: linked_cores,
                data_manifest,
                poke_manifest,
            })
        } else {
            Err(errors)
        }
    }
}

fn check_core_capabilities(instance: &str, core: CoreId, kernel: &Kernel) -> Result<(), LinkError> {
    if core.hw().kind == CoreKind::Dspm {
        return Ok(());
    }
    if kernel.required_core == CoreKind::Dspm {
        return Err(LinkError::CoreCapabilityMismatch {
            instance: instance.into(),
            core,
            reason: "kernel declares CoreKind::Dspm".into(),
        });
    }
    for blk in &kernel.blocks {
        for inst in &blk.insts {
            match &inst.op {
                Op::Dsp6EnvWrite { .. } => {
                    return Err(LinkError::CoreCapabilityMismatch {
                        instance: instance.into(),
                        core,
                        reason: "st_dspm9c (Dsp6EnvWrite) is inert on DSP 0..5".into(),
                    });
                }
                Op::StoreDirect { addr: MemRef::Fixed(a), .. } if a.bank == MemBank::Bank7 => {
                    return Err(LinkError::CoreCapabilityMismatch {
                        instance: instance.into(),
                        core,
                        reason: "Bank 7 store (stb7_60) requires DSP 6 / DSPM".into(),
                    });
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn check_iomd_write(
    instance: &str,
    core: CoreId,
    flat_addr: u16,
    writers: &mut BTreeMap<u16, CoreId>,
    errors: &mut Vec<LinkError>,
) {
    if let Some(win) = IomdWindow::from_flat(flat_addr) {
        if !win.can_be_written_by(core) {
            errors.push(LinkError::IllegalIomdWrite {
                instance: instance.into(),
                core,
                window: win,
                flat_addr,
            });
        }
        if let Some(&prev_core) = writers.get(&flat_addr) {
            if prev_core != core {
                errors.push(LinkError::CrossCoreBusContention {
                    flat_addr,
                    core_a: prev_core,
                    core_b: core,
                });
            }
        } else {
            writers.insert(flat_addr, core);
        }
    }
}

fn resolve_memref(
    instance: &str,
    r: &mut MemRef,
    sym_map: &BTreeMap<SymSlotId, (MemAddr, u16)>,
) -> Result<(), LinkError> {
    if let MemRef::Sym { id, elem } = *r {
        let Some(&(base, count)) = sym_map.get(&id) else {
            return Err(LinkError::UnknownSymSlot { instance: instance.into(), id });
        };
        if elem >= count {
            return Err(LinkError::SymElemOutOfBounds {
                instance: instance.into(),
                id,
                elem,
                count,
            });
        }
        *r = MemRef::Fixed(MemAddr { bank: base.bank, offset: base.offset + elem });
    }
    Ok(())
}