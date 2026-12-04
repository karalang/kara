//! `s.chars().fold((0, None), |(score, before), c| { .. Some(b) => (c as
//! i64 - b as i64).abs() .. (score + step, Some(c)) })` (kata 3110, the
//! LeetCode Rust template's fold): the cast reads `b`, whose type only the
//! closure's own result `Some(c)` fixes, later in the body. The check judged
//! the cast at once and refused it, "cannot cast a value whose type nothing
//! has fixed yet", which rustc accepts. A cast on a variable nothing has
//! typed yet is now judged once the body is done, as Rust's deferred cast
//! check does; one still open then says what to annotate. B-2026-12-04-63.

fn errors(src: &str) -> Vec<String> {
    karac::check_source(src)
        .into_iter()
        .filter(|d| d.severity == "error")
        .map(|d| d.message)
        .collect()
}

#[test]
fn kata_3110_a_cast_on_a_fold_seed_the_closure_types_later_checks_and_runs() {
    let src = "fn score(s: ref String) -> i64 {\n\
               \x20   let (total, _) = s.chars().fold((0, None), |(score, before), c| {\n\
               \x20       let step = match before {\n\
               \x20           Some(b) => (c as i64 - b as i64).abs(),\n\
               \x20           None => 0,\n\
               \x20       };\n\
               \x20       (score + step, Some(c))\n\
               \x20   });\n\
               \x20   total\n}\n\n\
               fn main() {\n\
               \x20   println(f\"{score(\"hello\")} {score(\"zaz\")}\");\n}\n";
    assert_eq!(errors(src), Vec::<String>::new());
    let run = karac::mir::lower::run_source(src).unwrap_or_else(|e| panic!("run: {e}"));
    assert_eq!(run.output, "13 50\n");
}

#[test]
fn kata_3110_a_cast_on_a_value_nothing_ever_types_still_says_what_to_annotate() {
    let src = "fn main() {\n\
               \x20   let f = |x| x as i64;\n\
               \x20   println(\"done\");\n}\n";
    let said = errors(src);
    assert!(
        said.iter()
            .any(|m| m.contains("cannot cast a value whose type nothing has fixed yet")),
        "{said:?}"
    );
}

#[test]
fn kata_3110_a_deferred_cast_to_a_type_it_cannot_take_is_refused() {
    let src = "fn main() {\n\
               \x20   let (n, _) = [1, 2].iter().fold((0, None), |(n, prev), x| {\n\
               \x20       let d = match prev {\n\
               \x20           Some(p) => p as i64,\n\
               \x20           None => 0,\n\
               \x20       };\n\
               \x20       (n + d, Some(\"s\".to_string()))\n\
               \x20   });\n\
               \x20   println(f\"{n}\");\n}\n";
    let said = errors(src);
    assert!(said.iter().any(|m| m.contains("cast")), "{said:?}");
}
