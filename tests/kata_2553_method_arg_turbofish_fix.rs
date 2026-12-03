//! `nums.iter().flat_map(|n| n.to_string().chars().map(..).collect::<Vec<i32>>())`
//! (kata 2553, LeetCode's Rust template idiom) and
//! `i64.parse(it.collect::[String]())` (kata 2566): a turbofish `collect`
//! that ends an argument of a METHOD call. A method's parameter is generic,
//! or a closure's return, so it fixes nothing about what `collect` builds,
//! and the delete-only fix left an unsolved `collect` with no fix after it.
//! The fix now names the collection in place, `Vec[i32].from_iter(it)`, and
//! `karac fix` carries the program to one that runs. A plain function's
//! argument keeps the delete (kata 2861): the parameter type is the target.
//! B-2026-12-04-13.

fn one_round(src: &str) -> Option<String> {
    let mut edits: Vec<karac::SourceFix> = karac::check_source(src)
        .into_iter()
        .flat_map(|d| d.fixes)
        .collect();
    if edits.is_empty() {
        return None;
    }
    edits.sort_by_key(|e| std::cmp::Reverse(e.offset));
    let mut out = src.to_string();
    for e in edits {
        out.replace_range(e.offset..e.offset + e.length, &e.replacement);
    }
    Some(out)
}

fn fixed(src: &str) -> String {
    let mut out = src.to_string();
    for _ in 0..4 {
        match one_round(&out) {
            Some(next) => out = next,
            None => return out,
        }
    }
    panic!("the fix did not settle:\n{out}");
}

fn errors(src: &str) -> Vec<String> {
    karac::check_source(src)
        .into_iter()
        .filter(|d| d.severity == "error")
        .map(|d| d.message)
        .collect()
}

#[test]
fn kata_2553_a_flat_map_closure_tail_turbofish_names_its_collection() {
    let src = "fn main() {\n\
               \x20   let nums: Vec[i64] = [13, 25, 83, 77].to_vec();\n\
               \x20   let digits: Vec[i32] = nums\n\
               \x20       .iter()\n\
               \x20       .flat_map(|n| n.to_string().chars().map(|c| c as i32 - 48).collect::<Vec<i32>>())\n\
               \x20       .collect();\n\
               \x20   println(f\"{digits}\");\n}\n";
    let said = errors(src);
    assert!(
        said.iter().any(|m| m.contains("`Vec[i32].from_iter(it)`")),
        "{said:?}"
    );
    let out = fixed(src);
    assert!(
        out.contains("Vec[i32].from_iter(n.to_string().chars().map(|c| c as i32 - 48))"),
        "{out}"
    );
    assert_eq!(errors(&out), Vec::<String>::new(), "{out}");
    let run = karac::mir::lower::run_source(&out).unwrap_or_else(|e| panic!("run: {e}\n{out}"));
    assert_eq!(run.output, "[1, 3, 2, 5, 8, 3, 7, 7]\n");
}

#[test]
fn kata_2553_a_block_closure_tail_turbofish_names_its_collection() {
    let src = "fn main() {\n\
               \x20   let nums: Vec[i32] = [10, 7].to_vec();\n\
               \x20   let digits: Vec[i32] = nums\n\
               \x20       .iter()\n\
               \x20       .flat_map(|n| {\n\
               \x20           let text = n.to_string();\n\
               \x20           text.chars().map(|c| c.to_digit(10).unwrap() as i32).collect::<Vec<i32>>()\n\
               \x20       })\n\
               \x20       .collect();\n\
               \x20   println(f\"{digits}\");\n}\n";
    let out = fixed(src);
    assert!(
        out.contains("Vec[i32].from_iter(text.chars().map(|c| c.to_digit(10).unwrap() as i32))"),
        "{out}"
    );
    assert_eq!(errors(&out), Vec::<String>::new(), "{out}");
    let run = karac::mir::lower::run_source(&out).unwrap_or_else(|e| panic!("run: {e}\n{out}"));
    assert_eq!(run.output, "[1, 0, 7]\n");
}

#[test]
fn kata_2553_a_turbofish_collect_as_a_parse_argument_names_its_collection() {
    let src = "fn main() {\n\
               \x20   let text = \"abc\";\n\
               \x20   let first = '7';\n\
               \x20   let n = i64.parse(text.chars().map(|_| first).collect::[String]()).unwrap_or(0);\n\
               \x20   println(f\"{n + 1}\");\n}\n";
    let out = fixed(src);
    assert!(
        out.contains("i64.parse(String.from_iter(text.chars().map(|_| first)))"),
        "{out}"
    );
    assert_eq!(errors(&out), Vec::<String>::new(), "{out}");
    let run = karac::mir::lower::run_source(&out).unwrap_or_else(|e| panic!("run: {e}\n{out}"));
    assert_eq!(run.output, "778\n");
}

#[test]
fn kata_2553_a_plain_function_argument_keeps_the_delete() {
    let src = "fn total(v: Vec[i64]) -> i64 {\n\
               \x20   v.iter().sum()\n}\n\n\
               fn main() {\n\
               \x20   let xs: Vec[i64] = [1, 2, 3].to_vec();\n\
               \x20   println(f\"{total(xs.iter().map(|x| x * 2).collect::<Vec<i64>>())}\");\n}\n";
    let out = fixed(src);
    assert!(
        out.contains("total(xs.iter().map(|x| x * 2).collect())"),
        "{out}"
    );
    let run = karac::mir::lower::run_source(&out).unwrap_or_else(|e| panic!("run: {e}\n{out}"));
    assert_eq!(run.output, "12\n");
}
