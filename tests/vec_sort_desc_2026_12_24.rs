//! B-2026-12-24-5: Vec.sort_desc()
#[test]
fn vec_sort_desc() {
    let src = "fn main() {
    let mut v = [3, 1, 2, 2];
    v.sort_desc();
    println(f\"{v[0]} {v[1]} {v[2]} {v[3]}\");
    let mut s = [\"b\".to_string(), \"a\".to_string()];
    s.sort_desc();
    println(s[0]);
}
";
    let out = karac::mir::lower::run_source(src)
        .unwrap_or_else(|e| panic!("{e}"))
        .output;
    assert_eq!(out, "3 2 2 1\nb\n");
}
