//! Which group barriers a console wave of 64, run as two host waves of 32,
//! needs around its LDS accesses (VIper).
//!
//! The console runs a wave's lanes in step, so one LDS access is over in
//! every lane before the next begins. Two host waves keep that order if they
//! meet (a group barrier) between two accesses that can touch the same dword
//! with a result that depends on their order. `super::lds_left_out` already
//! leaves out a meeting before a read with no write since the last one. This
//! pass looks at the pairs of accesses themselves: a meeting stays only where
//! an access before it, since the last meeting kept on some way there, can
//! clash with one after it. Two accesses do not clash when
//!
//! - both only read;
//! - their dwords differ in every lane of the wave: the addresses are known
//!   modulo a stride (the fields of an array of records) or lie in ranges
//!   apart (arrays one behind the other);
//! - both write the same constant to every dword they write;
//! - both are the same atomic, which commutes and returns nothing.
//!
//! The larger idea is LarpCity's `lds_left_out`; the last two rules are those
//! of larpcity/larp #772 (GPL-3.0-or-later). The address rules are new here.
//!
//! As the lowering does, this takes LDS addresses as in bounds.

use std::collections::{HashMap, HashSet};

use super::{LdsLeft, LdsUse, Meetings, lds_use};
use crate::gfx10::{Fields, NULL, Operand, Valu};
use crate::ir::{Inst, Program, Reg, Value};
use crate::structure::{Bool, LaneExit, Structured};

const WRAP: u64 = 1 << 32;

/// What is known of a 32-bit value in every lane that holds it: it is `rest`
/// modulo `step` (`step` 0: it is `rest`), and lies in `min..=max`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Fact {
    step: u64,
    rest: u64,
    min: u64,
    max: u64,
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// The power of two in `step`, at most 2^32 (which 0, an exact value, has).
fn even(step: u64) -> u64 {
    if step == 0 { WRAP } else { (1 << step.trailing_zeros()).min(WRAP) }
}

impl Fact {
    const ANY: Fact = Fact { step: 1, rest: 0, min: 0, max: WRAP - 1 };

    fn exact(k: u32) -> Fact {
        Fact { step: 0, rest: k.into(), min: k.into(), max: k.into() }
    }

    fn range(min: u64, max: u64) -> Fact {
        Fact { step: 1, rest: 0, min, max }.tidy()
    }

    fn tidy(self) -> Fact {
        if self.min > self.max || self.max >= WRAP {
            return Fact { min: 0, max: WRAP - 1, ..self }.tidy();
        }
        if self.min == self.max {
            return Fact { step: 0, rest: self.min, ..self };
        }
        let rest = if self.step == 0 { self.rest } else { self.rest % self.step };
        // (no second value of a step past 2^32 fits in 32 bits)
        if self.step == 0 || self.step >= WRAP {
            return Fact { step: 0, rest, min: rest, max: rest };
        }
        Fact { rest, ..self }
    }

    fn known(self) -> Option<u32> {
        (self.step == 0).then_some(self.rest as u32)
    }

    fn join(self, o: Fact) -> Fact {
        let step = gcd(gcd(self.step, o.step), self.rest.abs_diff(o.rest));
        let rest = if step == 0 { self.rest } else { self.rest % step };
        Fact { step, rest, min: self.min.min(o.min), max: self.max.max(o.max) }
    }

    /// A result whose true value is `rest` modulo `step` in `min..=max`
    /// before it wraps at 2^32: wrapped, only the power of two in the step
    /// still holds.
    fn wrapped(step: u64, rest: u64, min: u64, max: u64) -> Fact {
        if max < WRAP {
            return Fact { step, rest, min, max }.tidy();
        }
        let step = even(step);
        if step == WRAP {
            return Fact::exact((rest % WRAP) as u32);
        }
        Fact { step, rest: rest % step, min: 0, max: WRAP - 1 }
    }

    fn add(self, o: Fact) -> Fact {
        // an addend that is a small negative number takes away
        for (a, k) in [(self, o), (o, self)] {
            if let Some(k) = k.known().filter(|&k| k >= 1 << 31) {
                let k = WRAP - u64::from(k);
                if a.min >= k {
                    return a.less(k);
                }
            }
        }
        Fact::wrapped(gcd(self.step, o.step), self.rest + o.rest, self.min + o.min, self.max + o.max)
    }

    /// `self - k`, where no lane goes below zero.
    fn less(self, k: u64) -> Fact {
        let rest = if self.step == 0 { self.rest - k } else { (self.rest + self.step - k % self.step) % self.step };
        Fact { step: self.step, rest, min: self.min - k, max: self.max - k }
    }

    fn sub(self, o: Fact) -> Fact {
        match o.known() {
            Some(k) if self.min >= u64::from(k) => self.less(k.into()),
            Some(k) => self.add(Fact::exact(k.wrapping_neg())),
            None => {
                let step = even(gcd(self.step, o.step));
                if step == WRAP {
                    return Fact::ANY;
                }
                Fact { step, rest: (self.rest % step + step - o.rest % step) % step, min: 0, max: WRAP - 1 }
            }
        }
    }

    fn mul(self, o: Fact) -> Fact {
        let (a, k) = match (self.known(), o.known()) {
            (_, Some(k)) => (self, u64::from(k)),
            (Some(k), _) => (o, u64::from(k)),
            _ => return Fact::wrapped(1, 0, self.min * o.min, self.max.saturating_mul(o.max)),
        };
        if k == 0 {
            return Fact::exact(0);
        }
        // (below 2^64: both factors are below 2^32, a step at most 2^32)
        Fact::wrapped(a.step.saturating_mul(k), a.rest * k, a.min * k, a.max * k)
    }

    fn shl(self, o: Fact) -> Fact {
        o.known().map_or(Fact::ANY, |k| self.mul(Fact::exact(1 << (k & 31))))
    }

    fn shr(self, o: Fact) -> Fact {
        let Some(k) = o.known().map(|k| k & 31) else { return Fact::range(0, self.max) };
        let by = 1u64 << k;
        if self.step.is_multiple_of(by) {
            Fact { step: self.step >> k, rest: self.rest >> k, min: self.min >> k, max: self.max >> k }.tidy()
        } else {
            Fact::range(self.min >> k, self.max >> k)
        }
    }

    fn and(self, o: Fact) -> Fact {
        if let (Some(a), Some(b)) = (self.known(), o.known()) {
            return Fact::exact(a & b);
        }
        let (a, mask) = match (self.known(), o.known()) {
            (_, Some(k)) => (self, u64::from(k)),
            (Some(k), _) => (o, u64::from(k)),
            _ => return Fact::range(0, self.max.min(o.max)),
        };
        // a mask of low bits that the value never goes past
        if (mask + 1).is_power_of_two() && a.max <= mask {
            return a;
        }
        // the low bits known in the value or cleared by the mask
        let sure = even(a.step).trailing_zeros();
        let mut bits = 0;
        while bits < 32 && (bits < sure || mask >> bits & 1 == 0) {
            bits += 1;
        }
        let step = 1u64 << bits;
        Fact { step, rest: a.rest & mask & (step - 1), min: 0, max: a.max.min(mask) }.tidy()
    }

    fn or(self, o: Fact) -> Fact {
        if let (Some(a), Some(b)) = (self.known(), o.known()) {
            return Fact::exact(a | b);
        }
        let step = even(self.step).min(even(o.step));
        let top = (self.max | o.max) + 1;
        let max = top.checked_next_power_of_two().map_or(WRAP - 1, |p| p - 1).min(WRAP - 1);
        Fact { step, rest: (self.rest | o.rest) & (step - 1), min: self.min.max(o.min), max }.tidy()
    }

    fn min_of(self, o: Fact) -> Fact {
        let j = self.join(o);
        Fact { min: self.min.min(o.min), max: self.max.min(o.max), ..j }.tidy()
    }

    fn max_of(self, o: Fact) -> Fact {
        let j = self.join(o);
        Fact { min: self.min.max(o.min), max: self.max.max(o.max), ..j }.tidy()
    }
}

/// The facts of a program's values. A VGPR written under a guard holds the
/// new value in the guard's lanes and the old one in the others: `all` is
/// true of both, `new` of the first.
#[derive(Default)]
struct Facts {
    all: HashMap<Value, Fact>,
    new: HashMap<Value, (usize, Bool, Fact)>,
}

impl Facts {
    /// Of `v` where the instruction at (`b`, `guard`) reads it.
    fn at(&self, v: Value, b: usize, guard: Option<Bool>) -> Option<Fact> {
        match (self.new.get(&v), guard) {
            (Some(&(block, g, fact)), Some(guard)) if block == b && g == guard => Some(fact),
            _ => self.all.get(&v).copied(),
        }
    }

    /// Of an instruction's operand; `None`: nothing has made it yet.
    fn operand(&self, op: &Operand, inst: &Inst, b: usize, guard: Option<Bool>) -> Option<Fact> {
        let of = |r: Reg| match inst.read(r) {
            Some(v) => self.at(v, b, guard),
            None => Some(Fact::ANY),
        };
        match *op {
            Operand::Const(c) => Some(crate::resource::inline(c).map_or(Fact::ANY, Fact::exact)),
            Operand::Literal(k) => Some(Fact::exact(k)),
            Operand::Scalar { code, .. } if code == NULL => Some(Fact::exact(0)),
            Operand::Scalar { code, dwords: 1 } => of(Reg::S(code)),
            Operand::Vector { reg, dwords: 1 } => of(Reg::V(reg)),
            _ => Some(Fact::ANY),
        }
    }

    /// What `inst` writes to its first destination dword.
    fn result(&self, inst: &Inst, b: usize, guard: Option<Bool>) -> Option<Fact> {
        let name = inst.name();
        let src: &[Operand] = match &inst.fields {
            Fields::Valu(v) if plain(v) => &v.src,
            Fields::Sop { src, imm: None, .. } => src,
            _ => return Some(Fact::ANY),
        };
        let mut facts = [Fact::ANY; 3];
        for (slot, op) in facts.iter_mut().zip(src) {
            *slot = self.operand(op, inst, b, guard)?;
        }
        let [x, y, z] = facts;
        let low24 = Fact::exact(0xFF_FFFF);
        Some(match name {
            "v_mov_b32" | "s_mov_b32" => x,
            // (with no lane in EXEC, lane 0's register)
            "v_readfirstlane_b32" => return src.first().map_or(Some(Fact::ANY), |op| self.operand(op, inst, b, None)),
            "v_add_nc_u32" | "v_add_co_u32" | "s_add_u32" | "s_add_i32" => x.add(y),
            "v_sub_nc_u32" | "v_sub_co_u32" | "s_sub_u32" | "s_sub_i32" => x.sub(y),
            "v_subrev_nc_u32" | "v_subrev_co_u32" => y.sub(x),
            "v_lshlrev_b32" => y.shl(x),
            "v_lshrrev_b32" => y.shr(x),
            "s_lshl_b32" => x.shl(y),
            "s_lshr_b32" => x.shr(y),
            "v_and_b32" | "s_and_b32" => x.and(y),
            "v_or_b32" | "s_or_b32" => x.or(y),
            "v_mul_lo_u32" | "s_mul_i32" => x.mul(y),
            "v_mul_u32_u24" => x.and(low24).mul(y.and(low24)),
            "v_mad_u32_u24" => x.and(low24).mul(y.and(low24)).add(z),
            "v_lshl_add_u32" => x.shl(y).add(z),
            "v_add_lshl_u32" => x.add(y).shl(z),
            "v_add3_u32" => x.add(y).add(z),
            "v_lshl_or_b32" => x.shl(y).or(z),
            "v_and_or_b32" => x.and(y).or(z),
            "v_or3_b32" => x.or(y).or(z),
            "v_min_u32" => x.min_of(y),
            "v_max_u32" => x.max_of(y),
            "v_bfe_u32" => match z.known().map(|w| w & 31) {
                Some(w) => x.shr(y).and(Fact::exact((1 << w) - 1)),
                None => Fact::range(0, x.max),
            },
            // the lanes below this one among some of 32, and the rest
            "v_mbcnt_lo_u32_b32" | "v_mbcnt_hi_u32_b32" => Fact::range(0, 32).add(y),
            _ => Fact::ANY,
        })
    }

    /// The facts of `p`, to a fixpoint. `None` if it does not settle.
    fn of(p: &Program, st: &Structured, threads: [u32; 3]) -> Option<Facts> {
        let mut facts = Facts::default();
        for &(reg, v) in &p.inputs {
            let fact = match reg {
                // a compute wave starts with its thread id in v0 to v2
                Reg::V(c @ 0..=2) => Fact::range(0, u64::from(threads[usize::from(c)].max(1) - 1)),
                _ => Fact::ANY,
            };
            facts.all.insert(v, fact);
        }
        let order = crate::ir::reverse_postorder(&p.blocks);
        for round in 0..64 {
            let mut changed = false;
            for &b in &order {
                for phi in &p.blocks[b].phis {
                    let args = phi.args.iter().filter_map(|a| facts.all.get(a).copied());
                    let Some(mut fact) = args.reduce(Fact::join) else { continue };
                    if let Some(&old) = facts.all.get(&phi.value) {
                        fact = fact.join(old);
                        // a number that grows around a loop: its range is let go
                        if round > 2 && fact != old {
                            fact = Fact { min: 0, max: WRAP - 1, ..fact };
                        }
                    }
                    changed |= facts.all.insert(phi.value, fact) != Some(fact);
                }
                for (i, inst) in p.blocks[b].insts.iter().enumerate() {
                    let guard = st.guards[b][i];
                    let first = match &inst.fields {
                        Fields::Valu(Valu { dst: Some(Operand::Vector { reg, dwords: 1 }), .. }) => Some(Reg::V(*reg)),
                        Fields::Valu(Valu { dst: Some(Operand::Scalar { code, dwords: 1 }), .. })
                        | Fields::Sop { dst: Some(Operand::Scalar { code, dwords: 1 }), .. } => Some(Reg::S(*code)),
                        _ => None,
                    };
                    for &(reg, v) in &inst.writes {
                        let fact = if Some(reg) == first { facts.result(inst, b, guard) } else { Some(Fact::ANY) };
                        let Some(new) = fact else { continue };
                        let mut all = new;
                        // (with `left` the lowering holds a write off in more
                        // lanes than its guard names)
                        if matches!(reg, Reg::V(_)) && (guard.is_some() || !st.left.is_empty()) {
                            if let Some(g) = guard {
                                changed |= facts.new.insert(v, (b, g, new)) != Some((b, g, new));
                            }
                            match inst.read(reg).map(|old| facts.all.get(&old)) {
                                Some(Some(&old)) => all = new.join(old),
                                // (a join around a loop not reached yet)
                                Some(None) => {}
                                None => all = Fact::ANY,
                            }
                        }
                        changed |= facts.all.insert(v, all) != Some(all);
                    }
                }
            }
            if !changed {
                return Some(facts);
            }
        }
        None
    }
}

/// An instruction on whole registers, without modifiers.
fn plain(v: &Valu) -> bool {
    v.dpp.is_none() && v.sdwa.is_none() && v.neg == 0 && v.abs == 0 && v.opsel == 0 && !v.clamp && v.omod == 0
}

/// Dwords of the group's memory an access can touch: `len` from one that is
/// `rest` modulo `step`, all in `min..max`.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Span {
    step: u64,
    rest: u64,
    len: u64,
    min: u64,
    max: u64,
}

impl Span {
    const ALL: Span = Span { step: 1, rest: 0, len: 1, min: 0, max: u64::MAX };

    fn new(address: Fact, offset: u32, len: u32) -> Span {
        let at = address.add(Fact::exact(offset));
        let (min, max) = (at.min / 4, at.max / 4 + u64::from(len));
        if at.step.is_multiple_of(4) {
            Span { step: at.step / 4, rest: at.rest / 4, len: len.into(), min, max }
        } else {
            Span { step: 1, rest: 0, len: 1, min, max }
        }
    }

    fn apart(&self, o: &Span) -> bool {
        if self.max <= o.min || o.max <= self.min {
            return true;
        }
        let step = gcd(self.step, o.step);
        if step == 0 {
            return self.rest + self.len <= o.rest || o.rest + o.len <= self.rest;
        }
        let gap = (o.rest % step + step - self.rest % step) % step;
        gap >= self.len && gap + o.len <= step
    }
}

#[derive(Clone, PartialEq, Debug)]
enum Kind {
    Read,
    /// Writes this one number everywhere.
    Number(u32),
    /// An atomic that commutes with itself and returns nothing.
    Commutes(&'static str),
    Write,
}

/// One LDS access of the program.
struct Access {
    kind: Kind,
    spans: Vec<Span>,
}

impl Access {
    fn clashes(&self, o: &Access) -> bool {
        let free = match (&self.kind, &o.kind) {
            (Kind::Read, Kind::Read) => true,
            (Kind::Number(a), Kind::Number(b)) => a == b,
            (Kind::Commutes(a), Kind::Commutes(b)) => a == b,
            _ => false,
        };
        !free && self.spans.iter().any(|a| o.spans.iter().any(|b| !a.apart(b)))
    }
}

/// The access `inst` at (`b`, `guard`) makes, as `Lower::ds` lowers it.
fn access(inst: &Inst, b: usize, guard: Option<Bool>, facts: &Facts) -> Access {
    let name = inst.name();
    let write = lds_use(inst) == LdsUse::Write;
    let unknown = || Access { kind: if write { Kind::Write } else { Kind::Read }, spans: vec![Span::ALL] };
    let Fields::Ds { dst, addr: Some(addr), data, offset0, offset1, gds: false } = &inst.fields else {
        return unknown();
    };
    let address = facts.operand(addr, inst, b, guard).unwrap_or(Fact::ANY);
    let offset = u32::from(*offset0) | u32::from(*offset1) << 8;
    let width = |n: &str| match n.rsplit('_').next() {
        Some("b32") => Some(1),
        Some("b64") => Some(2),
        Some("b96") => Some(3),
        Some("b128") => Some(4),
        _ => None,
    };
    let rest = name.strip_prefix("ds_read").or_else(|| name.strip_prefix("ds_write"));
    if let Some(rest) = rest {
        let Some(w) = width(name) else {
            // bytes and halves: atomics on the dword that holds them
            let one = ["8", "16", "8_d16", "16_d16", "8_d16_hi", "16_d16_hi"].iter().any(|e| rest.ends_with(e));
            return if one { Access { spans: vec![Span::new(address, offset, 1)], ..unknown() } } else { unknown() };
        };
        let spans = if rest.starts_with('2') {
            let scale = 4 * w * if name.contains("st64") { 64 } else { 1 };
            [offset0, offset1].map(|&o| Span::new(address, u32::from(o) * scale, w)).to_vec()
        } else {
            vec![Span::new(address, offset, w)]
        };
        if !write {
            return Access { kind: Kind::Read, spans };
        }
        // every dword of the data the same number
        let mut number = None;
        let mut same = !data.is_empty();
        for op in data {
            let Operand::Vector { reg, dwords } = *op else {
                same = false;
                break;
            };
            for k in 0..dwords {
                let word = inst.read(Reg::V(reg + k)).and_then(|v| facts.at(v, b, guard)).and_then(Fact::known);
                same &= word.is_some() && (number.is_none() || number == word);
                number = word;
            }
        }
        let kind = number.filter(|_| same).map_or(Kind::Write, Kind::Number);
        return Access { kind, spans };
    }
    let commutes = matches!(
        name,
        "ds_add_u32" | "ds_sub_u32" | "ds_min_i32" | "ds_max_i32" | "ds_min_u32" | "ds_max_u32" | "ds_and_b32"
            | "ds_or_b32" | "ds_xor_b32"
    );
    let dword = commutes
        || matches!(name.replace("_rtn", "").as_str(),
            "ds_add_u32" | "ds_sub_u32" | "ds_min_i32" | "ds_max_i32" | "ds_min_u32" | "ds_max_u32" | "ds_and_b32"
                | "ds_or_b32" | "ds_xor_b32" | "ds_wrxchg_b32" | "ds_cmpst_b32" | "ds_min_f32" | "ds_max_f32");
    if !dword {
        return unknown();
    }
    let kind = if commutes && dst.is_none() { Kind::Commutes(name) } else { Kind::Write };
    Access { kind, spans: vec![Span::new(address, offset, 1)] }
}

/// A set of accesses.
type Set = Vec<u64>;

fn put(set: &mut Set, i: usize) {
    set[i / 64] |= 1 << (i % 64);
}

fn meets(a: &Set, b: &Set) -> bool {
    a.iter().zip(b).any(|(a, b)| a & b != 0)
}

/// Most accesses the pass looks at: past it the plan given stays.
const MOST: usize = 2048;

/// The meetings to leave out, `than` (`super::lds_left_out`'s) or more of
/// them. `all` and `meet` are those of that function, `threads` the console's
/// thread group.
pub(super) fn fewer(
    p: &Program,
    st: &Structured,
    all: &[bool],
    meet: Option<&[Meetings]>,
    threads: [u32; 3],
    than: LdsLeft,
) -> LdsLeft {
    let n = p.blocks.len().min(st.exits.len()).min(all.len());
    let sites: Vec<(usize, usize)> = (0..n)
        .flat_map(|b| {
            let insts = p.blocks[b].insts.iter().enumerate();
            insts.filter(|(_, i)| matches!(lds_use(i), LdsUse::Read | LdsUse::Write)).map(move |(i, _)| (b, i))
        })
        .collect();
    if sites.is_empty() || sites.len() > MOST {
        return than;
    }
    let Some(facts) = Facts::of(p, st, threads) else { return than };
    let made: Vec<Access> =
        sites.iter().map(|&(b, i)| access(&p.blocks[b].insts[i], b, st.guards[b][i], &facts)).collect();
    let none: Set = vec![0; sites.len().div_ceil(64)];
    let mut writes = none.clone();
    let mut clash = vec![none.clone(); sites.len()];
    for a in 0..sites.len() {
        if made[a].kind != Kind::Read {
            put(&mut writes, a);
        }
        for b in a..sites.len() {
            if made[a].clashes(&made[b]) {
                put(&mut clash[a], b);
                put(&mut clash[b], a);
            }
        }
    }
    let number: HashMap<(usize, usize), usize> = sites.iter().enumerate().map(|(k, &s)| (s, k)).collect();
    let succ = |b: usize| -> Vec<usize> {
        match st.exits[b] {
            LaneExit::Jump(t) => vec![t],
            LaneExit::Branch { taken, not_taken, .. } => vec![taken, not_taken],
            LaneExit::End | LaneExit::Indirect => Vec::new(),
        }
    };
    let at = |b: usize| meet.and_then(|m| m.get(b)).copied().unwrap_or_default();
    let own = |b: usize| meet.is_none() || all[b];
    // what clashes with an access of the regions a block enters, up to the
    // next blocks every lane runs
    let ahead: Vec<Set> = (0..n)
        .map(|b| {
            let mut set = none.clone();
            if !at(b).exit {
                return set;
            }
            let (mut seen, mut work) = (HashSet::new(), succ(b));
            while let Some(t) = work.pop() {
                if t >= n || all[t] || !seen.insert(t) {
                    continue;
                }
                for (k, _) in sites.iter().enumerate().filter(|(_, s)| s.0 == t) {
                    set.iter_mut().zip(&clash[k]).for_each(|(a, b)| *a |= b);
                }
                work.extend(succ(t));
            }
            set
        })
        .collect();
    // the instructions of a whole-wave section past its first, which get no
    // meeting of their own
    let inside: Vec<HashSet<usize>> = (0..n)
        .map(|b| super::super::wave::sections(p, b).iter().flat_map(|(&s, sec)| s + 1..sec.end).collect())
        .collect();
    // Through block `b` with the accesses since the last meeting kept.
    let walk = |b: usize, mut since: Set, mut left: Option<&mut LdsLeft>| -> Set {
        let m = at(b);
        if m.start {
            // (kept wherever a write lies before, for what follows in a loop)
            if meets(&since, &writes) {
                since.clone_from(&none);
            } else if let Some(l) = left.as_deref_mut() {
                l.start[b] = true;
            }
        }
        for (i, inst) in p.blocks[b].insts.iter().enumerate() {
            let lowered = !inside[b].contains(&i);
            if let Some(&k) = number.get(&(b, i)) {
                if lowered && own(b) {
                    if meets(&since, &clash[k]) {
                        since.clone_from(&none);
                    } else if let Some(l) = left.as_deref_mut() {
                        l.reads.insert((b, i));
                    }
                }
                put(&mut since, k);
            } else if lds_use(inst) == LdsUse::Barrier && lowered && all[b] {
                since.clone_from(&none);
            }
        }
        if m.exit {
            if meets(&since, &ahead[b]) {
                since.clone_from(&none);
            } else if let Some(l) = left.as_deref_mut() {
                l.exit[b] = true;
            }
        }
        since
    };
    let mut entry = vec![none.clone(); n];
    loop {
        let mut changed = false;
        for b in 0..n {
            let out = walk(b, entry[b].clone(), None);
            for t in succ(b).into_iter().filter(|&t| t < n) {
                for (e, o) in entry[t].iter_mut().zip(&out) {
                    changed |= *o & !*e != 0;
                    *e |= o;
                }
            }
        }
        if !changed {
            break;
        }
    }
    let mut left = LdsLeft { reads: HashSet::new(), start: vec![false; n], exit: vec![false; n] };
    for b in 0..n {
        walk(b, entry[b].clone(), Some(&mut left));
    }
    // A meeting left out early can leave one standing inside a loop that the
    // plan given has none in. The plan with fewer meetings run stays.
    let looped: Vec<bool> = (0..n)
        .map(|b| {
            let (mut seen, mut work) = (HashSet::new(), succ(b));
            while let Some(t) = work.pop() {
                if t == b {
                    return true;
                }
                if t < n && seen.insert(t) {
                    work.extend(succ(t));
                }
            }
            false
        })
        .collect();
    let cost = |l: &LdsLeft| -> u64 {
        (0..n)
            .map(|b| {
                let (m, r) = (at(b), |i: usize| !inside[b].contains(&i) && !l.reads.contains(&(b, i)));
                let kept = u64::from(m.start && !l.start[b])
                    + u64::from(m.exit && !l.exit[b])
                    + if own(b) { sites.iter().filter(|s| s.0 == b && r(s.1)).count() as u64 } else { 0 };
                kept * if looped[b] { 16 } else { 1 }
            })
            .sum()
    };
    if cost(&left) < cost(&than) { left } else { than }
}

#[cfg(test)]
mod tests;
