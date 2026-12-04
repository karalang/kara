//! `nums.iter().enumerate().fold(None, |span, (i, x)| match span { None =>
//! Some((i, i)), Some((first, _)) => Some((first, i)) })` (kata 3115, the
//! LeetCode Rust template's fold): the accumulator is a variable nothing has
//! typed when the `match` is checked, and its arm `None` read as a
//! Type-class binding (E0128); `Option.None` checked clean and then did not
//! lower. A scrutinee nothing has typed takes the enum its arms' variants
//! name, `Option[T]` with `T` fresh, as Rust's inference does from a
//! pattern. B-2026-12-04-76.

fn errors(src: &str) -> Vec<String> {
    karac::check_source(src)
        .into_iter()
        .filter(|d| d.severity == "error")
        .map(|d| d.message)
        .collect()
}

#[test]
fn kata_3115_a_none_arm_over_an_untyped_fold_seed_is_the_variant() {
    for none in ["None", "Option.None"] {
        let src = format!(
            "fn main() {{\n\
             \x20   let nums: Vec[i64] = [4, 2, 9, 5].to_vec();\n\
             \x20   let span = nums.iter().enumerate().fold(None, |span, (i, x)| {{\n\
             \x20       if *x % 2 == 1 {{\n\
             \x20           return span;\n\
             \x20       }}\n\
             \x20       match span {{\n\
             \x20           {none} => Some((i, i)),\n\
             \x20           Some((first, _)) => Some((first, i)),\n\
             \x20       }}\n\
             \x20   }});\n\
             \x20   let (first, last) = span.unwrap();\n\
             \x20   println(f\"{{last - first}}\");\n}}\n"
        );
        assert_eq!(errors(&src), Vec::<String>::new(), "{none}");
        let run = karac::mir::lower::run_source(&src).unwrap_or_else(|e| panic!("{none}: {e}"));
        assert_eq!(run.output, "1\n", "{none}");
    }
}

#[test]
fn kata_3115_a_some_first_arm_types_the_later_none_arm() {
    let src = "fn main() {\n\
               \x20   let nums: Vec[i64] = [4, 2, 9, 5].to_vec();\n\
               \x20   let total = nums.iter().fold(None, |acc, x| {\n\
               \x20       match acc {\n\
               \x20           Some(p) => Some(p + x),\n\
               \x20           None => Some(*x),\n\
               \x20       }\n\
               \x20   });\n\
               \x20   println(f\"{total.unwrap()}\");\n}\n";
    assert_eq!(errors(src), Vec::<String>::new());
    let run = karac::mir::lower::run_source(src).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(run.output, "20\n");
}
