//! B-2026-12-24-4: `String.count(needle)` counts non-overlapping
//! occurrences, as `s.matches(pat).count()` does.

#[test]
fn string_count_counts_non_overlapping_occurrences() {
    let src = "fn main() {
    println(\"111\".count(\"1\"));
    println(\"aaa\".count(\"aa\"));
    println(\"abcabc\".count(\"bc\"));
    println(\"abc\".count(\"\"));
    println(\"abc\".count(\"z\"));
    let s = \"ééé\".to_string();
    println(s.count(\"é\"));
}
";
    let out = karac::mir::lower::run_source(src)
        .unwrap_or_else(|e| panic!("{e}"))
        .output;
    assert_eq!(out, "3\n1\n2\n4\n0\n3\n");
}
