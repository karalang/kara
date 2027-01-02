//! B-2026-12-24-8: never turn a requested map-entry write into a
//! successful local-copy write by dropping the dereference.

mod mend_support;

use mend_support::{assert_refusal, assert_repair, assert_unchanged};

#[test]
fn inferred_entry_copy_writes_refuse_mend() {
    for (case, source) in [
        (
            "compound-entry-copy",
            "fn main() { let mut counts = Map.new(); let mut v = counts.entry('o').or_insert(0); *v += 1; println(counts.get('o')); }\n",
        ),
        (
            "plain-entry-copy",
            "fn main() { let mut m = Map.new(); let mut v = m.entry(1).or_insert_with(|| 0); *v = 2; println(m.get(1) ?? 0); }\n",
        ),
        (
            "outer-entry-copy-after-shadow",
            "fn main() { let mut m = Map.new(); let mut v = m.entry(1).or_insert(0); { let v = 5; println(v); } *v += 1; println(m.get(1) ?? 0); }\n",
        ),
        (
            "allowed-entry-copy-lint",
            "#[allow(entry_copy_let_mut)] fn main() { let mut m = Map.new(); let mut v = m.entry(1).or_insert(0); *v += 1; println(m.get(1) ?? 0); }\n",
        ),
    ] {
        assert_refusal(case, source, &[("E0209", "copies the map entry value")]);
    }
}

#[test]
fn ordinary_copy_dereferences_still_repair() {
    assert_repair(
        "ordinary-copy-write",
        "fn main() { let mut n = 5; *n += 1; println(n); }\n",
        &[("E0209", "drop the `*`")],
        "fn main() { let mut n = 5; n += 1; println(n); }\n",
        Some("6\n"),
    );
    // A same-scope shadowing binding is not the original map entry copy.
    assert_repair(
        "shadowed-entry-copy",
        "fn main() { let mut m = Map.new(); let mut v = m.entry(1).or_insert(0); v += 1; println(v); let mut v = 5; *v += 1; println(v); println(m.get(1) ?? 0); }\n",
        &[("E0209", "drop the `*`")],
        "fn main() { let mut m = Map.new(); let mut v = m.entry(1).or_insert(0); v += 1; println(v); let mut v = 5; v += 1; println(v); println(m.get(1) ?? 0); }\n",
        Some("1\n6\n0\n"),
    );
    // An explicit copy-value annotation is not an inferred entry-copy binding.
    assert_repair(
        "explicit-entry-copy",
        "fn main() { let mut m: Map[i64, i64] = Map.new(); let mut v: i64 = m.entry(1).or_insert(0); *v += 1; println(v); println(m.get(1) ?? 0); }\n",
        &[("E0209", "drop the `*`")],
        "fn main() { let mut m: Map[i64, i64] = Map.new(); let mut v: i64 = m.entry(1).or_insert(0); v += 1; println(v); println(m.get(1) ?? 0); }\n",
        Some("1\n0\n"),
    );
    assert_repair(
        "user-or-insert",
        "struct S { n: i64 } impl S { fn or_insert(self, x: i64) -> i64 { self.n + x } } fn main() { let s = S { n: 1 }; let mut v = s.or_insert(0); *v += 1; println(v); }\n",
        &[("E0209", "drop the `*`")],
        "struct S { n: i64 } impl S { fn or_insert(self, x: i64) -> i64 { self.n + x } } fn main() { let s = S { n: 1 }; let mut v = s.or_insert(0); v += 1; println(v); }\n",
        Some("2\n"),
    );
    // A read of the local copy remains a read, including the RHS of a write.
    assert_repair(
        "entry-copy-read",
        "fn main() { let mut m = Map.new(); let mut v = m.entry(1).or_insert(0); v += 1; let mut n = 0; n += *v; println(n); }\n",
        &[("E0209", "drop the `*`")],
        "fn main() { let mut m = Map.new(); let mut v = m.entry(1).or_insert(0); v += 1; let mut n = 0; n += v; println(n); }\n",
        Some("1\n"),
    );
}

#[test]
fn actual_map_reference_updates_remain_valid() {
    assert_unchanged(
        "inferred-reference",
        "fn main() { let mut m = Map.new(); let v = m.entry(1).or_insert(0); *v += 1; println(m.get(1) ?? 0); }\n",
        Some("1\n"),
    );
    assert_unchanged(
        "explicit-reference",
        "fn main() { let mut m = Map.new(); let mut v: mut ref i64 = m.entry(1).or_insert(0); *v = 2; println(m.get(1) ?? 0); }\n",
        Some("2\n"),
    );
}
