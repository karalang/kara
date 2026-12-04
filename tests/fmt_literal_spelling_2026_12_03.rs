//! `karac fmt` keeps each literal's spelling (design.md § karac fmt,
//! "Literals keep their spelling"; B-2026-12-03-80): radix, digits, `_`,
//! suffix, a float's form, a string's or char's escapes, raw form and
//! quoting. Only a radix prefix's case is normalized. It printed every
//! literal from its value (`0x55` as `85`, `r"raw\n"` as `"raw\\n"`).

fn fmt(src: &str) -> String {
    karac::format_source(src).expect("parses")
}

/// `src`'s one `let` initializer after formatting: the text between
/// `= ` and `;` on the line that holds `let x`.
fn init(src: &str) -> String {
    let out = fmt(src);
    let line = out.lines().find(|l| l.contains("let x")).expect("let x");
    let start = line.find("= ").unwrap() + 2;
    line[start..line.rfind(';').unwrap()].to_string()
}

fn kept(lit: &str) {
    let src = format!("fn main() {{\n    let x = {lit};\n}}\n");
    assert_eq!(init(&src), lit, "{src}");
}

#[test]
fn integers_keep_radix_separators_and_suffix() {
    for lit in [
        "0x55",
        "0b1010",
        "0o17",
        "0x0003",
        "0x7fu64",
        "1_000",
        "10_i64",
        "0xFF_FF",
        "1_000_000_007",
    ] {
        kept(lit);
    }
}

#[test]
fn only_a_radix_prefix_case_is_normalized() {
    assert_eq!(init("fn main() {\n    let x = 0XFF;\n}\n"), "0xFF");
    assert_eq!(init("fn main() {\n    let x = 0B1010;\n}\n"), "0b1010");
}

#[test]
fn floats_keep_their_form() {
    for lit in ["1.0_f64", "0.00001", "123e-20", "1e3", "2.50"] {
        kept(lit);
    }
}

#[test]
fn strings_and_chars_keep_escapes_and_raw_form() {
    for lit in [
        r#""\u{7f}""#,
        r#""cafe\u{301}""#,
        r"'\u{10FFFF}'",
        r"'\x41'",
        r#""\x41\t\'""#,
        r#"r"raw\n""#,
        r###"r#"a "q" b"#"###,
    ] {
        kept(lit);
    }
}

#[test]
fn a_multi_line_string_keeps_its_lines() {
    let src = "fn main() {\n    let x = \"a\nb\";\n    println(x);\n}\n";
    assert!(fmt(src).contains("\"a\nb\""), "{}", fmt(src));
}

#[test]
fn an_f_string_keeps_its_text_and_formats_its_holes() {
    let src = "fn main() {\n    let a = 1;\n    let x = f\"x\\u{e9}{a+1:>4} {{lit}}\";\n}\n";
    assert_eq!(init(src), "f\"x\\u{e9}{a + 1:>4} {{lit}}\"");
}

#[test]
fn a_literal_pattern_keeps_its_spelling() {
    let src = "fn f(n: i64) -> i64 {\n    match n {\n        0x10 => 1,\n        1_000 => 2,\n        _ => 3,\n    }\n}\n";
    let out = fmt(src);
    assert!(out.contains("0x10 =>") && out.contains("1_000 =>"), "{out}");
}

#[test]
fn formatting_twice_changes_nothing() {
    let src = "fn main() {\n    let x = 0x7fu64 + 1_000u64;\n    let y = r\"raw\\n\";\n    let z = f\"{x}\\t\";\n    println(f\"{x} {y} {z}\");\n}\n";
    let once = fmt(src);
    assert_eq!(fmt(&once), once);
    assert_eq!(once, src);
}
