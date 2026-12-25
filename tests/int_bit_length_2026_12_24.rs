//! B-2026-12-24-9: `bit_length()` on integers.
#[test]
fn int_bit_length_counts_magnitude_bits() {
    let src = "fn main() {
    println((0).bit_length());
    println((1).bit_length());
    println((255).bit_length());
    println((256).bit_length());
    let n: i64 = -8;
    println(n.bit_length());
    let u: u64 = 18446744073709551615;
    println(u.bit_length());
}
";
    let out = karac::mir::lower::run_source(src)
        .unwrap_or_else(|e| panic!("{e}"))
        .output;
    assert_eq!(out, "0\n1\n8\n9\n4\n64\n");
}
