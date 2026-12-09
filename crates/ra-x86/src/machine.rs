//! An interpreter for the 32-bit x86 code of the game's executable.
//!
//! The game's logic runs as the original machine code. The engine marks
//! addresses (engine functions, imports) as *hooks*: when execution reaches
//! one, the [`Host`] handles it in Rust instead, then the machine returns to
//! the caller as if the function had run.
//!
//! Integer instructions, the string instructions and the x87 FPU subset that
//! MSVC 6 code uses are implemented. Anything else stops the machine with a
//! description, which is how missing pieces are found.

use std::collections::{HashMap, HashSet};
use std::fmt;

use iced_x86::{
    ConditionCode, Decoder, DecoderOptions, Formatter, Instruction, IntelFormatter, MemorySize,
    Mnemonic, OpKind, Register,
};

use crate::mem::{Fault, Memory};
use crate::pe::Pe;
use crate::uop::{self, Op, Opd, Uop, NO_REG};

/// Return address pushed by [`Machine::call`]; reaching it ends the call.
pub const SENTINEL: u32 = 0xDEAD_0000;
/// Imported functions get fake addresses here.
pub const THUNKS: u32 = 0xF000_0000;
pub const STACK_TOP: u32 = 0x0800_0000;
pub const STACK_SIZE: u32 = 0x0010_0000;
pub const HEAP_BASE: u32 = 0x1000_0000;
pub const TIB_BASE: u32 = 0x7FFD_E000;

/// -2^63: x87 integer stores outside [-2^63, 2^63) give the "integer
/// indefinite" value instead.
pub const I64_LOW: f64 = i64::MIN as f64;

/// Why the machine stopped.
#[derive(Debug, Clone)]
pub enum Stop {
    Fault { fault: Fault, eip: u32 },
    Unsupported { what: String, eip: u32 },
    /// An import that no hook handles.
    Import { name: String, caller: u32 },
    DivideError { eip: u32 },
    Host(String),
    StepLimit { eip: u32 },
    /// The current thread blocked in a hooked call (see [`Flow::Yield`]).
    /// `eip` still points at the hook, so resuming re-runs the call.
    Yield { eip: u32 },
    /// The program asked to exit.
    Exit(u32),
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Stop::Fault { fault, eip } => write!(f, "{fault} at eip {eip:#010x}"),
            Stop::Unsupported { what, eip } => write!(f, "unsupported `{what}` at {eip:#010x}"),
            Stop::Import { name, caller } => {
                write!(f, "unhandled import {name} called from {caller:#010x}")
            }
            Stop::DivideError { eip } => write!(f, "divide error at {eip:#010x}"),
            Stop::Host(s) => write!(f, "host: {s}"),
            Stop::StepLimit { eip } => write!(f, "step limit reached at {eip:#010x}"),
            Stop::Yield { eip } => write!(f, "thread blocked at {eip:#010x}"),
            Stop::Exit(code) => write!(f, "program exited with code {code}"),
        }
    }
}

impl std::error::Error for Stop {}

/// What a hook decided.
pub enum Flow {
    /// Return to the caller with this eax, popping `pop` bytes of arguments
    /// (stdcall); cdecl functions use 0.
    Return { eax: u32, pop: u32 },
    /// Run the original code after all (the hook only observed the call).
    Run,
    /// The call blocks: stop with [`Stop::Yield`], leaving the machine at the
    /// hook so that resuming calls the hook again.
    Yield,
    Exit(u32),
    /// Continue at this address (a fast path that replaced a stretch of
    /// code inside a function, leaving the exact state the code would).
    Jump(u32),
    Stop(String),
}

pub trait Host {
    /// Called when execution reaches a hooked address. At that point the
    /// return address is at `[esp]` and the arguments follow it.
    fn hook(&mut self, m: &mut Machine, addr: u32) -> Flow;
}

#[derive(Clone)]
pub struct Fpu {
    st: [f64; 8],
    top: usize,
    pub c0: bool,
    pub c1: bool,
    pub c2: bool,
    pub c3: bool,
    pub control: u16,
}

impl Default for Fpu {
    fn default() -> Self {
        Fpu { st: [0.0; 8], top: 0, c0: false, c1: false, c2: false, c3: false, control: 0x037f }
    }
}

impl Fpu {
    /// The eight registers (physical order) and the top-of-stack index.
    pub fn regs(&self) -> ([f64; 8], usize) {
        (self.st, self.top)
    }
    pub fn get(&self, i: usize) -> f64 {
        self.st[(self.top + i) & 7]
    }
    fn set(&mut self, i: usize, v: f64) {
        self.st[(self.top + i) & 7] = v;
    }
    fn push(&mut self, v: f64) {
        self.top = (self.top + 7) & 7;
        self.st[self.top] = v;
    }
    pub fn pop(&mut self) -> f64 {
        let v = self.st[self.top];
        self.top = (self.top + 1) & 7;
        v
    }
    fn status(&self) -> u16 {
        (self.c0 as u16) << 8
            | (self.c1 as u16) << 9
            | (self.c2 as u16) << 10
            | (self.top as u16 & 7) << 11
            | (self.c3 as u16) << 14
    }
    fn compare(&mut self, a: f64, b: f64) {
        let (c3, c2, c0) = if a.is_nan() || b.is_nan() {
            (true, true, true)
        } else if a > b {
            (false, false, false)
        } else if a < b {
            (false, false, true)
        } else {
            (true, false, false)
        };
        self.c3 = c3;
        self.c2 = c2;
        self.c0 = c0;
    }
    /// Rounds according to the control word's rounding mode.
    fn round(&self, v: f64) -> f64 {
        match (self.control >> 10) & 3 {
            0 => {
                // Round half to even.
                let r = v.round();
                if (v - v.trunc()).abs() == 0.5 { 2.0 * (v / 2.0).round() } else { r }
            }
            1 => v.floor(),
            2 => v.ceil(),
            _ => v.trunc(),
        }
    }
}

#[derive(Clone, Default)]
pub struct Cpu {
    /// EAX, ECX, EDX, EBX, ESP, EBP, ESI, EDI.
    pub r: [u32; 8],
    pub eip: u32,
    pub cf: bool,
    pub zf: bool,
    pub sf: bool,
    pub of: bool,
    /// Parity is computed only when tested: the low byte of the last result.
    pub pfv: u8,
    pub df: bool,
    pub fpu: Fpu,
}

impl Cpu {
    #[inline]
    pub fn pf(&self) -> bool {
        self.pfv.count_ones().is_multiple_of(2)
    }
    pub fn set_pf(&mut self, pf: bool) {
        self.pfv = if pf { 0 } else { 1 };
    }
}

pub const EAX: usize = 0;
pub const ECX: usize = 1;
pub const EDX: usize = 2;
pub const EBX: usize = 3;
pub const ESP: usize = 4;
pub const EBP: usize = 5;
pub const ESI: usize = 6;
pub const EDI: usize = 7;

pub struct Machine {
    pub cpu: Cpu,
    pub mem: Memory,
    /// Hooks outside the image (import and COM thunks, ...).
    hooks: HashSet<u32>,
    /// Hooks inside the image, as a bitmap over its bytes.
    image_hooks: Vec<u64>,
    image_base: u32,
    imports: HashMap<u32, String>,
    /// Decoded instructions: image addresses index `code_index` (0 = not
    /// decoded yet, else 1 + index into `code`); other addresses use `cache`.
    code_index: Vec<u32>,
    code: Vec<(Uop, Instruction)>,
    /// Decoded addresses outside the image -> index into `code`.
    cache: HashMap<u32, u32>,
    /// Set when a hook answered [`Flow::Run`], so the hooked instruction runs once.
    skip_hook: Option<u32>,
    heap_next: u32,
    pub steps: u64,
    pub step_limit: u64,
    /// When set, counts instructions that take the general (slow) path.
    pub slow_counts: Option<HashMap<Mnemonic, u64>>,
    /// When set, every call target is recorded (for exploration).
    pub call_log: Option<Vec<(u32, u32)>>,
}

fn mask(size: u32) -> u32 {
    match size {
        1 => 0xff,
        2 => 0xffff,
        _ => 0xffff_ffff,
    }
}

fn sign_bit(size: u32) -> u32 {
    match size {
        1 => 0x80,
        2 => 0x8000,
        _ => 0x8000_0000,
    }
}

fn sext(v: u32, size: u32) -> u32 {
    match size {
        1 => v as u8 as i8 as i32 as u32,
        2 => v as u16 as i16 as i32 as u32,
        _ => v,
    }
}

fn reg_index(r: Register) -> usize {
    (r.full_register32() as u32 - Register::EAX as u32) as usize
}

fn is_high_byte(r: Register) -> bool {
    matches!(r, Register::AH | Register::CH | Register::DH | Register::BH)
}

impl Machine {
    /// Maps the executable: its sections at their addresses, the rest of the
    /// image zeroed (`.data`'s uninitialised part), a stack, a heap area and
    /// a thread block. Each import slot points at a fake thunk address that
    /// is hooked, so imports reach the [`Host`].
    pub fn new(pe: &Pe) -> Machine {
        let mut mem = Memory::default();
        mem.map("image", pe.image_base, pe.image_size as usize);
        {
            let img = mem.region_mut("image").unwrap();
            for s in &pe.sections {
                let o = s.virtual_address as usize;
                let n = s.raw.len().min(s.virtual_size.max(s.raw.len() as u32) as usize);
                img.data[o..o + n].copy_from_slice(&s.raw[..n]);
            }
        }
        mem.map("stack", STACK_TOP - STACK_SIZE, STACK_SIZE as usize);
        mem.map("tib", TIB_BASE, 0x1000);
        mem.map("heap", HEAP_BASE, 0);

        let mut m = Machine {
            cpu: Cpu::default(),
            mem,
            hooks: HashSet::new(),
            image_hooks: vec![0; (pe.image_size as usize).div_ceil(64)],
            image_base: pe.image_base,
            imports: HashMap::new(),
            code_index: vec![0; pe.image_size as usize],
            code: Vec::new(),
            cache: HashMap::new(),
            skip_hook: None,
            heap_next: HEAP_BASE,
            steps: 0,
            step_limit: u64::MAX,
            call_log: None,
            slow_counts: None,
        };
        for (i, imp) in pe.imports.iter().enumerate() {
            let thunk = THUNKS + 16 * i as u32;
            m.mem.write32(imp.slot, thunk).expect("import slot inside the image");
            m.imports.insert(thunk, format!("{}!{}", imp.dll.to_ascii_uppercase(), imp.name));
            m.hooks.insert(thunk);
        }
        // fs:[0] = end of the SEH chain.
        m.mem.write32(TIB_BASE, 0xffff_ffff).unwrap();
        m.mem.write32(TIB_BASE + 0x18, TIB_BASE).unwrap();
        m.cpu.r[ESP] = STACK_TOP - 16;
        m
    }

    pub fn hook(&mut self, addr: u32) {
        match self.image_offset(addr) {
            Some(o) => self.image_hooks[o / 64] |= 1 << (o % 64),
            None => {
                self.hooks.insert(addr);
            }
        }
    }

    #[inline]
    fn image_offset(&self, addr: u32) -> Option<usize> {
        let o = addr.wrapping_sub(self.image_base) as usize;
        (o < self.code_index.len()).then_some(o)
    }

    pub fn unhook(&mut self, addr: u32) {
        match self.image_offset(addr) {
            Some(o) => self.image_hooks[o / 64] &= !(1 << (o % 64)),
            None => {
                self.hooks.remove(&addr);
            }
        }
    }

    /// Makes the next step at the current address run the original code
    /// even if it is hooked (for comparing a fast path with the original).
    pub fn bypass_hook_once(&mut self) {
        self.skip_hook = Some(self.cpu.eip);
    }

    pub fn is_hooked(&self, addr: u32) -> bool {
        match self.image_offset(addr) {
            Some(o) => self.image_hooks[o / 64] & (1 << (o % 64)) != 0,
            None => self.hooks.contains(&addr),
        }
    }

    /// The `DLL!name` of an import thunk address.
    pub fn import_name(&self, addr: u32) -> Option<&str> {
        self.imports.get(&addr).map(|s| s.as_str())
    }

    /// The thunk address of an import, by `DLL!name`.
    pub fn import_addr(&self, name: &str) -> Option<u32> {
        self.imports.iter().find(|(_, n)| n.eq_ignore_ascii_case(name)).map(|(a, _)| *a)
    }

    /// Allocates zeroed guest memory (16-byte aligned) from the heap area.
    pub fn alloc(&mut self, size: u32) -> u32 {
        let addr = self.heap_next;
        let size = (size.max(1) + 15) & !15;
        self.heap_next += size;
        let heap = self.mem.region_mut("heap").unwrap();
        heap.data.resize((self.heap_next - HEAP_BASE) as usize, 0);
        addr
    }

    /// The n-th 32-bit argument of a hooked function (0 = first).
    pub fn arg(&self, n: u32) -> Result<u32, Fault> {
        self.mem.read32(self.cpu.r[ESP] + 4 + 4 * n)
    }

    pub fn push(&mut self, v: u32) -> Result<(), Fault> {
        self.cpu.r[ESP] = self.cpu.r[ESP].wrapping_sub(4);
        self.mem.write32(self.cpu.r[ESP], v)
    }

    pub fn pop(&mut self) -> Result<u32, Fault> {
        let v = self.mem.read32(self.cpu.r[ESP])?;
        self.cpu.r[ESP] = self.cpu.r[ESP].wrapping_add(4);
        Ok(v)
    }

    /// Calls a guest function (cdecl) and runs until it returns.
    pub fn call(&mut self, host: &mut dyn Host, addr: u32, args: &[u32]) -> Result<u32, Stop> {
        let saved_eip = self.cpu.eip;
        let esp = self.cpu.r[ESP];
        let fault = |fault| Stop::Fault { fault, eip: addr };
        for &a in args.iter().rev() {
            self.push(a).map_err(fault)?;
        }
        self.push(SENTINEL).map_err(fault)?;
        self.cpu.eip = addr;
        while self.cpu.eip != SENTINEL {
            self.step(host)?;
        }
        self.cpu.r[ESP] = esp;
        self.cpu.eip = saved_eip;
        Ok(self.cpu.r[EAX])
    }

    /// Runs until something stops the machine.
    pub fn run(&mut self, host: &mut dyn Host) -> Stop {
        loop {
            if let Err(stop) = self.step(host) {
                return stop;
            }
        }
    }

    /// Disassembles the instruction at `addr` (for messages).
    pub fn disasm(&mut self, addr: u32) -> String {
        match self.decode(addr) {
            Ok(ins) => {
                let mut s = String::new();
                IntelFormatter::new().format(&ins, &mut s);
                s
            }
            Err(_) => "??".into(),
        }
    }

    fn decode(&mut self, eip: u32) -> Result<Instruction, Stop> {
        let i = self.code_slot(eip)?;
        Ok(self.code[i].1)
    }

    /// Index into `code` of the decoded instruction at `eip`.
    #[inline(always)]
    fn code_slot(&mut self, eip: u32) -> Result<usize, Stop> {
        if let Some(o) = self.image_offset(eip) {
            let i = self.code_index[o];
            if i != 0 {
                return Ok(i as usize - 1);
            }
        }
        self.decode_new(eip)
    }

    #[cold]
    fn decode_new(&mut self, eip: u32) -> Result<usize, Stop> {
        let off = self.image_offset(eip);
        if off.is_none()
            && let Some(&i) = self.cache.get(&eip)
        {
            return Ok(i as usize);
        }
        let mut len = 15;
        let bytes = loop {
            match self.mem.slice(eip, len) {
                Ok(b) => break b,
                Err(_) if len > 1 => len -= 1,
                Err(fault) => return Err(Stop::Fault { fault, eip }),
            }
        };
        let mut dec = Decoder::with_ip(32, bytes, eip as u64, DecoderOptions::NONE);
        let ins = dec.decode();
        if ins.is_invalid() {
            return Err(Stop::Unsupported { what: "invalid instruction".into(), eip });
        }
        self.code.push((uop::build(&ins), ins));
        let i = self.code.len() - 1;
        match off {
            Some(o) => self.code_index[o] = i as u32 + 1,
            None => {
                self.cache.insert(eip, i as u32);
            }
        }
        Ok(i)
    }

    /// Executes one instruction (or one hook).
    pub fn step(&mut self, host: &mut dyn Host) -> Result<(), Stop> {
        let eip = self.cpu.eip;
        if self.is_hooked(eip) && self.skip_hook != Some(eip) {
            return self.run_hook(host, eip);
        }
        self.skip_hook = None;
        self.steps += 1;
        if self.steps > self.step_limit {
            return Err(Stop::StepLimit { eip });
        }
        let i = self.code_slot(eip)?;
        let u: *const Uop = &self.code[i].0;
        // SAFETY: `code` only grows in `decode_new`, which `exec_fast` never
        // reaches (it runs no hooks and decodes nothing), so the entry stays
        // in place while it is borrowed here.
        let u = unsafe { &*u };
        self.cpu.eip = u.next;
        if u.op == Op::Slow {
            let ins = self.code[i].1;
            if let Some(c) = &mut self.slow_counts {
                *c.entry(ins.mnemonic()).or_default() += 1;
            }
            let r = self.exec(&ins, host);
            if r.is_err() {
                self.cpu.eip = eip;
            }
            return r;
        }
        match self.exec_fast(u) {
            Ok(()) => Ok(()),
            Err(fault) => {
                self.cpu.eip = eip;
                Err(fault_stop(fault, eip))
            }
        }
    }

    fn run_hook(&mut self, host: &mut dyn Host, addr: u32) -> Result<(), Stop> {
        match host.hook(self, addr) {
            Flow::Return { eax, pop } => {
                self.cpu.r[EAX] = eax;
                let ret = self.pop().map_err(|fault| Stop::Fault { fault, eip: addr })?;
                self.cpu.r[ESP] = self.cpu.r[ESP].wrapping_add(pop);
                self.cpu.eip = ret;
                Ok(())
            }
            Flow::Run => {
                if let Some(name) = self.imports.get(&addr) {
                    let caller = self.mem.read32(self.cpu.r[ESP]).unwrap_or(0);
                    return Err(Stop::Import { name: name.clone(), caller });
                }
                self.skip_hook = Some(addr);
                Ok(())
            }
            Flow::Yield => Err(Stop::Yield { eip: addr }),
            Flow::Exit(code) => Err(Stop::Exit(code)),
            Flow::Jump(to) => {
                self.cpu.eip = to;
                Ok(())
            }
            Flow::Stop(s) => Err(Stop::Host(s)),
        }
    }

    // ---- operands -------------------------------------------------------

    fn reg(&self, r: Register) -> u32 {
        let v = self.cpu.r[reg_index(r)];
        match r.size() {
            1 if is_high_byte(r) => (v >> 8) & 0xff,
            1 => v & 0xff,
            2 => v & 0xffff,
            _ => v,
        }
    }

    fn set_reg(&mut self, r: Register, v: u32) {
        let i = reg_index(r);
        let old = self.cpu.r[i];
        self.cpu.r[i] = match r.size() {
            1 if is_high_byte(r) => (old & !0xff00) | ((v & 0xff) << 8),
            1 => (old & !0xff) | (v & 0xff),
            2 => (old & !0xffff) | (v & 0xffff),
            _ => v,
        };
    }

    fn ea(&self, ins: &Instruction) -> u32 {
        let mut a = ins.memory_displacement32();
        if ins.memory_base() != Register::None {
            a = a.wrapping_add(self.cpu.r[reg_index(ins.memory_base())]);
        }
        if ins.memory_index() != Register::None {
            a = a.wrapping_add(
                self.cpu.r[reg_index(ins.memory_index())].wrapping_mul(ins.memory_index_scale()),
            );
        }
        if ins.memory_segment() == Register::FS {
            a = a.wrapping_add(TIB_BASE);
        }
        a
    }

    fn op_size(&self, ins: &Instruction, i: u32) -> u32 {
        match ins.op_kind(i) {
            OpKind::Register => ins.op_register(i).size() as u32,
            OpKind::Memory => ins.memory_size().size() as u32,
            OpKind::Immediate8 => 1,
            OpKind::Immediate16 | OpKind::Immediate8to16 => 2,
            _ => 4,
        }
    }

    fn read_op(&self, ins: &Instruction, i: u32) -> Result<u32, Stop> {
        Ok(match ins.op_kind(i) {
            OpKind::Register => self.reg(ins.op_register(i)),
            OpKind::Memory => {
                let size = ins.memory_size().size() as u32;
                let a = self.ea(ins);
                self.mem
                    .read(a, size.min(4))
                    .map_err(|fault| Stop::Fault { fault, eip: ins.ip32() })?
            }
            OpKind::Immediate8 => ins.immediate8() as u32,
            OpKind::Immediate16 => ins.immediate16() as u32,
            OpKind::Immediate32 => ins.immediate32(),
            OpKind::Immediate8to16 => ins.immediate8to16() as u16 as u32,
            OpKind::Immediate8to32 => ins.immediate8to32() as u32,
            OpKind::NearBranch32 => ins.near_branch32(),
            k => {
                return Err(Stop::Unsupported { what: format!("operand kind {k:?}"), eip: ins.ip32() });
            }
        })
    }

    fn write_op(&mut self, ins: &Instruction, i: u32, v: u32) -> Result<(), Stop> {
        match ins.op_kind(i) {
            OpKind::Register => {
                self.set_reg(ins.op_register(i), v);
                Ok(())
            }
            OpKind::Memory => {
                let size = ins.memory_size().size() as u32;
                let a = self.ea(ins);
                self.mem.write(a, size, v).map_err(|fault| Stop::Fault { fault, eip: ins.ip32() })
            }
            k => Err(Stop::Unsupported { what: format!("write to {k:?}"), eip: ins.ip32() }),
        }
    }

    // ---- flags ----------------------------------------------------------

    fn set_szp(&mut self, r: u32, size: u32) {
        let r = r & mask(size);
        self.cpu.zf = r == 0;
        self.cpu.sf = r & sign_bit(size) != 0;
        self.cpu.pfv = r as u8;
    }

    fn add(&mut self, a: u32, b: u32, carry: bool, size: u32) -> u32 {
        let m = mask(size) as u64;
        let full = (a as u64 & m) + (b as u64 & m) + carry as u64;
        let r = (full & m) as u32;
        self.cpu.cf = full > m;
        self.cpu.of = ((a ^ r) & (b ^ r) & sign_bit(size)) != 0;
        self.set_szp(r, size);
        r
    }

    fn sub(&mut self, a: u32, b: u32, borrow: bool, size: u32) -> u32 {
        let m = mask(size);
        let (a, b) = (a & m, b & m);
        let r = a.wrapping_sub(b).wrapping_sub(borrow as u32) & m;
        self.cpu.cf = (a as u64) < b as u64 + borrow as u64;
        self.cpu.of = ((a ^ b) & (a ^ r) & sign_bit(size)) != 0;
        self.set_szp(r, size);
        r
    }

    fn logic(&mut self, r: u32, size: u32) -> u32 {
        self.cpu.cf = false;
        self.cpu.of = false;
        self.set_szp(r, size);
        r & mask(size)
    }

    fn cond(&self, cc: ConditionCode) -> bool {
        let c = &self.cpu;
        match cc {
            ConditionCode::o => c.of,
            ConditionCode::no => !c.of,
            ConditionCode::b => c.cf,
            ConditionCode::ae => !c.cf,
            ConditionCode::e => c.zf,
            ConditionCode::ne => !c.zf,
            ConditionCode::be => c.cf || c.zf,
            ConditionCode::a => !c.cf && !c.zf,
            ConditionCode::s => c.sf,
            ConditionCode::ns => !c.sf,
            ConditionCode::p => c.pf(),
            ConditionCode::np => !c.pf(),
            ConditionCode::l => c.sf != c.of,
            ConditionCode::ge => c.sf == c.of,
            ConditionCode::le => c.zf || c.sf != c.of,
            ConditionCode::g => !c.zf && c.sf == c.of,
            ConditionCode::None => true,
        }
    }

    // ---- execution ------------------------------------------------------

    fn exec(&mut self, ins: &Instruction, host: &mut dyn Host) -> Result<(), Stop> {
        let eip = ins.ip32();
        let fault = |fault| Stop::Fault { fault, eip };
        use Mnemonic as M;
        match ins.mnemonic() {
            M::Nop | M::Wait | M::Fninit | M::Fnclex => {}
            M::Mov => {
                let v = self.read_op(ins, 1)?;
                self.write_op(ins, 0, v)?;
            }
            M::Movzx => {
                let v = self.read_op(ins, 1)?;
                self.write_op(ins, 0, v)?;
            }
            M::Movsx => {
                let size = self.op_size(ins, 1);
                let v = sext(self.read_op(ins, 1)?, size);
                self.write_op(ins, 0, v)?;
            }
            M::Lea => {
                let a = self.ea(ins);
                self.write_op(ins, 0, a)?;
            }
            M::Xchg => {
                let a = self.read_op(ins, 0)?;
                let b = self.read_op(ins, 1)?;
                self.write_op(ins, 0, b)?;
                self.write_op(ins, 1, a)?;
            }
            M::Push => {
                let size = self.op_size(ins, 0);
                let v = sext(self.read_op(ins, 0)?, size);
                self.push(v).map_err(fault)?;
            }
            M::Pop => {
                let v = self.pop().map_err(fault)?;
                self.write_op(ins, 0, v)?;
            }
            M::Pushad => {
                let esp = self.cpu.r[ESP];
                for i in 0..8 {
                    let v = if i == ESP { esp } else { self.cpu.r[i] };
                    self.push(v).map_err(fault)?;
                }
            }
            M::Popad => {
                for i in (0..8).rev() {
                    let v = self.pop().map_err(fault)?;
                    if i != ESP {
                        self.cpu.r[i] = v;
                    }
                }
            }
            M::Pushfd => {
                let c = &self.cpu;
                let f = c.cf as u32 | (c.pf() as u32) << 2 | (c.zf as u32) << 6 | (c.sf as u32) << 7
                    | (c.df as u32) << 10 | (c.of as u32) << 11 | 2;
                self.push(f).map_err(fault)?;
            }
            M::Popfd => {
                let f = self.pop().map_err(fault)?;
                let c = &mut self.cpu;
                c.cf = f & 1 != 0;
                c.set_pf(f & 4 != 0);
                c.zf = f & 0x40 != 0;
                c.sf = f & 0x80 != 0;
                c.df = f & 0x400 != 0;
                c.of = f & 0x800 != 0;
            }
            M::Add | M::Adc | M::Sub | M::Sbb | M::Cmp => {
                let size = self.op_size(ins, 0);
                let a = self.read_op(ins, 0)?;
                let b = self.read_op(ins, 1)?;
                let r = match ins.mnemonic() {
                    M::Add => self.add(a, b, false, size),
                    M::Adc => {
                        let c = self.cpu.cf;
                        self.add(a, b, c, size)
                    }
                    M::Sbb => {
                        let c = self.cpu.cf;
                        self.sub(a, b, c, size)
                    }
                    _ => self.sub(a, b, false, size),
                };
                if ins.mnemonic() != M::Cmp {
                    self.write_op(ins, 0, r)?;
                }
            }
            M::And | M::Or | M::Xor | M::Test => {
                let size = self.op_size(ins, 0);
                let a = self.read_op(ins, 0)?;
                let b = self.read_op(ins, 1)?;
                let r = match ins.mnemonic() {
                    M::Or => a | b,
                    M::Xor => a ^ b,
                    _ => a & b,
                };
                let r = self.logic(r, size);
                if ins.mnemonic() != M::Test {
                    self.write_op(ins, 0, r)?;
                }
            }
            M::Inc | M::Dec => {
                let size = self.op_size(ins, 0);
                let a = self.read_op(ins, 0)?;
                let cf = self.cpu.cf;
                let r = if ins.mnemonic() == M::Inc {
                    self.add(a, 1, false, size)
                } else {
                    self.sub(a, 1, false, size)
                };
                self.cpu.cf = cf;
                self.write_op(ins, 0, r)?;
            }
            M::Neg => {
                let size = self.op_size(ins, 0);
                let a = self.read_op(ins, 0)?;
                let r = self.sub(0, a, false, size);
                self.cpu.cf = a & mask(size) != 0;
                self.write_op(ins, 0, r)?;
            }
            M::Not => {
                let a = self.read_op(ins, 0)?;
                self.write_op(ins, 0, !a)?;
            }
            M::Shl | M::Sal | M::Shr | M::Sar | M::Rol | M::Ror => {
                let size = self.op_size(ins, 0);
                let bits = size * 8;
                let a = self.read_op(ins, 0)? & mask(size);
                let n = if ins.op_count() > 1 { self.read_op(ins, 1)? & 31 } else { 1 };
                if n != 0 {
                    let r = match ins.mnemonic() {
                        M::Shl | M::Sal => {
                            let r = ((a as u64) << n) as u32;
                            self.cpu.cf = n <= bits && (a >> (bits - n)) & 1 != 0;
                            self.set_szp(r, size);
                            self.cpu.of = ((r & sign_bit(size)) != 0) != self.cpu.cf;
                            r
                        }
                        M::Shr => {
                            let r = ((a as u64) >> n) as u32;
                            self.cpu.cf = (a >> (n - 1)) & 1 != 0;
                            self.cpu.of = a & sign_bit(size) != 0;
                            self.set_szp(r, size);
                            r
                        }
                        M::Sar => {
                            let s = sext(a, size) as i32;
                            let r = (s >> n.min(31)) as u32;
                            self.cpu.cf = (s >> (n - 1).min(31)) & 1 != 0;
                            self.cpu.of = false;
                            self.set_szp(r, size);
                            r
                        }
                        M::Rol => {
                            let n = n % bits;
                            let r = if n == 0 { a } else { (a << n | a >> (bits - n)) & mask(size) };
                            self.cpu.cf = r & 1 != 0;
                            r
                        }
                        _ => {
                            let n = n % bits;
                            let r = if n == 0 { a } else { (a >> n | a << (bits - n)) & mask(size) };
                            self.cpu.cf = r & sign_bit(size) != 0;
                            r
                        }
                    };
                    self.write_op(ins, 0, r)?;
                }
            }
            M::Shld | M::Shrd => {
                let a = self.read_op(ins, 0)?;
                let b = self.read_op(ins, 1)?;
                let n = self.read_op(ins, 2)? & 31;
                if n != 0 {
                    let r = if ins.mnemonic() == M::Shld {
                        self.cpu.cf = (a >> (32 - n)) & 1 != 0;
                        a << n | b >> (32 - n)
                    } else {
                        self.cpu.cf = (a >> (n - 1)) & 1 != 0;
                        a >> n | b << (32 - n)
                    };
                    self.set_szp(r, 4);
                    self.write_op(ins, 0, r)?;
                }
            }
            M::Imul if ins.op_count() >= 2 => {
                let size = self.op_size(ins, 0);
                let (a, b) = if ins.op_count() == 3 {
                    (self.read_op(ins, 1)?, self.read_op(ins, 2)?)
                } else {
                    (self.read_op(ins, 0)?, self.read_op(ins, 1)?)
                };
                let full = sext(a, size) as i32 as i64 * sext(b, size) as i32 as i64;
                let r = full as u32 & mask(size);
                let overflow = sext(r, size) as i32 as i64 != full;
                self.cpu.cf = overflow;
                self.cpu.of = overflow;
                self.write_op(ins, 0, r)?;
            }
            M::Imul | M::Mul => {
                let size = self.op_size(ins, 0);
                let b = self.read_op(ins, 0)?;
                let a = self.reg_sized(EAX, size);
                let full: u64 = if ins.mnemonic() == M::Imul {
                    (sext(a, size) as i32 as i64 * sext(b, size) as i32 as i64) as u64
                } else {
                    a as u64 * b as u64
                };
                let lo = full as u32 & mask(size);
                let hi = (full >> (size * 8)) as u32 & mask(size);
                match size {
                    1 => self.set_reg(Register::AX, (hi << 8) | lo),
                    2 => {
                        self.set_reg(Register::AX, lo);
                        self.set_reg(Register::DX, hi);
                    }
                    _ => {
                        self.cpu.r[EAX] = lo;
                        self.cpu.r[EDX] = hi;
                    }
                }
                let overflow = if ins.mnemonic() == M::Imul {
                    sext(lo, size) as i32 as i64 != full as i64
                } else {
                    hi != 0
                };
                self.cpu.cf = overflow;
                self.cpu.of = overflow;
            }
            M::Div | M::Idiv => {
                let size = self.op_size(ins, 0);
                let d = self.read_op(ins, 0)?;
                if d & mask(size) == 0 {
                    return Err(Stop::DivideError { eip });
                }
                let (num_lo, num_hi) = match size {
                    1 => (self.reg(Register::AX), 0),
                    2 => (self.reg(Register::AX) | self.reg(Register::DX) << 16, 0),
                    _ => (self.cpu.r[EAX], self.cpu.r[EDX]),
                };
                let (q, r) = if ins.mnemonic() == M::Div {
                    let n = (num_hi as u64) << 32 | num_lo as u64;
                    let n = if size < 4 { n & ((1u64 << (size * 16)) - 1) } else { n };
                    let d = (d & mask(size)) as u64;
                    let q = n / d;
                    if q > mask(size) as u64 {
                        return Err(Stop::DivideError { eip });
                    }
                    (q as u32, (n % d) as u32)
                } else {
                    let n: i64 = match size {
                        1 => num_lo as u16 as i16 as i64,
                        2 => num_lo as i32 as i64,
                        _ => ((num_hi as u64) << 32 | num_lo as u64) as i64,
                    };
                    let d = sext(d, size) as i32 as i64;
                    let q = n / d;
                    let limit = (sign_bit(size) as i64) - 1;
                    if q > limit || q < -limit - 1 {
                        return Err(Stop::DivideError { eip });
                    }
                    (q as u32, (n % d) as u32)
                };
                match size {
                    1 => self.set_reg(Register::AX, (r & 0xff) << 8 | (q & 0xff)),
                    2 => {
                        self.set_reg(Register::AX, q);
                        self.set_reg(Register::DX, r);
                    }
                    _ => {
                        self.cpu.r[EAX] = q;
                        self.cpu.r[EDX] = r;
                    }
                }
            }
            M::Cdq => self.cpu.r[EDX] = if (self.cpu.r[EAX] as i32) < 0 { !0 } else { 0 },
            M::Cwde => self.cpu.r[EAX] = sext(self.cpu.r[EAX], 2),
            M::Cbw => {
                let v = sext(self.cpu.r[EAX], 1);
                self.set_reg(Register::AX, v);
            }
            M::Cwd => {
                let v = if self.reg(Register::AX) & 0x8000 != 0 { 0xffff } else { 0 };
                self.set_reg(Register::DX, v);
            }
            M::Jmp => {
                self.cpu.eip = self.read_op(ins, 0)?;
            }
            M::Call => {
                let target = self.read_op(ins, 0)?;
                if let Some(log) = &mut self.call_log {
                    log.push((eip, target));
                }
                let ret = ins.next_ip32();
                self.push(ret).map_err(fault)?;
                self.cpu.eip = target;
            }
            M::Ret => {
                let ret = self.pop().map_err(fault)?;
                if ins.op_count() > 0 {
                    let n = self.read_op(ins, 0)?;
                    self.cpu.r[ESP] = self.cpu.r[ESP].wrapping_add(n);
                }
                self.cpu.eip = ret;
            }
            M::Leave => {
                self.cpu.r[ESP] = self.cpu.r[EBP];
                self.cpu.r[EBP] = self.pop().map_err(fault)?;
            }
            M::Jecxz => {
                if self.cpu.r[ECX] == 0 {
                    self.cpu.eip = self.read_op(ins, 0)?;
                }
            }
            M::Loop => {
                self.cpu.r[ECX] = self.cpu.r[ECX].wrapping_sub(1);
                if self.cpu.r[ECX] != 0 {
                    self.cpu.eip = self.read_op(ins, 0)?;
                }
            }
            M::Cld => self.cpu.df = false,
            M::Std => self.cpu.df = true,
            M::Clc => self.cpu.cf = false,
            M::Stc => self.cpu.cf = true,
            M::Cmc => self.cpu.cf = !self.cpu.cf,
            M::Sahf => {
                let ah = self.reg(Register::AH);
                self.cpu.cf = ah & 1 != 0;
                self.cpu.set_pf(ah & 4 != 0);
                self.cpu.zf = ah & 0x40 != 0;
                self.cpu.sf = ah & 0x80 != 0;
            }
            M::Lahf => {
                let c = &self.cpu;
                let ah = c.cf as u32 | 2 | (c.pf() as u32) << 2 | (c.zf as u32) << 6 | (c.sf as u32) << 7;
                self.set_reg(Register::AH, ah);
            }
            M::Bswap => {
                let v = self.read_op(ins, 0)?;
                self.write_op(ins, 0, v.swap_bytes())?;
            }
            M::Bt => {
                let a = self.read_op(ins, 0)?;
                let n = self.read_op(ins, 1)? & 31;
                self.cpu.cf = (a >> n) & 1 != 0;
            }
            M::Int3 => return Err(Stop::Unsupported { what: "int3".into(), eip }),
            M::Movsb | M::Movsw | M::Movsd | M::Stosb | M::Stosw | M::Stosd | M::Lodsb
            | M::Lodsw | M::Lodsd | M::Cmpsb | M::Cmpsw | M::Cmpsd | M::Scasb | M::Scasw
            | M::Scasd
                if !(0..ins.op_count()).any(|i| {
                    ins.op_kind(i) == OpKind::Register && ins.op_register(i).is_xmm()
                }) =>
            {
                self.string_op(ins)?;
            }
            m if ins.condition_code() != ConditionCode::None && is_jcc(m) => {
                if self.cond(ins.condition_code()) {
                    self.cpu.eip = ins.near_branch32();
                }
            }
            m if is_setcc(m) => {
                let v = self.cond(ins.condition_code()) as u32;
                self.write_op(ins, 0, v)?;
            }
            m if is_cmovcc(m) => {
                if self.cond(ins.condition_code()) {
                    let v = self.read_op(ins, 1)?;
                    self.write_op(ins, 0, v)?;
                }
            }
            m if is_fpu(m) => self.fpu(ins)?,
            _ => {
                let _ = host;
                let mut s = String::new();
                IntelFormatter::new().format(ins, &mut s);
                return Err(Stop::Unsupported { what: s, eip });
            }
        }
        Ok(())
    }

    fn reg_sized(&self, i: usize, size: u32) -> u32 {
        self.cpu.r[i] & mask(size)
    }

    fn string_op(&mut self, ins: &Instruction) -> Result<(), Stop> {
        use Mnemonic as M;
        let eip = ins.ip32();
        let fault = |fault| Stop::Fault { fault, eip };
        let size: u32 = match ins.mnemonic() {
            M::Movsb | M::Stosb | M::Lodsb | M::Cmpsb | M::Scasb => 1,
            M::Movsw | M::Stosw | M::Lodsw | M::Cmpsw | M::Scasw => 2,
            _ => 4,
        };
        let step = if self.cpu.df { size.wrapping_neg() } else { size };
        let rep = ins.has_rep_prefix() || ins.has_repe_prefix() || ins.has_repne_prefix();
        let compares = matches!(ins.mnemonic(), M::Cmpsb | M::Cmpsw | M::Cmpsd | M::Scasb | M::Scasw | M::Scasd);
        loop {
            if rep && self.cpu.r[ECX] == 0 {
                break;
            }
            let (si, di) = (self.cpu.r[ESI], self.cpu.r[EDI]);
            match ins.mnemonic() {
                M::Movsb | M::Movsw | M::Movsd => {
                    // Fast path for long forward copies.
                    if rep && size == 4 && !self.cpu.df {
                        let n = self.cpu.r[ECX];
                        if di > si && di < si.wrapping_add(n * 4) {
                            // Overlapping forward copy: element by element semantics.
                            for k in 0..n {
                                let v = self.mem.read32(si + 4 * k).map_err(fault)?;
                                self.mem.write32(di + 4 * k, v).map_err(fault)?;
                            }
                        } else {
                            self.mem.copy(si, di, n * 4).map_err(fault)?;
                        }
                        self.cpu.r[ESI] = si.wrapping_add(n * 4);
                        self.cpu.r[EDI] = di.wrapping_add(n * 4);
                        self.cpu.r[ECX] = 0;
                        break;
                    }
                    let v = self.mem.read(si, size).map_err(fault)?;
                    self.mem.write(di, size, v).map_err(fault)?;
                    self.cpu.r[ESI] = si.wrapping_add(step);
                    self.cpu.r[EDI] = di.wrapping_add(step);
                }
                M::Stosb | M::Stosw | M::Stosd => {
                    if rep && size == 4 && !self.cpu.df {
                        let n = self.cpu.r[ECX];
                        let v = self.cpu.r[EAX].to_le_bytes();
                        let s = self.mem.slice_mut(di, n * 4).map_err(fault)?;
                        for c in s.as_chunks_mut::<4>().0 {
                            *c = v;
                        }
                        self.cpu.r[EDI] = di.wrapping_add(n * 4);
                        self.cpu.r[ECX] = 0;
                        break;
                    }
                    let v = self.reg_sized(EAX, size);
                    self.mem.write(di, size, v).map_err(fault)?;
                    self.cpu.r[EDI] = di.wrapping_add(step);
                }
                M::Lodsb | M::Lodsw | M::Lodsd => {
                    let v = self.mem.read(si, size).map_err(fault)?;
                    let r = match size {
                        1 => Register::AL,
                        2 => Register::AX,
                        _ => Register::EAX,
                    };
                    self.set_reg(r, v);
                    self.cpu.r[ESI] = si.wrapping_add(step);
                }
                M::Cmpsb | M::Cmpsw | M::Cmpsd => {
                    let a = self.mem.read(si, size).map_err(fault)?;
                    let b = self.mem.read(di, size).map_err(fault)?;
                    self.sub(a, b, false, size);
                    self.cpu.r[ESI] = si.wrapping_add(step);
                    self.cpu.r[EDI] = di.wrapping_add(step);
                }
                _ => {
                    let a = self.reg_sized(EAX, size);
                    let b = self.mem.read(di, size).map_err(fault)?;
                    self.sub(a, b, false, size);
                    self.cpu.r[EDI] = di.wrapping_add(step);
                }
            }
            if !rep {
                break;
            }
            self.cpu.r[ECX] = self.cpu.r[ECX].wrapping_sub(1);
            if compares {
                if ins.has_repe_prefix() && !self.cpu.zf {
                    break;
                }
                if ins.has_repne_prefix() && self.cpu.zf {
                    break;
                }
            }
        }
        Ok(())
    }

    // ---- x87 ------------------------------------------------------------

    fn fpu_mem(&self, ins: &Instruction) -> Result<f64, Stop> {
        let a = self.ea(ins);
        let eip = ins.ip32();
        let fault = |fault| Stop::Fault { fault, eip };
        Ok(match ins.memory_size() {
            MemorySize::Float32 => self.mem.read_f32(a).map_err(fault)? as f64,
            MemorySize::Float64 => self.mem.read_f64(a).map_err(fault)?,
            MemorySize::Int16 => self.mem.read16(a).map_err(fault)? as i16 as f64,
            MemorySize::Int32 => self.mem.read32(a).map_err(fault)? as i32 as f64,
            MemorySize::Int64 => {
                let b = self.mem.slice(a, 8).map_err(fault)?;
                i64::from_le_bytes(b.try_into().unwrap()) as f64
            }
            s => return Err(Stop::Unsupported { what: format!("fpu operand {s:?}"), eip }),
        })
    }

    fn fpu_store(&mut self, ins: &Instruction, v: f64) -> Result<(), Stop> {
        let a = self.ea(ins);
        let eip = ins.ip32();
        let fault = |fault| Stop::Fault { fault, eip };
        let int = |v: f64| self.cpu.fpu.round(v);
        match ins.memory_size() {
            MemorySize::Float32 => self.mem.write32(a, (v as f32).to_bits()).map_err(fault),
            MemorySize::Float64 => self.mem.write_f64(a, v).map_err(fault),
            MemorySize::Int16 => self.mem.write16(a, int(v) as i64 as i16 as u16).map_err(fault),
            MemorySize::Int32 => {
                let r = int(v);
                let r = if r.is_finite() && r >= i32::MIN as f64 && r <= i32::MAX as f64 {
                    r as i32
                } else {
                    i32::MIN
                };
                self.mem.write32(a, r as u32).map_err(fault)
            }
            MemorySize::Int64 => {
                let r = int(v);
                // Out of range or NaN: the x87 stores the integer indefinite.
                let r = if (I64_LOW..-I64_LOW).contains(&r) {
                    r as i64
                } else {
                    i64::MIN
                };
                self.mem.slice_mut(a, 8).map_err(fault)?.copy_from_slice(&r.to_le_bytes());
                Ok(())
            }
            s => Err(Stop::Unsupported { what: format!("fpu store {s:?}"), eip }),
        }
    }

    fn st_index(r: Register) -> usize {
        (r as u32 - Register::ST0 as u32) as usize
    }

    /// The two operands of a binary FPU instruction: (destination index, a, b)
    /// where the result `a op b` goes to st(destination).
    fn fpu_binary(&self, ins: &Instruction) -> Result<(usize, f64, f64), Stop> {
        if ins.op_count() == 1 && ins.op_kind(0) == OpKind::Memory {
            return Ok((0, self.cpu.fpu.get(0), self.fpu_mem(ins)?));
        }
        if ins.op_count() == 2 {
            let d = Self::st_index(ins.op_register(0));
            let s = Self::st_index(ins.op_register(1));
            return Ok((d, self.cpu.fpu.get(d), self.cpu.fpu.get(s)));
        }
        // No operands: st(1) op st(0), pop.
        Ok((1, self.cpu.fpu.get(1), self.cpu.fpu.get(0)))
    }

    fn fpu(&mut self, ins: &Instruction) -> Result<(), Stop> {
        use Mnemonic as M;
        let eip = ins.ip32();
        let m = ins.mnemonic();
        match m {
            M::Fld | M::Fild => {
                let v = if ins.op_kind(0) == OpKind::Memory {
                    self.fpu_mem(ins)?
                } else {
                    self.cpu.fpu.get(Self::st_index(ins.op_register(0)))
                };
                self.cpu.fpu.push(v);
            }
            M::Fld1 => self.cpu.fpu.push(1.0),
            M::Fldz => self.cpu.fpu.push(0.0),
            M::Fldpi => self.cpu.fpu.push(std::f64::consts::PI),
            M::Fst | M::Fstp | M::Fist | M::Fistp => {
                let v = self.cpu.fpu.get(0);
                if ins.op_kind(0) == OpKind::Memory {
                    self.fpu_store(ins, v)?;
                } else {
                    let i = Self::st_index(ins.op_register(0));
                    self.cpu.fpu.set(i, v);
                }
                if matches!(m, M::Fstp | M::Fistp) {
                    self.cpu.fpu.pop();
                }
            }
            M::Fadd | M::Faddp | M::Fiadd | M::Fsub | M::Fsubp | M::Fisub | M::Fsubr
            | M::Fsubrp | M::Fisubr | M::Fmul | M::Fmulp | M::Fimul | M::Fdiv | M::Fdivp
            | M::Fidiv | M::Fdivr | M::Fdivrp | M::Fidivr => {
                let (d, a, b) = self.fpu_binary(ins)?;
                let r = match m {
                    M::Fadd | M::Faddp | M::Fiadd => a + b,
                    M::Fsub | M::Fsubp | M::Fisub => a - b,
                    M::Fsubr | M::Fsubrp | M::Fisubr => b - a,
                    M::Fmul | M::Fmulp | M::Fimul => a * b,
                    M::Fdiv | M::Fdivp | M::Fidiv => a / b,
                    _ => b / a,
                };
                self.cpu.fpu.set(d, r);
                if matches!(m, M::Faddp | M::Fsubp | M::Fsubrp | M::Fmulp | M::Fdivp | M::Fdivrp) {
                    self.cpu.fpu.pop();
                }
            }
            M::Fcom | M::Fcomp | M::Fucom | M::Fucomp | M::Ficom | M::Ficomp => {
                let b = if ins.op_count() == 0 {
                    self.cpu.fpu.get(1)
                } else if ins.op_kind(ins.op_count() - 1) == OpKind::Memory {
                    self.fpu_mem(ins)?
                } else {
                    self.cpu.fpu.get(Self::st_index(ins.op_register(ins.op_count() - 1)))
                };
                let a = self.cpu.fpu.get(0);
                self.cpu.fpu.compare(a, b);
                if matches!(m, M::Fcomp | M::Fucomp | M::Ficomp) {
                    self.cpu.fpu.pop();
                }
            }
            M::Fcompp | M::Fucompp => {
                let (a, b) = (self.cpu.fpu.get(0), self.cpu.fpu.get(1));
                self.cpu.fpu.compare(a, b);
                self.cpu.fpu.pop();
                self.cpu.fpu.pop();
            }
            M::Ftst => {
                let a = self.cpu.fpu.get(0);
                self.cpu.fpu.compare(a, 0.0);
            }
            M::Fnstsw => {
                let sw = self.cpu.fpu.status() as u32;
                self.write_op(ins, 0, sw)?;
            }
            M::Fnstcw => {
                let cw = self.cpu.fpu.control as u32;
                self.write_op(ins, 0, cw)?;
            }
            M::Fldcw => {
                self.cpu.fpu.control = self.read_op(ins, 0)? as u16;
            }
            M::Fxch => {
                let i = if ins.op_count() == 0 { 1 } else { Self::st_index(ins.op_register(ins.op_count() - 1)) };
                let (a, b) = (self.cpu.fpu.get(0), self.cpu.fpu.get(i));
                self.cpu.fpu.set(0, b);
                self.cpu.fpu.set(i, a);
            }
            M::Fchs => {
                let v = self.cpu.fpu.get(0);
                self.cpu.fpu.set(0, -v);
            }
            M::Fabs => {
                let v = self.cpu.fpu.get(0);
                self.cpu.fpu.set(0, v.abs());
            }
            M::Fsqrt => {
                let v = self.cpu.fpu.get(0);
                self.cpu.fpu.set(0, v.sqrt());
            }
            M::Fsin => {
                let v = self.cpu.fpu.get(0);
                self.cpu.fpu.set(0, v.sin());
            }
            M::Fcos => {
                let v = self.cpu.fpu.get(0);
                self.cpu.fpu.set(0, v.cos());
            }
            M::Frndint => {
                let v = self.cpu.fpu.get(0);
                let r = self.cpu.fpu.round(v);
                self.cpu.fpu.set(0, r);
            }
            M::Fpatan => {
                let (x, y) = (self.cpu.fpu.get(0), self.cpu.fpu.get(1));
                self.cpu.fpu.set(1, y.atan2(x));
                self.cpu.fpu.pop();
            }
            M::Ffree | M::Fincstp | M::Fdecstp => {
                match m {
                    M::Fincstp => self.cpu.fpu.top = (self.cpu.fpu.top + 1) & 7,
                    M::Fdecstp => self.cpu.fpu.top = (self.cpu.fpu.top + 7) & 7,
                    _ => {}
                }
            }
            M::Fyl2x | M::Fyl2xp1 => {
                let (x, y) = (self.cpu.fpu.get(0), self.cpu.fpu.get(1));
                let x = if m == M::Fyl2xp1 { x + 1.0 } else { x };
                self.cpu.fpu.set(1, y * x.log2());
                self.cpu.fpu.pop();
            }
            M::F2xm1 => {
                let x = self.cpu.fpu.get(0);
                self.cpu.fpu.set(0, x.exp2() - 1.0);
            }
            M::Fscale => {
                let (x, s) = (self.cpu.fpu.get(0), self.cpu.fpu.get(1));
                self.cpu.fpu.set(0, x * s.trunc().exp2());
            }
            M::Fprem | M::Fprem1 => {
                let (x, y) = (self.cpu.fpu.get(0), self.cpu.fpu.get(1));
                let r = if m == M::Fprem { x % y } else { x - y * (x / y).round() };
                self.cpu.fpu.set(0, r);
                self.cpu.fpu.c2 = false;
            }
            M::Fptan => {
                let x = self.cpu.fpu.get(0);
                self.cpu.fpu.set(0, x.tan());
                self.cpu.fpu.push(1.0);
                self.cpu.fpu.c2 = false;
            }
            M::Fsincos => {
                let x = self.cpu.fpu.get(0);
                self.cpu.fpu.set(0, x.sin());
                self.cpu.fpu.push(x.cos());
                self.cpu.fpu.c2 = false;
            }
            M::Fxtract => {
                let x = self.cpu.fpu.get(0);
                let e = if x == 0.0 { f64::NEG_INFINITY } else { x.abs().log2().floor() };
                self.cpu.fpu.set(0, e);
                self.cpu.fpu.push(if x == 0.0 { x } else { x / e.exp2() });
            }
            M::Fldl2e => self.cpu.fpu.push(std::f64::consts::LOG2_E),
            M::Fldl2t => self.cpu.fpu.push(std::f64::consts::LOG2_10),
            M::Fldlg2 => self.cpu.fpu.push(std::f64::consts::LOG10_2),
            M::Fldln2 => self.cpu.fpu.push(std::f64::consts::LN_2),
            M::Fxam => {
                let x = self.cpu.fpu.get(0);
                let f = &mut self.cpu.fpu;
                f.c1 = x.is_sign_negative();
                (f.c3, f.c2, f.c0) = if x.is_nan() {
                    (false, false, true)
                } else if x.is_infinite() {
                    (false, true, true)
                } else if x == 0.0 {
                    (true, false, false)
                } else if x.is_subnormal() {
                    (true, true, false)
                } else {
                    (false, true, false)
                };
            }
            _ => {
                let mut s = String::new();
                IntelFormatter::new().format(ins, &mut s);
                return Err(Stop::Unsupported { what: s, eip });
            }
        }
        Ok(())
    }
}


// ---- fast path for pre-decoded instructions -------------------------------

/// Why a pre-decoded instruction could not complete.
#[derive(Debug, Clone, Copy)]
enum FastErr {
    Fault(Fault),
    Divide,
}

impl From<Fault> for FastErr {
    #[inline(always)]
    fn from(f: Fault) -> FastErr {
        FastErr::Fault(f)
    }
}

#[cold]
fn fault_stop(e: FastErr, eip: u32) -> Stop {
    match e {
        FastErr::Fault(fault) => Stop::Fault { fault, eip },
        FastErr::Divide => Stop::DivideError { eip },
    }
}

impl Machine {
    #[inline]
    fn uea(&self, base: u8, index: u8, scale: u8, disp: u32, fs: bool) -> u32 {
        let mut a = disp;
        if base != NO_REG {
            a = a.wrapping_add(self.cpu.r[base as usize]);
        }
        if index != NO_REG {
            a = a.wrapping_add(self.cpu.r[index as usize].wrapping_mul(scale as u32));
        }
        if fs {
            a = a.wrapping_add(TIB_BASE);
        }
        a
    }

    #[inline(always)]
    fn get(&self, o: &Opd) -> Result<u32, Fault> {
        Ok(match *o {
            Opd::R32(n) => self.cpu.r[n as usize],
            Opd::R16(n) => self.cpu.r[n as usize] & 0xffff,
            Opd::R8(n) => self.cpu.r[n as usize] & 0xff,
            Opd::R8H(n) => (self.cpu.r[n as usize] >> 8) & 0xff,
            Opd::Imm(v) => v,
            Opd::Mem { base, index, scale, disp, size, fs } => {
                let a = self.uea(base, index, scale, disp, fs);
                self.mem.read(a, (size as u32).min(4))?
            }
            Opd::None => 0,
        })
    }

    #[inline(always)]
    fn put(&mut self, o: &Opd, v: u32) -> Result<(), Fault> {
        match *o {
            Opd::R32(n) => self.cpu.r[n as usize] = v,
            Opd::R16(n) => {
                let r = &mut self.cpu.r[n as usize];
                *r = (*r & !0xffff) | (v & 0xffff);
            }
            Opd::R8(n) => {
                let r = &mut self.cpu.r[n as usize];
                *r = (*r & !0xff) | (v & 0xff);
            }
            Opd::R8H(n) => {
                let r = &mut self.cpu.r[n as usize];
                *r = (*r & !0xff00) | ((v & 0xff) << 8);
            }
            Opd::Mem { base, index, scale, disp, size, fs } => {
                let a = self.uea(base, index, scale, disp, fs);
                self.mem.write(a, size as u32, v)?;
            }
            // A write to an immediate can't be encoded; treat as a fault.
            _ => return Err(Fault { addr: 0, write: true }),
        }
        Ok(())
    }

    #[inline(always)]
    fn exec_fast(&mut self, u: &Uop) -> Result<(), FastErr> {
        let size = u.size as u32;
        match u.op {
            Op::Mov | Op::Movzx => {
                let v = self.get(&u.b)?;
                self.put(&u.a, v)?;
            }
            Op::Movsx => {
                let v = sext(self.get(&u.b)?, u.b.size());
                self.put(&u.a, v)?;
            }
            Op::Lea => {
                let Opd::Mem { base, index, scale, disp, fs, .. } = u.b else {
                    return Err(Fault { addr: 0, write: false }.into());
                };
                let a = self.uea(base, index, scale, disp, fs);
                self.put(&u.a, a)?;
            }
            Op::Add | Op::Adc | Op::Sub | Op::Sbb | Op::Cmp => {
                let a = self.get(&u.a)?;
                let b = self.get(&u.b)?;
                let c = self.cpu.cf;
                let r = match u.op {
                    Op::Add => self.add(a, b, false, size),
                    Op::Adc => self.add(a, b, c, size),
                    Op::Sbb => self.sub(a, b, c, size),
                    _ => self.sub(a, b, false, size),
                };
                if u.op != Op::Cmp {
                    self.put(&u.a, r)?;
                }
            }
            Op::And | Op::Or | Op::Xor | Op::Test => {
                let a = self.get(&u.a)?;
                let b = self.get(&u.b)?;
                let r = match u.op {
                    Op::Or => a | b,
                    Op::Xor => a ^ b,
                    _ => a & b,
                };
                let r = self.logic(r, size);
                if u.op != Op::Test {
                    self.put(&u.a, r)?;
                }
            }
            Op::Inc | Op::Dec => {
                let a = self.get(&u.a)?;
                let cf = self.cpu.cf;
                let r = if u.op == Op::Inc { self.add(a, 1, false, size) } else { self.sub(a, 1, false, size) };
                self.cpu.cf = cf;
                self.put(&u.a, r)?;
            }
            Op::Neg => {
                let a = self.get(&u.a)?;
                let r = self.sub(0, a, false, size);
                self.cpu.cf = a & mask(size) != 0;
                self.put(&u.a, r)?;
            }
            Op::Not => {
                let a = self.get(&u.a)?;
                self.put(&u.a, !a)?;
            }
            Op::Push => {
                let v = self.get(&u.a)?;
                self.push(v)?;
            }
            Op::Pop => {
                let v = self.pop()?;
                self.put(&u.a, v)?;
            }
            Op::Jmp => self.cpu.eip = self.get(&u.a)?,
            Op::Jcc => {
                if self.cond(u.cc) {
                    self.cpu.eip = self.get(&u.a)?;
                }
            }
            Op::Call => {
                let target = self.get(&u.a)?;
                if let Some(log) = &mut self.call_log {
                    log.push((u.next, target));
                }
                self.push(u.next)?;
                self.cpu.eip = target;
            }
            Op::Ret => {
                let ret = self.pop()?;
                let n = self.get(&u.a)?;
                self.cpu.r[ESP] = self.cpu.r[ESP].wrapping_add(n);
                self.cpu.eip = ret;
            }
            Op::Shl | Op::Shr | Op::Sar => {
                let bits = size * 8;
                let a = self.get(&u.a)? & mask(size);
                let n = self.get(&u.b)? & 31;
                if n != 0 {
                    let r = match u.op {
                        Op::Shl => {
                            let r = ((a as u64) << n) as u32;
                            self.cpu.cf = n <= bits && (a >> (bits - n)) & 1 != 0;
                            self.set_szp(r, size);
                            self.cpu.of = ((r & sign_bit(size)) != 0) != self.cpu.cf;
                            r
                        }
                        Op::Shr => {
                            let r = ((a as u64) >> n) as u32;
                            self.cpu.cf = (a >> (n - 1)) & 1 != 0;
                            self.cpu.of = a & sign_bit(size) != 0;
                            self.set_szp(r, size);
                            r
                        }
                        _ => {
                            let sv = sext(a, size) as i32;
                            let r = (sv >> n.min(31)) as u32;
                            self.cpu.cf = (sv >> (n - 1).min(31)) & 1 != 0;
                            self.cpu.of = false;
                            self.set_szp(r, size);
                            r
                        }
                    };
                    self.put(&u.a, r)?;
                }
            }
            Op::Imul2 | Op::Imul3 => {
                let (a, b) = if u.op == Op::Imul3 {
                    (self.get(&u.b)?, self.get(&u.c)?)
                } else {
                    (self.get(&u.a)?, self.get(&u.b)?)
                };
                let full = sext(a, size) as i32 as i64 * sext(b, size) as i32 as i64;
                let r = full as u32 & mask(size);
                let overflow = sext(r, size) as i32 as i64 != full;
                self.cpu.cf = overflow;
                self.cpu.of = overflow;
                self.put(&u.a, r)?;
            }
            Op::Setcc => {
                let v = self.cond(u.cc) as u32;
                self.put(&u.a, v)?;
            }
            Op::Cdq => self.cpu.r[EDX] = if (self.cpu.r[EAX] as i32) < 0 { !0 } else { 0 },
            Op::Xchg => {
                let a = self.get(&u.a)?;
                let b = self.get(&u.b)?;
                self.put(&u.a, b)?;
                self.put(&u.b, a)?;
            }
            Op::Leave => {
                self.cpu.r[ESP] = self.cpu.r[EBP];
                self.cpu.r[EBP] = self.pop()?;
            }
            Op::Nop => {}
            Op::Div => {
                let d = self.get(&u.a)? as u64;
                let n = (self.cpu.r[EDX] as u64) << 32 | self.cpu.r[EAX] as u64;
                if d == 0 || n / d > 0xffff_ffff {
                    return Err(FastErr::Divide);
                }
                self.cpu.r[EAX] = (n / d) as u32;
                self.cpu.r[EDX] = (n % d) as u32;
            }
            Op::Idiv => {
                let d = self.get(&u.a)? as i32 as i64;
                let n = ((self.cpu.r[EDX] as u64) << 32 | self.cpu.r[EAX] as u64) as i64;
                if d == 0 {
                    return Err(FastErr::Divide);
                }
                let q = n.wrapping_div(d);
                if q > i32::MAX as i64 || q < i32::MIN as i64 {
                    return Err(FastErr::Divide);
                }
                self.cpu.r[EAX] = q as u32;
                self.cpu.r[EDX] = n.wrapping_rem(d) as u32;
            }
            Op::Mul | Op::Imul1 => {
                let b = self.get(&u.a)?;
                let a = self.cpu.r[EAX];
                let (lo, hi, overflow) = if u.op == Op::Mul {
                    let f = a as u64 * b as u64;
                    (f as u32, (f >> 32) as u32, f >> 32 != 0)
                } else {
                    let f = a as i32 as i64 * b as i32 as i64;
                    (f as u32, (f >> 32) as u32, f != f as i32 as i64)
                };
                self.cpu.r[EAX] = lo;
                self.cpu.r[EDX] = hi;
                self.cpu.cf = overflow;
                self.cpu.of = overflow;
            }
            Op::Slow => unreachable!(),
        }
        Ok(())
    }
}

fn is_jcc(m: Mnemonic) -> bool {
    use Mnemonic as M;
    matches!(
        m,
        M::Jo | M::Jno | M::Jb | M::Jae | M::Je | M::Jne | M::Jbe | M::Ja | M::Js | M::Jns
            | M::Jp | M::Jnp | M::Jl | M::Jge | M::Jle | M::Jg
    )
}

fn is_setcc(m: Mnemonic) -> bool {
    use Mnemonic as M;
    matches!(
        m,
        M::Seto | M::Setno | M::Setb | M::Setae | M::Sete | M::Setne | M::Setbe | M::Seta
            | M::Sets | M::Setns | M::Setp | M::Setnp | M::Setl | M::Setge | M::Setle | M::Setg
    )
}

fn is_cmovcc(m: Mnemonic) -> bool {
    use Mnemonic as M;
    matches!(
        m,
        M::Cmovo | M::Cmovno | M::Cmovb | M::Cmovae | M::Cmove | M::Cmovne | M::Cmovbe
            | M::Cmova | M::Cmovs | M::Cmovns | M::Cmovp | M::Cmovnp | M::Cmovl | M::Cmovge
            | M::Cmovle | M::Cmovg
    )
}

fn is_fpu(m: Mnemonic) -> bool {
    static FPU: std::sync::OnceLock<Vec<bool>> = std::sync::OnceLock::new();
    let table = FPU.get_or_init(|| {
        let mut t = vec![false; Mnemonic::values().map(|m| m as usize).max().unwrap_or(0) + 1];
        for m in Mnemonic::values() {
            t[m as usize] = format!("{m:?}").starts_with('F');
        }
        t
    });
    table[m as usize]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pe::{Pe, Section};

    struct NoHost;
    impl Host for NoHost {
        fn hook(&mut self, m: &mut Machine, addr: u32) -> Flow {
            // Test hook at 0x500000: stdcall f(a, b) = a * 10 + b.
            assert_eq!(addr, 0x0050_0000);
            let (a, b) = (m.arg(0).unwrap(), m.arg(1).unwrap());
            Flow::Return { eax: a * 10 + b, pop: 8 }
        }
    }

    /// Runs `code` (which must end in `ret`) and returns the machine.
    fn run(code: &[u8]) -> Machine {
        let pe = Pe {
            image_base: 0x40_0000,
            image_size: 0x20_0000,
            entry_point: 0x40_1000,
            sections: vec![Section {
                name: ".text".into(),
                virtual_address: 0x1000,
                virtual_size: code.len() as u32,
                raw: code.to_vec(),
            }],
            imports: vec![],
        };
        let mut m = Machine::new(&pe);
        m.hook(0x0050_0000);
        m.call(&mut NoHost, 0x40_1000, &[]).expect("runs");
        m
    }

    #[test]
    fn sub_sets_carry_and_sign() {
        // mov eax,5; sub eax,7; setb cl; sets dl; ret
        let m = run(&[0xb8, 5, 0, 0, 0, 0x2d, 7, 0, 0, 0, 0x0f, 0x92, 0xc1, 0x0f, 0x98, 0xc2, 0xc3]);
        assert_eq!(m.cpu.r[EAX] as i32, -2);
        assert_eq!(m.cpu.r[ECX] & 0xff, 1);
        assert_eq!(m.cpu.r[EDX] & 0xff, 1);
    }

    #[test]
    fn add_overflows() {
        // mov eax,0x7fffffff; add eax,1; seto cl; ret
        let m = run(&[0xb8, 0xff, 0xff, 0xff, 0x7f, 0x05, 1, 0, 0, 0, 0x0f, 0x90, 0xc1, 0xc3]);
        assert_eq!(m.cpu.r[EAX], 0x8000_0000);
        assert_eq!(m.cpu.r[ECX] & 0xff, 1);
    }

    #[test]
    fn inc_keeps_carry() {
        // stc; inc eax; setb cl; ret
        let m = run(&[0xf9, 0x40, 0x0f, 0x92, 0xc1, 0xc3]);
        assert_eq!(m.cpu.r[ECX] & 0xff, 1);
    }

    #[test]
    fn signed_and_unsigned_compares() {
        // mov eax,1; cmp eax,-1; setb cl; setl dl; ret
        let m = run(&[0xb8, 1, 0, 0, 0, 0x3d, 0xff, 0xff, 0xff, 0xff, 0x0f, 0x92, 0xc1, 0x0f, 0x9c, 0xc2, 0xc3]);
        assert_eq!(m.cpu.r[ECX] & 0xff, 1, "1 < 0xffffffff unsigned");
        assert_eq!(m.cpu.r[EDX] & 0xff, 0, "1 > -1 signed");
    }

    #[test]
    fn idiv_rounds_toward_zero() {
        // mov eax,-7; cdq; mov ecx,2; idiv ecx; ret
        let m = run(&[0xb8, 0xf9, 0xff, 0xff, 0xff, 0x99, 0xb9, 2, 0, 0, 0, 0xf7, 0xf9, 0xc3]);
        assert_eq!(m.cpu.r[EAX] as i32, -3);
        assert_eq!(m.cpu.r[EDX] as i32, -1);
    }

    #[test]
    fn sar_keeps_sign() {
        // mov eax,0x80000000; sar eax,4; ret
        let m = run(&[0xb8, 0, 0, 0, 0x80, 0xc1, 0xf8, 4, 0xc3]);
        assert_eq!(m.cpu.r[EAX], 0xf800_0000);
    }

    #[test]
    fn x87_integer_round_trip() {
        // push 3; fild dword [esp]; fmul st0,st0; fistp dword [esp]; pop eax; ret
        let m = run(&[0x6a, 3, 0xdb, 0x04, 0x24, 0xd8, 0xc8, 0xdb, 0x1c, 0x24, 0x58, 0xc3]);
        assert_eq!(m.cpu.r[EAX], 9);
    }

    #[test]
    fn hooks_return_and_pop_stdcall_arguments() {
        // push 2; push 4; mov eax,0x500000; call eax; ret   (f(4, 2) = 42)
        let m = run(&[0x6a, 2, 0x6a, 4, 0xb8, 0, 0, 0x50, 0, 0xff, 0xd0, 0xc3]);
        assert_eq!(m.cpu.r[EAX], 42);
    }
}
