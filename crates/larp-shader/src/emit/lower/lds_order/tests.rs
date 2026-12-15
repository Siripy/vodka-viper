use super::*;

/// Every value of a small fact, with a few far up the 32-bit range.
fn values(f: Fact) -> Vec<u32> {
    (0..400u64)
        .chain(WRAP - 400..WRAP)
        .filter(|&v| v >= f.min && v <= f.max)
        .filter(|&v| if f.step == 0 { v == f.rest } else { v % f.step == f.rest })
        .map(|v| v as u32)
        .collect()
}

fn holds(f: Fact, v: u32) -> bool {
    let v = u64::from(v);
    v >= f.min && v <= f.max && if f.step == 0 { v == f.rest } else { v % f.step == f.rest }
}

#[test]
fn facts_hold_for_every_result_of_every_operation() {
    let facts = [
        Fact::ANY,
        Fact::exact(0),
        Fact::exact(3),
        Fact::exact(12),
        Fact::exact(31),
        Fact::exact(0xFC),
        Fact::exact(u32::MAX - 3),
        Fact::range(0, 63),
        Fact::range(5, 40),
        Fact { step: 4, rest: 0, min: 0, max: 252 },
        Fact { step: 12, rest: 4, min: 4, max: 388 },
        Fact { step: 12, rest: 8, min: 0, max: WRAP - 1 },
        Fact { step: 16, rest: 12, min: 12, max: WRAP - 1 },
    ];
    type Op = (&'static str, fn(Fact, Fact) -> Fact, fn(u32, u32) -> u32);
    let ops: [Op; 9] = [
        ("add", Fact::add, u32::wrapping_add),
        ("sub", Fact::sub, u32::wrapping_sub),
        ("mul", Fact::mul, u32::wrapping_mul),
        ("shl", Fact::shl, |a, b| a << (b & 31)),
        ("shr", Fact::shr, |a, b| a >> (b & 31)),
        ("and", Fact::and, |a, b| a & b),
        ("or", Fact::or, |a, b| a | b),
        ("min", Fact::min_of, u32::min),
        ("max", Fact::max_of, u32::max),
    ];
    let mut checked = 0;
    for a in facts {
        for b in facts {
            let (va, vb) = (values(a), values(b));
            let join = a.join(b);
            assert!(va.iter().chain(&vb).all(|&v| holds(join, v)), "{a:?} join {b:?} = {join:?}");
            for (name, fact, number) in ops {
                let r = fact(a, b);
                for &x in va.iter().step_by(3) {
                    for &y in vb.iter().step_by(5) {
                        let v = number(x, y);
                        assert!(holds(r, v), "{name} {x:#x} {y:#x} = {v:#x} is not in {r:?} ({a:?}, {b:?})");
                        checked += 1;
                    }
                }
            }
        }
    }
    assert!(checked > 100_000);
}

#[test]
fn spans_apart_share_no_dword() {
    let mut apart = 0;
    let mut spans = Vec::new();
    for step in [0u32, 4, 8, 12, 16, 24] {
        for offset in [0u32, 4, 8, 12, 40, 256] {
            for len in [1u32, 2, 3] {
                let index = if step == 0 { Fact::exact(0) } else { Fact::range(0, 63) };
                let dwords: std::collections::HashSet<u32> = (0..64)
                    .flat_map(|i| (0..len).map(move |k| (i * step + offset) / 4 + k))
                    .collect();
                spans.push((Span::new(index.mul(Fact::exact(step)), offset, len), dwords));
            }
        }
    }
    for (a, da) in &spans {
        for (b, db) in &spans {
            if a.apart(b) {
                apart += 1;
                assert!(da.is_disjoint(db), "{a:?} {b:?}");
            }
            assert_eq!(a.apart(b), b.apart(a));
        }
    }
    assert!(apart > 1000, "{apart}");
}
