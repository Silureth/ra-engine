//! Pre-decoded instructions ("micro-ops") for the common integer
//! instructions: operands resolved once at decode time into register
//! numbers, address parts and immediates. Everything else is marked
//! [`Op::Slow`] and runs through the general interpreter.

use iced_x86::{ConditionCode, Instruction, Mnemonic, OpKind, Register};

/// Register numbers 0..8 (EAX..EDI); 8 = none (for address parts).
pub const NO_REG: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opd {
    None,
    R32(u8),
    R16(u8),
    /// Low byte of a register (AL, CL, DL, BL).
    R8(u8),
    /// High byte (AH, CH, DH, BH) of register 0..3.
    R8H(u8),
    Imm(u32),
    Mem { base: u8, index: u8, scale: u8, disp: u32, size: u8, fs: bool },
}

impl Opd {
    pub fn size(&self) -> u32 {
        match *self {
            Opd::R32(_) => 4,
            Opd::R16(_) => 2,
            Opd::R8(_) | Opd::R8H(_) => 1,
            Opd::Mem { size, .. } => size as u32,
            _ => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Slow,
    Mov,
    Movzx,
    Movsx,
    Lea,
    Add,
    Adc,
    Sub,
    Sbb,
    Cmp,
    And,
    Or,
    Xor,
    Test,
    Inc,
    Dec,
    Neg,
    Not,
    Push,
    Pop,
    Jmp,
    Jcc,
    Call,
    Ret,
    Shl,
    Shr,
    Sar,
    Imul2,
    Imul3,
    Setcc,
    Cdq,
    Xchg,
    Leave,
    Nop,
    /// One-operand 32-bit forms (edx:eax).
    Div,
    Idiv,
    Mul,
    Imul1,
}

#[derive(Clone, Copy, Debug)]
pub struct Uop {
    pub op: Op,
    /// Operand size of the destination (bytes).
    pub size: u8,
    pub a: Opd,
    pub b: Opd,
    pub c: Opd,
    pub next: u32,
    pub cc: ConditionCode,
}

fn reg_index(r: Register) -> u8 {
    (r.full_register32() as u32 - Register::EAX as u32) as u8
}

fn operand(ins: &Instruction, i: u32) -> Option<Opd> {
    Some(match ins.op_kind(i) {
        OpKind::Register => {
            let r = ins.op_register(i);
            if !r.is_gpr() {
                return None;
            }
            let n = reg_index(r);
            if n >= 8 {
                return None;
            }
            match r.size() {
                4 => Opd::R32(n),
                2 => Opd::R16(n),
                1 if matches!(r, Register::AH | Register::CH | Register::DH | Register::BH) => Opd::R8H(n),
                1 => Opd::R8(n),
                _ => return None,
            }
        }
        OpKind::Memory => {
            let part = |r: Register| if r == Register::None { Some(NO_REG) } else if r.is_gpr32() { Some(reg_index(r)) } else { None };
            let seg = ins.memory_segment();
            if !matches!(seg, Register::None | Register::DS | Register::SS | Register::ES | Register::FS) {
                return None;
            }
            Opd::Mem {
                base: part(ins.memory_base())?,
                index: part(ins.memory_index())?,
                scale: ins.memory_index_scale() as u8,
                disp: ins.memory_displacement32(),
                size: ins.memory_size().size() as u8,
                fs: seg == Register::FS,
            }
        }
        OpKind::Immediate8 => Opd::Imm(ins.immediate8() as u32),
        OpKind::Immediate16 => Opd::Imm(ins.immediate16() as u32),
        OpKind::Immediate32 => Opd::Imm(ins.immediate32()),
        OpKind::Immediate8to16 => Opd::Imm(ins.immediate8to16() as u16 as u32),
        OpKind::Immediate8to32 => Opd::Imm(ins.immediate8to32() as u32),
        OpKind::NearBranch32 => Opd::Imm(ins.near_branch32()),
        _ => return None,
    })
}

fn is_jcc(m: Mnemonic) -> bool {
    use Mnemonic as M;
    matches!(
        m,
        M::Jo | M::Jno | M::Jb | M::Jae | M::Je | M::Jne | M::Jbe | M::Ja | M::Js | M::Jns | M::Jp | M::Jnp | M::Jl
            | M::Jge | M::Jle | M::Jg
    )
}

fn is_setcc(m: Mnemonic) -> bool {
    use Mnemonic as M;
    matches!(
        m,
        M::Seto | M::Setno | M::Setb | M::Setae | M::Sete | M::Setne | M::Setbe | M::Seta | M::Sets | M::Setns
            | M::Setp | M::Setnp | M::Setl | M::Setge | M::Setle | M::Setg
    )
}

/// Translates an instruction; uncommon ones become [`Op::Slow`].
pub fn build(ins: &Instruction) -> Uop {
    use Mnemonic as M;
    let slow = Uop { op: Op::Slow, size: 0, a: Opd::None, b: Opd::None, c: Opd::None, next: ins.next_ip32(), cc: ConditionCode::None };
    let n = ins.op_count();
    let mut ops = [Opd::None; 3];
    for i in 0..n.min(3) {
        match operand(ins, i) {
            Some(o) => ops[i as usize] = o,
            None => return slow,
        }
    }
    // Prefixes that change behaviour (rep on non-string ops, lock) are rare;
    // leave them to the general path.
    if ins.has_rep_prefix() || ins.has_repne_prefix() || ins.has_lock_prefix() {
        return slow;
    }
    let m = ins.mnemonic();
    let op = match m {
        M::Mov => Op::Mov,
        M::Movzx => Op::Movzx,
        M::Movsx => Op::Movsx,
        M::Lea => Op::Lea,
        M::Add => Op::Add,
        M::Adc => Op::Adc,
        M::Sub => Op::Sub,
        M::Sbb => Op::Sbb,
        M::Cmp => Op::Cmp,
        M::And => Op::And,
        M::Or => Op::Or,
        M::Xor => Op::Xor,
        M::Test => Op::Test,
        M::Inc => Op::Inc,
        M::Dec => Op::Dec,
        M::Neg => Op::Neg,
        M::Not => Op::Not,
        M::Push if ops[0].size() == 4 || matches!(ops[0], Opd::Imm(_)) => Op::Push,
        M::Pop if ops[0].size() == 4 => Op::Pop,
        M::Jmp => Op::Jmp,
        M::Call => Op::Call,
        M::Ret => Op::Ret,
        M::Shl | M::Sal => Op::Shl,
        M::Shr => Op::Shr,
        M::Sar => Op::Sar,
        M::Div if ops[0].size() == 4 => Op::Div,
        M::Idiv if ops[0].size() == 4 => Op::Idiv,
        M::Mul if ops[0].size() == 4 => Op::Mul,
        M::Imul if n == 1 && ops[0].size() == 4 => Op::Imul1,
        M::Imul if n == 2 => Op::Imul2,
        M::Imul if n == 3 => Op::Imul3,
        M::Cdq => Op::Cdq,
        M::Xchg => Op::Xchg,
        M::Leave => Op::Leave,
        M::Nop => Op::Nop,
        m if is_jcc(m) => Op::Jcc,
        m if is_setcc(m) => Op::Setcc,
        _ => return slow,
    };
    let mut u = Uop { op, size: ops[0].size() as u8, a: ops[0], b: ops[1], c: ops[2], next: ins.next_ip32(), cc: ins.condition_code() };
    if matches!(op, Op::Shl | Op::Shr | Op::Sar) && n == 1 {
        u.b = Opd::Imm(1);
    }
    if op == Op::Ret && n == 0 {
        u.a = Opd::Imm(0);
    }
    u
}
